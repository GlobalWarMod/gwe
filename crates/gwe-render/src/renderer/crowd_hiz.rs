use super::Renderer;
use crate::depth_pyramid::DepthPyramid;
use gwe_rhi::*;
const MAX: usize = 4096;
const KERNEL: &str = r#"
@group(0) @binding(0) var z: texture_2d<f32>;
@group(0) @binding(1) var<storage,read_write> args: array<u32>;
@group(0) @binding(2) var<storage,read_write> ids: array<u32>;
var<workgroup> keep: array<u32,64>;
fn visible(i:u32) -> bool {
 let nearest=bitcast<f32>(args[i+9u]);
 if(!(nearest>0.0)){return true;}
 for(var y=args[i+6u];y<=args[i+8u];y++){
 for(var x=args[i+5u];x<=args[i+7u];x++){
 let d=textureLoad(z,vec2<i32>(i32(x),i32(y)),0).x;
 if(!(nearest>d+0.0001)){return true;}
 }}
 return false;
}
@compute @workgroup_size(64)
fn main(@builtin(workgroup_id) group:vec3<u32>, @builtin(local_invocation_index) lane:u32){
 let head=args[group.x*11u+10u];
 let start=head*11u;
 let count=args[start+1u];
 if(lane<count){
    let i=start+lane*11u;
    keep[lane]=select(0u,args[i+3u]+1u,visible(i));
 }
 workgroupBarrier();
 storageBarrier();
 // Stable order also preserves depth ties between overlapping actors.
 if(lane==0u){
    var n=0u;
    for(var j=0u;j<count;j++){
        if(keep[j]!=0u){ids[head+n]=keep[j]-1u;n++;}
    }
    args[start+1u]=n;
    args[start+3u]=0u;
 }
}
"#;

pub(super) struct Cache {
    pyramid: DepthPyramid,
    group: BindGroup,
    pipeline: ComputePipeline,
    args: Buffer,
    ids: Buffer,
    skin: Option<BindGroup>,

    scratch: Vec<[u32; 11]>,
}

impl Cache {
    fn new(device: &dyn Device, depth: &TextureResource) -> Result<Self, RhiError> {
        let pyramid = DepthPyramid::tiles(device, depth, TextureUsage::NONE)?;
        let z = pyramid
            .levels()
            .first()
            .ok_or_else(|| RhiError::Unsupported("small view".into()))?;
        let args = device.create_buffer(&BufferDesc::new(
            "crowd indirect",
            (44 * MAX) as u64,
            BufferUsage::STORAGE | BufferUsage::INDIRECT | BufferUsage::COPY_DST,
        ))?;
        let ids = device.create_buffer(&BufferDesc::new(
            "stable crowd IDs",
            (4 * MAX) as u64,
            BufferUsage::STORAGE,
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
                BindGroupLayoutEntry {
                    binding: 2,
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
                        size: (MAX * 44) as u64,
                    },
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::StorageBuffer {
                        buffer: ids.clone(),
                        offset: 0,
                        size: (4 * MAX) as u64,
                    },
                },
            ],
        })?;
        Ok(Self {
            pyramid,
            group,
            pipeline,
            args,
            ids,
            skin: None,

            scratch: Vec::new(),
        })
    }
}

// Setup is per pixel, but projection and compaction also cost per instance.
// Factory's 15,192-index mesh stayed cheaper as a direct batch even at 1024 actors.
fn worthwhile(indices: u64, instances: u64, pixels: u64) -> bool {
    indices >= 4_000_000.max(2 * pixels).max(16_000 * instances)
}

#[test]
fn crowd_hiz_policy_accounts_for_geometry_per_instance() {
    for n in [256, 1024] {
        assert!(!worthwhile(n * 15_192, n, 1280 * 720));
    }
    assert!(worthwhile(256 * 60_000, 256, 1280 * 720));
    assert!(!worthwhile(256 * 60_000, 256, 3840 * 2160));
}

