use super::Renderer;
use crate::depth_pyramid::DepthPyramid;
use gwe_rhi::*;
const MAX: usize = 4096;
const KERNEL: &str = r#"
@group(0) @binding(0) var z: texture_2d<f32>;
@group(0) @binding(1) var<storage,read_write> args: array<u32>;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id:vec3<u32>){
 let i=id.x*10u;
 if(i>=arrayLength(&args)){return;}
 let nearest=bitcast<f32>(args[i+9u]);
 if(!(nearest>0.0)){return;}
 for(var y=args[i+6u];y<=args[i+8u];y++){
 for(var x=args[i+5u];x<=args[i+7u];x++){
 let d=textureLoad(z,vec2<i32>(i32(x),i32(y)),0).x;
 if(!(nearest>d+0.0001)){return;}
 }}
 args[i+1u]=0u;
}
"#;

pub(super) struct Cache {
    pyramid: DepthPyramid,
    group: BindGroup,
    pipeline: ComputePipeline,
    args: Buffer,
    scratch: Vec<[u32; 10]>,
}

impl Cache {
    fn new(device: &dyn Device, depth: &TextureResource) -> Result<Self, RhiError> {
        let pyramid = DepthPyramid::new(device, depth)?;
        let z = pyramid
            .levels()
            .get(2)
            .ok_or_else(|| RhiError::Unsupported("small view".into()))?;
        let args = device.create_buffer(&BufferDesc::new(
            "crowd indirect",
            (40 * MAX) as u64,
            BufferUsage::STORAGE | BufferUsage::INDIRECT | BufferUsage::COPY_DST,
        ))?;
        let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "crowd cull".into(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::Texture2DUnfilterable,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::StorageBufferReadWrite,
                },
            ],
        })?;
        let shader = device.create_shader(&ShaderDesc {
            label: "crowd cull".into(),
            source: ShaderSource::Wgsl(KERNEL.into()),
        })?;
        let pipeline =
            device.create_compute_pipeline(&shader, "main", std::slice::from_ref(&layout))?;
        let group = device.create_bind_group(&BindGroupDesc {
            label: "crowd cull".into(),
            layout,
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Texture(z.clone()),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::StorageBuffer {
                        buffer: args.clone(),
                        offset: 0,
                        size: (MAX * 40) as u64,
                    },
                },
            ],
        })?;
        Ok(Self {
            pyramid,
            group,
            pipeline,
            args,
            scratch: Vec::new(),
        })
    }
}

impl Renderer {
    pub(super) fn crowd_indirect(
        &self,
        vi: usize,
        encoder: &mut dyn CommandEncoder,
    ) -> Result<Option<Buffer>, RhiError> {
        if !self.crowd_hiz_enabled
            || self.crowd_actors.is_empty()
            || self
                .skinned
                .as_ref()
                .is_none_or(|s| s.batch_instances_count == 0 || s.batch_bind_group.is_none())
        {
            return Ok(None);
        }
        let depth = &self.gbuffer[vi].depth;
        let (w, h) = (depth.width(), depth.height());
        if w.min(h) < 8 {
            return Ok(None);
        }
        let mut slots = self.crowd_hiz.lock().unwrap();
        let slot = slots.entry(vi);
        let cache = match slot {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Cache::new(self.device.as_ref(), depth)?)
            }
        };
        let vp = self.views[vi].camera.view_proj(w as f32 / h as f32);
        let size = glam::vec2(w as f32, h as f32);
        let rows = &mut cache.scratch;
        rows.clear();
        for part in self.skinned.iter().chain(&self.skin_parts) {
            if part.batch_view_bind_groups.get(vi).is_none() {
                continue;
            }
            for d in part.geometry.draws(vi, 0) {
                for j in d.instances.clone() {
                    if rows.len() == MAX {
                        return Ok(None);
                    }
                    let Some(&idx) = self.crowd_indices.get(j as usize) else {
                        return Ok(None);
                    };
                    let mut row = [0; 10];
                    row[..5].copy_from_slice(&[d.indices.len() as u32, 1, d.indices.start, 0, j]);
                    if let Some((lo, hi)) = part.geometry.probe_bounds(idx as usize) {
                        if let Some(r) = rect(vp, size, lo, hi) {
                            row[5..].copy_from_slice(&r);
                        }
                    }
                    rows.push(row);
                }
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        self.device
            .write_buffer(&cache.args, 0, bytemuck::cast_slice(rows));
        cache.pyramid.record(encoder)?;
        encoder.dispatch(
            &cache.pipeline,
            std::slice::from_ref(&cache.group),
            [rows.len().div_ceil(64) as u32, 1, 1],
        )?;
        Ok(Some(cache.args.clone()))
    }
}

fn rect(vp: glam::Mat4, size: glam::Vec2, lo: glam::Vec3, hi: glam::Vec3) -> Option<[u32; 5]> {
    if !lo.cmple(hi).all() {
        return None;
    }
    let mut min = size;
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
                    return None;
                }
                nearest = nearest.min(p.z / p.w);
                let uv = glam::vec2(p.x, -p.y) * (0.5 / p.w) + glam::Vec2::splat(0.5);
                min = min.min(uv * size);
                max = max.max(uv * size);
            }
        }
    }
    let a = (min.floor() - glam::Vec2::ONE)
        .max(glam::Vec2::ZERO)
        .as_uvec2();
    let b = (max.ceil() + glam::Vec2::ONE)
        .min(size - glam::Vec2::ONE)
        .as_uvec2();

    Some([a.x / 8, a.y / 8, b.x / 8, b.y / 8, nearest.to_bits()])
}

#[test]
fn crowd_hiz_conservative_rect() {
    use glam::*;
    let size = vec2(65., 35.);
    assert!(rect(
        Mat4::IDENTITY,
        size,
        vec3(-0.2, -0.2, -0.1),
        Vec3::splat(0.5)
    )
    .is_none());
    assert!(rect(Mat4::IDENTITY, size, Vec3::splat(0.1), Vec3::splat(1.)).is_none());
    let r = rect(
        Mat4::IDENTITY,
        size,
        vec3(-0.1, -0.1, 0.2),
        Vec3::splat(0.4),
    )
    .unwrap();
    assert_eq!(r[4], 0.2f32.to_bits());
    assert!(r[0] <= 4 && r[2] >= 4 && r[1] <= 2 && r[3] >= 2);
}
