//! H3 comparison only. Kept out of production builds and never consumed by CSM.
use gwe_rhi::*;

const REDUCE: &str = r#"
@group(0) @binding(0) var src: texture_depth_2d;
@group(0) @binding(1) var dst: texture_storage_2d<r32float, write>;
@compute @workgroup_size(8, 8)
fn reduce(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(dst)) { return; }
    let size = textureDimensions(src);
    var far = 0.0;
    for (var y = 0u; y < 2u; y++) {
        for (var x = 0u; x < 2u; x++) {
            let p = id.xy * 2u + vec2<u32>(x, y);
            if all(p < size) {
                let d = textureLoad(src, vec2<i32>(p), 0);
                far = max(far, select(1.0, d, d >= 0.0 && d <= 1.0));
            }
        }
    }
    textureStore(dst, vec2<i32>(id.xy), vec4<f32>(far));
}
"#;

fn cpu_level(data: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width.div_ceil(2);
    let mut result = vec![0f32; (w * height.div_ceil(2)) as usize];
    for (i, bytes) in data.chunks_exact(4).enumerate() {
        let v = f32::from_le_bytes(bytes.try_into().unwrap());
        let index = i as u32;
        let slot = ((index / width / 2) * w + index % width / 2) as usize;
        let safe = if (0.0..=1.0).contains(&v) { v } else { 1.0 };
        result[slot] = result[slot].max(safe);
    }
    result.into_iter().flat_map(f32::to_le_bytes).collect()
}

// Separate textures preserve ceil dimensions on odd edges. All levels for
// this view are recorded before the single submit and diagnostic readback.
pub(super) fn compare(
    device: &dyn Device,
    input: &TextureResource,
    pixels: &[u8],
) -> Result<(), RhiError> {
    let mut encoder = device.begin_encoder("H3 compare")?;
    let mut chain = Vec::<TextureResource>::new();
    let mut kernels = [None, None];
    loop {
        let src = chain.last().unwrap_or(input);
        let depth = src.format() == Format::Depth32Float;
        let w = src.width().div_ceil(2);
        let h = src.height().div_ceil(2);
        let dst = device.create_texture(&TextureDesc::new(
            "H3 max",
            w,
            h,
            Format::R32Float,
            TextureUsage::TEXTURE_BINDING | TextureUsage::STORAGE_BINDING | TextureUsage::COPY_SRC,
        ))?;
        let slot = &mut kernels[depth as usize];
        if slot.is_none() {
            let source = if depth {
                REDUCE.to_owned()
            } else {
                REDUCE
                    .replace("texture_depth_2d", "texture_2d<f32>")
                    .replace("p), 0);", "p), 0).x;")
            };
            let shader = device.create_shader(&ShaderDesc {
                label: "H3 compare".into(),
                source: ShaderSource::Wgsl(source.into()),
            })?;
            let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
                label: "H3 compare".into(),
                entries: vec![
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::COMPUTE,
                        ty: if depth {
                            BindingType::Texture2DDepth
                        } else {
                            BindingType::Texture2DUnfilterable
                        },
                    },
                    BindGroupLayoutEntry {
                        binding: 1,
                        visibility: ShaderStages::COMPUTE,
                        ty: BindingType::StorageR32FloatWrite,
                    },
                ],
            })?;
            let pipeline =
                device.create_compute_pipeline(&shader, "reduce", std::slice::from_ref(&layout))?;
            *slot = Some((pipeline, layout));
        }
        let (pipeline, layout) = slot.as_ref().unwrap();
        let group = device.create_bind_group(&BindGroupDesc {
            label: "H3 compare".into(),
            layout: layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Texture(src.clone()),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Texture(dst.clone()),
                },
            ],
        })?;
        encoder.dispatch(pipeline, &[group], [w.div_ceil(8), h.div_ceil(8), 1])?;
        chain.push(dst);
        if w == 1 && h == 1 {
            break;
        }
    }
    device.submit(vec![encoder.finish()?])?;
    let mut reference = pixels.to_vec();
    let (mut width, mut height) = (input.width(), input.height());
    for (level, output) in chain.iter().enumerate() {
        reference = cpu_level(&reference, width, height);
        width = output.width();
        height = output.height();
        if device.read_texture(output.texture())?.data != reference {
            return Err(RhiError::Backend(format!(
                "H3 mismatch at level {level} ({width}x{height})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn odd_rect_and_invalid_depth() {
        let raw: Vec<u8> = [0.1f32, 0.2, 0.7, 0.3, 0.6, 0.4, 0.8, f32::NAN, 0.9]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let expected: Vec<u8> = [0.6f32, 0.7, 1., 0.9]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(cpu_level(&raw, 3, 3), expected);
    }
    #[test]
    fn odd_gpu_chain() -> Result<(), RhiError> {
        let Ok(instance) = gwe_rhi_wgpu::WgpuInstance::new() else {
            return Ok(());
        };
        let Ok(device) = instance.open_device(None, &DeviceDesc::default()) else {
            return Ok(());
        };
        if !device.capabilities().supports_depth_cull() {
            return Ok(());
        }
        eprintln!("H3 GPU {:?}", device.adapter_info());
        for (w, h) in [(1, 1), (1, 17), (33, 1), (65, 37), (127, 65)] {
            let mut values = vec![0.4f32; w * h];
            values[w * h - 1] = 1.;
            let bytes = bytemuck::cast_slice(&values);
            let tex = device.create_texture_with_data(
                &TextureDesc::new(
                    "H3 odd",
                    w as u32,
                    h as u32,
                    Format::R32Float,
                    TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
                ),
                bytes,
            )?;
            compare(device.as_ref(), &tex, bytes)?;
        }
        Ok(())
    }
}