impl Renderer {
    // Decide before splitting GBuffer: below the break-even workload even
    // building a pyramid costs more than the direct instanced path.
    pub(super) fn use_crowd_hiz(&self, vi: usize) -> bool {
        if self.crowd_actors.is_empty()
            || self
                .skinned
                .as_ref()
                .is_none_or(|s| s.batch_instances_count == 0 || s.batch_bind_group.is_none())
        {
            return false;
        }
        let depth = &self.gbuffer[vi].depth;
        if depth.width().min(depth.height()) < 8 {
            return false;
        }
        let mut instances = 0usize;
        let mut indices = 0u64;
        for part in self.skinned.iter().chain(&self.skin_parts) {
            if part.batch_view_bind_groups.get(vi).is_none() {
                continue;
            }
            for d in part.geometry.draws(vi, 0) {
                instances += d.instances.len();
                if instances > MAX {
                    return false;
                }
                indices += d.instances.len() as u64 * d.indices.len() as u64;
            }
        }
        let pixels = u64::from(depth.width()) * u64::from(depth.height());
        instances > 0 && (self.crowd_hiz_forced || worthwhile(indices, instances as u64, pixels))
    }

    pub(super) fn crowd_indirect(
        &self,
        vi: usize,
        encoder: &mut dyn CommandEncoder,
    ) -> Result<Option<(Buffer, BindGroup)>, RhiError> {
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
        if cache.skin.is_none() {
            let skin = self.skinned.as_ref().unwrap();
            let bindings = [
                (
                    skin.batch_instances.as_ref().unwrap(),
                    skin.batch_instances_cap,
                ),
                (
                    skin.batch_palettes.as_ref().unwrap(),
                    skin.batch_palettes_cap,
                ),
                (&cache.ids, (4 * MAX) as u64),
            ];
            cache.skin = Some(
                self.device.create_bind_group(&BindGroupDesc {
                    label: "compact skin instances".into(),
                    layout: self.skin_batch_storage_layout.clone(),
                    entries: bindings
                        .iter()
                        .enumerate()
                        .map(|(i, (buf, size))| BindGroupEntry {
                            binding: i as u32,
                            resource: BindingResource::StorageBuffer {
                                buffer: (*buf).clone(),
                                offset: 0,
                                size: *size,
                            },
                        })
                        .collect(),
                })?,
            );
        }
        let vp = self.views[vi].camera.view_proj(w as f32 / h as f32);
        let size = glam::vec2(w as f32, h as f32);
        let rows = &mut cache.scratch;
        rows.clear();
        let mut groups = 0;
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
                    let head = rows.len() as u32;
                    let count = (d.instances.end - j).min(64);

                    let mut row = [0; 11];
                    row[..5].copy_from_slice(&[
                        d.indices.len() as u32,
                        count,
                        d.indices.start,
                        idx,
                        head,
                    ]);
                    if let Some((lo, hi)) = part.geometry.probe_bounds(idx as usize) {
                        if let Some(r) = rect(vp, size, lo, hi) {
                            row[5..10].copy_from_slice(&r);
                        }
                    }
                    rows.push(row);
                    // The last word is disjoint from the indirect command and
                    // bounds. Use the first N rows to send N group offsets.
                    if (j - d.instances.start) % 64 == 0 {
                        rows[groups][10] = head;
                        groups += 1;
                    }
                }
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        static FIRST_DISPATCH: std::sync::Once = std::sync::Once::new();
        FIRST_DISPATCH.call_once(|| {
            log::info!(
                "crowd Hi-Z active: view={vi} size={w}x{h} indirect_draws={}",
                groups
            )
        });
        self.device
            .write_buffer(&cache.args, 0, bytemuck::cast_slice(rows));
        cache.pyramid.record(encoder)?;
        encoder.dispatch(
            &cache.pipeline,
            std::slice::from_ref(&cache.group),
            [groups as u32, 1, 1],
        )?;
        Ok(Some((cache.args.clone(), cache.skin.clone().unwrap())))
    }
}

