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
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: buffer.clone(),
                            offset: 0,
                            size,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::UniformBuffer {
                            buffer: r.cutaway_uniform.clone(),
                            offset: 0,
                            size: CUTAWAY_UNIFORM_BYTES,
                        },
                    },
                ],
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

// All local bounce readers use a 0.5 threshold. Keep the fractional
// payload below 0.25 so older shaders retain exactly the same switch.
fn local_effects(bounce: bool, guard: f32, mist: f32) -> f32 {
    let code = (guard.clamp(0.0, 1.0) * 255.0).round();
    let mist_code = (mist.clamp(0.0, 1.0) * 255.0).round();
    u8::from(bounce) as f32 + (code + 256.0 * mist_code) / 262144.0
}

#[test]
fn ray_options_local_effects_preserve_bounce() {
    for bounce in [false, true] {
        for code in 0..=255 {
            let mist = 255 - code;
            let packed = local_effects(bounce, code as f32 / 255.0, mist as f32 / 255.0);
            assert_eq!(packed > 0.5, bounce);
            let bits = (packed.fract() * 262144.0) as u32;
            assert_eq!(bits & 255, code);
            assert_eq!(bits >> 8, mist);
        }
    }
}

impl Renderer {
    pub(super) fn record_local_maps(&self, encoder: &mut dyn CommandEncoder) {
        let maps = &self.gbuffer[PRIMARY_VIEW_INDEX].local;
        let cam = &self.views[PRIMARY_VIEW_INDEX].camera;
        let mut data = [0f32; PARAM_BYTES as usize / 4];
        let opt = self.ray_options;
        let (quality, bounces, dynamic) = super::ray_budget::effect_quality(
            opt.budget_profile, self.ray_budget, self.indirect_quality,
            opt.bounce_limit(), opt.gi_dynamic,
        );
        // 9 flags + 2 quality + 7 GI + 6 reflection bits fit exactly in f32.
        data[36] = ((self.visual_flags & 511) | (quality[0] << 9)
            | (self.ray_strength[0] << 11) | (self.ray_strength[1] << 18)) as f32;
        data[38] = self.history_weight;
        data[39] = quality[1] as f32;
        data[37] = local_effects(self.local_bounce, opt.history_guard, opt.ground_mist);
        let flag = |value| if value { 1.0 } else { 0.0 };
        data[40..44].copy_from_slice(&[flag(dynamic), bounces as f32,
            opt.gi_second_strength.clamp(0.0, 2.0), opt.volume as f32]);
        data[44..48].copy_from_slice(&[opt.shadow_radius, flag(opt.shadow_isolation),
            opt.roughness, opt.density]);
        if dynamic && self.bullet_fx.settings().enabled && self.visual_flags & VISUAL_RT_GI != 0 {
            let distance = |pos| cam.position.distance_squared(Vec3::from_array(pos));
            if let Some(f) = self.bullet_fx.flashes().iter()
                .filter(|f| f.age < f.life && distance(f.pos) < 400.0)
                .min_by(|a, b| distance(a.pos).total_cmp(&distance(b.pos))) {
                data[48..51].copy_from_slice(&f.pos);
                data[51] = crate::bullet_fx::flash_alpha(f.age, f.life);
            }
        }
        data[52..56].copy_from_slice(&[opt.resolution_scale, flag(opt.checkerboard),
            flag(opt.denoiser) * (1.0 + flag(opt.gi_fast_half))
                + 0.125 * flag(opt.contact_fine) + 0.25 * flag(opt.gi_edge_guard),
            opt.geometry_debug as f32]);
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
                                false, // Cutaway only affects the primary cascades.
                                &mut alpha,
                                &mut material,
                            );
                        }
                    }
                    self.record_local_skin(pe, &slot.pass.1, &slot.batch.1);
                });
            }
        }
        // Preserve the > 0.5 depth-map test used by reflections and volume.
        // 0/1 mean off/map, -1/2 enable object rays without/with that map.
        if self.flashlight
            && opt.dynamic_objects
            && self.ray_budget > 0.0
            && self.ray_lighting.is_some()
            && !self.rt_object_triangles().1.is_empty()
        {
            data[32] = if data[32] > 0.5 { 2.0 } else { -1.0 };
        }
        self.device
            .write_buffer(&maps.params, 0, bytemuck::cast_slice(&data));
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{gpu_test_lock, render_bytes, test_world};
    use super::*;
    use gwe_rhi::{DeviceDesc, RhiInstance};
    use gwe_rhi_wgpu::WgpuInstance;

    #[test]
    fn flashlight_object_shadow_moves_and_clears_without_depth_maps() {
        let _gpu = gpu_test_lock();
        let Ok(instance) = WgpuInstance::new() else {
            return;
        };
        let Ok(raw) = instance.open_device(
            None,
            &DeviceDesc {
                rt_profile: Some(3),
                ..Default::default()
            },
        ) else {
            return;
        };
        let device: Arc<dyn Device> = Arc::from(raw);
        if !device.capabilities().rt || device.ray_triangle_limit() < 2 {
            return;
        }
        let mut r = Renderer::new_primary(
            device.clone(),
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr: true,
            },
        )
        .unwrap();
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 2.), Vec3::Y, 60.);
        r.set_environment(Environment {
            sun_intensity: 0.,
            ..Environment::default()
        });
        // The narrow blue door sits halfway to the red wall. The shoulder
        // offset puts its shadow on visible wall pixels left of the door.
        let (mut mesh, textures, batches) = test_world();
        for (i, v) in mesh
            .vertices
            .chunks_exact_mut(WORLD_VERTEX_FLOATS)
            .enumerate()
        {
            if i < 4 {
                v[0] += 2.;
            } else {
                v[0] = (v[0] - 2.) * 0.04 - 0.16;
                v[1] = (v[1] - 1.) * 0.22 + 1.;
                v[2] = 1.;
            }
        }
        r.set_next_dynamic_vertices(Some(4..8));
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_deferred(true).unwrap();
        r.set_contact_shadows(false);
        r.set_flashlight(true);
        assert!(r.ray_lighting.is_some());
        let enabled = RayOptions {
            dynamic_objects: true,
            ..Default::default()
        };
        let before = render_bytes(&mut r, &device, 2);
        r.set_ray_options(enabled);
        let left = render_bytes(&mut r, &device, 1);

        // A wide lens must shade both sides of the original silhouette,
        // including the lit wall outside it. A zero radius stays point-like.
        let flags = r.visual_flags;
        r.set_visual_options(flags | VISUAL_RT_SOFT, 60);
        r.set_ray_options(RayOptions {
            shadow_radius: 0.0,
            ..enabled
        });
        assert!(render_bytes(&mut r, &device, 1) == left, "zero lens radius");
        let mut standard = None;
        for shadow_filter in [false, true] {
            r.set_ray_options(RayOptions {
                shadow_radius: 3.0,
                shadow_filter,
                ..enabled
            });
            let soft = render_bytes(&mut r, &device, 1);
            assert!(render_bytes(&mut r, &device, 1) == soft, "unstable penumbra");
            let mut inside = 0;
            let mut outside = 0;
            for ((lit, hard), wide) in before
                .chunks_exact(4)
                .zip(left.chunks_exact(4))
                .zip(soft.chunks_exact(4))
            {
                assert!(wide[0] <= lit[0]);
                if wide[0] < lit[0] && wide[0] > hard[0] {
                    inside += 1;
                }
                if wide[0] < lit[0] && hard == lit {
                    outside += 1;
                }
            }
            assert!(
                inside > 0 && outside > 0,
                "missing penumbra {inside}/{outside}"
            );
            if let Some(previous) = standard {
                assert!(soft != previous, "lens refinement had no effect");
            }
            standard = Some(soft);
        }
        r.set_visual_options(flags, 60);
        r.set_ray_options(enabled);

        let door = &mut mesh.vertices[4 * WORLD_VERTEX_FLOATS..];
        for v in door.chunks_exact_mut(WORLD_VERTEX_FLOATS) {
            v[0] += 0.43;
        }
        r.update_world_vertices(door, 4..8, 1..2).unwrap();
        let right = render_bytes(&mut r, &device, 1);
        r.set_ray_options(RayOptions::default());
        let after = render_bytes(&mut r, &device, 1);

        // Compare each pose with its own unshadowed reference so moving
        // the raster mesh alone can never satisfy the test.
        for (lit, shaded, on_right) in [(&before, &left, false), (&after, &right, true)] {
            let mut changed = 0;
            for (i, (a, b)) in lit.chunks_exact(4).zip(shaded.chunks_exact(4)).enumerate() {
                if a != b {
                    assert_eq!(i % 128 >= 64, on_right, "stale or displaced shadow");
                    assert!(a[0] > b[0], "only darken the wall");
                    changed += 1;
                }
            }
            assert!(changed > 8, "expected a visible flashlight shadow");
        }
    }
}
