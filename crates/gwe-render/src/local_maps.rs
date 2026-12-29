use super::*;
use glam::Vec3;

pub(super) const PARAM_BYTES: u64 = 56 * 4;

pub(super) fn bounds(mesh: &WorldMesh, start: u32, count: u32) -> ([f32; 4], [u32; 2]) {
    let mut span = [u32::MAX, 0];
    let mut min = Vec3::splat(f32::MAX);
    let mut max = -min;
    for &idx in &mesh.indices[start as usize..start as usize + count as usize] {
        span = [span[0].min(idx), span[1].max(idx)];
        let p = Vec3::from_slice(&mesh.vertices[idx as usize * WORLD_VERTEX_FLOATS..]);
        min = min.min(p);
        max = max.max(p);
    }
    let sphere = ((min + max) * 0.5).extend(min.distance(max) * 0.5);
    (sphere.to_array(), span)
}
struct Slot {
    pass: (Buffer, BindGroup),
    batch: (Buffer, BindGroup),
}
pub(super) struct Maps {
    pub(super) depth: [TextureResource; 2],
    pub(super) params: Buffer,
    slots: Vec<Slot>,
    pub(super) hard_edges: bool,
}
impl Maps {
    pub(super) fn new(r: &Renderer, primary: bool) -> Result<Self, RhiError> {
        let d = &r.device;
        let buf = |size| {
            d.create_buffer(&BufferDesc::new(
                "local-shadow",
                size,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))
        };
        let make = |size| -> Result<_, RhiError> {
            let buffer = buf(size)?;
            let bg = d.create_bind_group(&BindGroupDesc {
                label: "local-depth".into(),
                layout: r.shadow_pass_layout.clone(),
                entries: vec![BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: buffer.clone(),
                        offset: 0,
                        size,
                    },
                }],
            })?;
            Ok((buffer, bg))
        };
        let mut depth = std::array::from_fn(|_| r.shadow_gpu.dummy_depth.clone());
        let mut slots = Vec::new();
        if primary {
            for t in &mut depth {
                *t = d.create_texture(&TextureDesc::new(
                    "local-depth",
                    512,
                    512,
                    DEPTH_FORMAT,
                    TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING,
                ))?;
                slots.push(Slot {
                    pass: make(128)?,
                    batch: make(80)?,
                });
            }
        }
        let params = buf(PARAM_BYTES)?;
        d.write_buffer(&params, 0, &[0; PARAM_BYTES as usize]);
        Ok(Self {
            depth,
            params,
            slots,
            hard_edges: std::env::var("GWE_LOCAL_SHADOW_FILTER").as_deref() == Ok("hard"),
        })
    }
}

impl Renderer {
    pub(super) fn record_local_maps(&self, encoder: &mut dyn CommandEncoder) {
        let maps = &self.gbuffer[PRIMARY_VIEW_INDEX].local;
        let cam = &self.views[PRIMARY_VIEW_INDEX].camera;
        let mut data = [0f32; PARAM_BYTES as usize / 4];
        // 9 flags + 2 quality + 7 GI + 6 reflection bits fit exactly in f32.
        data[36] = ((self.visual_flags & 511) | (self.indirect_quality[0] << 9)
            | (self.ray_strength[0] << 11) | (self.ray_strength[1] << 18)) as f32;
        data[38] = self.history_weight;
        data[39] = self.indirect_quality[1] as f32;
        data[37] = u8::from(self.local_bounce) as f32;
        let opt = self.ray_options;
        let flag = |value| if value { 1.0 } else { 0.0 };
        data[40..44].copy_from_slice(&[flag(opt.gi_dynamic), opt.gi_bounces as f32,
            flag(opt.motion_vectors), opt.volume as f32]);
        data[44..48].copy_from_slice(&[opt.shadow_radius, flag(opt.shadow_isolation),
            opt.roughness, opt.density]);
        if opt.gi_dynamic && self.bullet_fx.settings().enabled && self.visual_flags & VISUAL_RT_GI != 0 {
            let distance = |pos| cam.position.distance_squared(Vec3::from_array(pos));
            if let Some(f) = self.bullet_fx.flashes().iter()
                .filter(|f| f.age < f.life && distance(f.pos) < 400.0)
                .min_by(|a, b| distance(a.pos).total_cmp(&distance(b.pos))) {
                data[48..51].copy_from_slice(&f.pos);
                data[51] = crate::bullet_fx::flash_alpha(f.age, f.life);
            }
        }
        data[52..56].copy_from_slice(&[opt.resolution_scale, flag(opt.checkerboard),
            flag(opt.denoiser), opt.geometry_debug as f32]);
        // Preserve the original full-budget flags (0 soft, 1 hard).
        let reduction = 1.0 - self.ray_budget;
        data[35] = if maps.hard_edges {
            1.0 + reduction
        } else {
            -reduction
        };
        if self.contact_shadows && (self.flashlight || self.underground) {
            let lamps = if self.underground {
                self.indoor_lamps.as_slice()
            } else {
                &[]
            };
            for (i, m) in local_projection::projections(
                cam.position,
                cam.target - cam.position,
                self.flashlight,
                lamps,
            )
            .into_iter()
            .enumerate()
            {
                let Some(local_projection::Projection {
                    matrix,
                    eye,
                    range,
                    index,
                }) = m
                else {
                    continue;
                };
                data[i * 16..i * 16 + 16].copy_from_slice(&matrix.to_cols_array());
                data[32 + i] = 1.;
                if i == 1 {
                    data[34] = index as f32;
                }
                let slot = &maps.slots[i];
                write_mat_pair(&*self.device, &slot.pass.0, &matrix, &Mat4::IDENTITY);
                if let Some(skin) = &self.skinned {
                    self.device.write_buffer(
                        &slot.batch.0,
                        0,
                        &batch_pass_uniform_bytes(&matrix, skin.bones),
                    );
                }
                let desc = RenderPassDesc {
                    label: "local-shadow",
                    colors: Vec::new(),
                    depth: Some(DepthAttachment {
                        view: maps.depth[i].view(),
                        load: LoadOpDepth::Clear(1.),
                        store: StoreOp::Store,
                    }),
                };
                encoder.begin_render_pass(&desc, &mut |pe| {
                    if let Some(world) = &self.world {
                        pe.set_vertex_buffer(0, &world.vb, 0);
                        pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
                        pe.set_bind_group(0, &slot.pass.1, &[]);
                        let mut alpha = None;
                        let mut material = u32::MAX;
                        for b in &world.batches {
                            let center = Vec3::from_slice(&b.bounds);
                            if center.distance_squared(eye) > (range + b.bounds[3]).powi(2) {
                                continue;
                            }
                            self.draw_world_shadow_range(
                                pe,
                                world,
                                b.index_start,
                                b.index_count,
                                b.material,
                                &mut alpha,
                                &mut material,
                            );
                        }
                    }
                    self.record_local_skin(pe, &slot.pass.1, &slot.batch.1);
                });
            }
        }
        self.device
            .write_buffer(&maps.params, 0, bytemuck::cast_slice(&data));
    }
}