fn rect(vp: glam::Mat4, size: glam::Vec2, lo: glam::Vec3, hi: glam::Vec3) -> Option<[u32; 5]> {
    if !lo.cmple(hi).all() {
        return None;
    }
    // Bound all eight corners in homogeneous space with an interval.
    // Dividing independently widens the rectangle; it cannot shrink it.
    let center = vp * ((lo + hi) * 0.5).extend(1.);
    let half = (hi - lo) * 0.5;
    let extent = vp.x_axis.abs() * half.x + vp.y_axis.abs() * half.y + vp.z_axis.abs() * half.z;
    let low = center - extent;
    let high = center + extent;
    if !low.is_finite() || !high.is_finite() || low.w <= 1e-5 || low.z <= 0. {
        return None;
    }
    // With perspective, z and w grow together. Comparing high.z to low.w
    // mixes opposite corners and rejected even a 1 m box at 40 m. Bound
    // the signed far-plane distance before dividing by positive w.
    let delta = center.z - center.w;
    let radius = (vp.row(2) - vp.row(3)).truncate().abs().dot(half);
    if delta + radius >= 0. {
        return None;
    }
    let lower = glam::vec2(low.x, -high.y);
    let upper = glam::vec2(high.x, -low.y);
    let a_ndc = (lower / low.w).min(lower / high.w);
    let b_ndc = (upper / low.w).max(upper / high.w);
    if a_ndc.min_element() <= -1. || b_ndc.max_element() >= 1. {
        return None;
    }
    let min = (a_ndc * 0.5 + glam::Vec2::splat(0.5)) * size;
    let max = (b_ndc * 0.5 + glam::Vec2::splat(0.5)) * size;
    let nearest = (1. + (delta - radius) / low.w - 0.000001).max(0.0);
    let a = (min.floor() - glam::Vec2::ONE)
        .max(glam::Vec2::ZERO)
        .as_uvec2();
    let b = (max.ceil() + glam::Vec2::ONE)
        .min(size - glam::Vec2::ONE)
        .as_uvec2();

    // Bound the serial texture loads in a single shader lane. Large
    // foreground actors keep their original draw, including at 4K.
    let tiles = b / 8 - a / 8 + glam::UVec2::ONE;
    if tiles.x.saturating_mul(tiles.y) > 256 {
        return None;
    }
    Some([a.x / 8, a.y / 8, b.x / 8, b.y / 8, nearest.to_bits()])
}

#[test]
fn crowd_hiz_conservative_rect() {
    use glam::*;
    let size = vec2(65., 35.);
    assert!(rect(
        Mat4::IDENTITY,
        vec2(3840., 2160.),
        vec3(-0.9, -0.9, 0.1),
        Vec3::splat(0.9)
    )
    .is_none());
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
    assert!((0.19999..=0.2).contains(&f32::from_bits(r[4])));
    assert!(r[0] <= 4 && r[2] >= 4 && r[1] <= 2 && r[3] >= 2);
}

#[test]
fn crowd_hiz_perspective_keeps_depth_correlation() {
    use glam::*;
    let projection = Mat4::from_cols(
        vec4(0.92, 0., 0., 0.), vec4(0., 1.63, 0., 0.),
        vec4(0., 0., -200. / 199.9, -1.), vec4(0., 0., -20. / 199.9, 0.),
    );
    let size = vec2(1280., 720.);
    for yaw in [0., 0.3, -0.8] {
        let view = Mat4::from_rotation_y(yaw);
        let vp = projection * view;
        let center = view.transpose().transform_point3(vec3(0., 0., -40.));
        let half = vec3(0.5, 1., 0.5);
        let r = rect(vp, size, center - half, center + half).unwrap();
        let nearest = f32::from_bits(r[4]);
        assert!(nearest > 0.997);
        for x in [-0.5, 0.5] {
            for y in [-1., 1.] {
                for z in [-0.5, 0.5] {
                    let p = vp * (center + vec3(x, y, z)).extend(1.);
                    assert!(nearest <= p.z / p.w);
                }
            }
        }
    }
    assert!(rect(projection, size, vec3(-1., -1., -210.), vec3(1., 1., -190.)).is_none());
}

#[test]
fn crowd_hiz_gpu_kernel() -> Result<(), RhiError> {
    let Ok(instance) = gwe_rhi_wgpu::WgpuInstance::new() else {
        return Ok(());
    };
    let Ok(device) = instance.open_device(None, &DeviceDesc::default()) else {
        return Ok(());
    };
    if !device.capabilities().supports_depth_cull() || !device.indirect_first_instance() {
        return Ok(());
    }
    let depth = device.create_texture_with_data(
        &TextureDesc::new(
            "crowd depth test",
            17,
            17,
            Format::R32Float,
            TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
        ),
        bytemuck::cast_slice(&[0.4f32; 17 * 17]),
    )?;
    let cache = Cache::new(device.as_ref(), &depth)?;
    let args = [3u32, 1, 0, 5, 0, 0, 0, 2, 2, 0.6f32.to_bits(), 0];
    device.write_buffer(&cache.args, 0, bytemuck::cast_slice(&args));
    let mut encoder = device.begin_encoder("crowd Hi-Z kernel")?;
    cache.pyramid.record(encoder.as_mut())?;
    encoder.dispatch(
        &cache.pipeline,
        std::slice::from_ref(&cache.group),
        [1, 1, 1],
    )?;
    device.submit(vec![encoder.finish()?])
}
