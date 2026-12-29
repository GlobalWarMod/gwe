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

// H4 CPU oracle over the independently verified max chain. No production
// readback. A clipped or uncertain box always remains visible.
pub(super) struct Oracle {
    size: glam::Vec2,
    levels: Vec<(usize, Vec<u8>)>,
}
impl Oracle {
    pub(super) fn new(data: &[u8], mut w: u32, mut h: u32) -> Self {
        let size = glam::vec2(w as f32, h as f32);
        let mut levels = vec![(w as usize, data.to_vec())];
        while w > 1 || h > 1 {
            let next = cpu_level(&levels.last().unwrap().1, w, h);
            w = w.div_ceil(2);
            h = h.div_ceil(2);
            levels.push((w as usize, next));
        }
        Self { size, levels }
    }
    pub(super) fn hidden(&self, vp: glam::Mat4, lo: glam::Vec3, hi: glam::Vec3) -> bool {
        if !lo.cmple(hi).all() {
            return false;
        }
        let mut min = self.size;
        let mut max = glam::Vec2::ZERO;
        let mut nearest = 1f32;
        for x in [lo.x, hi.x] {
            for y in [lo.y, hi.y] {
                for z in [lo.z, hi.z] {
                    let p = vp * glam::vec4(x, y, z, 1.);
                    if !p.is_finite()
                        || p.w <= 1e-5
                        || p.z <= 0.
                        || p.z >= p.w
                        || p.x.abs() >= p.w
                        || p.y.abs() >= p.w
                    {
                        return false;
                    }
                    nearest = nearest.min(p.z / p.w);
                    let uv = glam::vec2(p.x, -p.y) * (0.5 / p.w) + glam::Vec2::splat(0.5);
                    min = min.min(uv * self.size);
                    max = max.max(uv * self.size);
                }
            }
        }
        let a = (min.floor() - glam::Vec2::ONE)
            .max(glam::Vec2::ZERO)
            .as_uvec2();
        let b = (max.ceil() + glam::Vec2::ONE)
            .min(self.size - glam::Vec2::ONE)
            .as_uvec2();
        let level = (b - a).max_element().max(1).ilog2() as usize;
        let (w, bytes) = &self.levels[level];
        for y in (a.y >> level)..=(b.y >> level) {
            for x in (a.x >> level)..=(b.x >> level) {
                let i = 4 * (y as usize * *w + x as usize);
                let d = f32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
                if !(0.0..=1.0).contains(&d) || nearest <= d + 1e-5 {
                    return false;
                }
            }
        }
        true
    }
}
#[test]
fn hiz_probe_actor_guard_and_holes() {
    use glam::{vec3, Mat4};
    let mut data = [0.2f32; 9 * 7];
    let project = |data: &[f32]| {
        Oracle::new(
            &data
                .iter()
                .copied()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
            9,
            7,
        )
    };
    let lo = vec3(-0.2, -0.2, 0.5);
    let hi = vec3(0.2, 0.2, 0.8);
    let oracle = project(&data);
    assert!(oracle.hidden(Mat4::IDENTITY, lo, hi));
    for z in [-0.1, 0., 0.2, 0.200001, f32::NAN] {
        assert!(!oracle.hidden(Mat4::IDENTITY, vec3(lo.x, lo.y, z), hi));
    }
    for hole in [1.0, f32::NAN] {
        data[31] = hole;
        assert!(!project(&data).hidden(Mat4::IDENTITY, lo, hi));
    }
}
