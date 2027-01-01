use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct Lighting {
    pub env: Environment,
    pub celestial: Option<(Environment, f32)>,
    pub torch: bool,
    pub underground: bool,
    pub flash: f32,
    pub wetness: f32,
    pub snow_depth: f32,
    pub cloud_shadow: f32,
}

impl Lighting {
    fn stable(self, last: Self) -> bool {
        if self.torch != last.torch || self.underground != last.underground {
            return false;
        }
        if self.underground {
            return true;
        }
        let sun = |e: Environment| Vec3::from_array(e.sun_color) * e.sun_intensity;
        let delta = |a, b| Vec3::from_array(a).distance_squared(Vec3::from_array(b));
        (self.flash - last.flash).abs() < 0.04
            && delta(self.env.ambient, last.env.ambient) < 0.04_f32.powi(2)
            && sun(self.env).distance_squared(sun(last.env)) < 0.08_f32.powi(2)
            && delta(self.env.sun_dir, last.env.sun_dir) < 0.05_f32.powi(2)
    }

    fn rejection(self, last: Self, guard: f32) -> f32 {
        let guard = guard.clamp(0.0, 1.0);
        if !guard.is_finite() || guard <= 0.0 || self.underground {
            return 0.0;
        }

        let sun = |e: Environment| Vec3::from_array(e.sun_color) * e.sun_intensity;
        let distance = |a, b| Vec3::from_array(a).distance(Vec3::from_array(b));
        let (env, baked) = self.celestial.unwrap_or((self.env, 1.0));
        let (last_env, last_baked) = last.celestial.unwrap_or((last.env, 1.0));
        let change = ((self.flash - last.flash).abs() / 0.04)
            .max(distance(env.ambient, last_env.ambient) / 0.04)
            .max(sun(env).distance(sun(last_env)) / 0.08)
            .max(distance(env.sun_dir, last_env.sun_dir) / 0.05)
            .max((baked - last_baked).abs() / 0.08)
            .max((self.wetness - last.wetness).abs() / 0.12)
            .max((self.snow_depth - last.snow_depth).abs() / 1.2)
            .max((self.cloud_shadow - last.cloud_shadow).abs() / 0.15);
        // Keep small frame-to-frame weather interpolation below the dead zone.
        let t = ((change - 0.05) / 0.95).clamp(0.0, 1.0);
        guard * t * t * (3.0 - 2.0 * t)
    }
}

const ACTORS: usize = 8;
const JOINTS: usize = 12;
// RtHistoryParams in ray_temporal.wgsl. Put the largest optional array last
// so camera-only reprojection needs just the 80-byte header every frame.
const HEADER: usize = 20;
const ACTOR_START: usize = HEADER + rt_objects::RIGID_LIMIT * rt_objects::RIGID_FLOATS;
const JOINT_START: usize = ACTOR_START + ACTORS * 8;
const JOINT_FLOATS: usize = 16;
const PARAM_FLOATS: usize = JOINT_START + ACTORS * JOINTS * JOINT_FLOATS;

fn upload_len(joints: usize, rigid: usize) -> usize {
    if joints > 0 {
        JOINT_START + joints * JOINT_FLOATS
    } else {
        HEADER + rigid * rt_objects::RIGID_FLOATS
    }
}

struct Pose {
    id: u64,
    bones: [Mat4; JOINTS],
}

#[derive(Default)]
struct Motion {
    previous: Vec<Pose>,
    current: Vec<Pose>,
}

impl Motion {
    fn capture(
        &mut self,
        data: &mut [f32; PARAM_FLOATS],
        eye: Vec3,
        actors: &[crate::crowd::Actor],
        palettes: &[f32],
        stride: usize,
        parts: &[(usize, Mat4)],
    ) -> usize {
        self.current.clear();
        data[17] = 0.0;
        if actors.is_empty() || parts.is_empty() {
            self.previous.clear();
            return 0;
        }
        let mut nearest = [(f32::INFINITY, 0usize); ACTORS];
        for (index, actor) in actors.iter().enumerate() {
            let d = actor.model.w_axis.truncate().distance_squared(eye);
            if actor.mask == 0 || !d.is_finite() || d >= nearest[ACTORS - 1].0 {
                continue;
            }
            let slot = nearest.partition_point(|entry| entry.0 <= d);
            nearest[slot..].rotate_right(1);
            nearest[slot] = (d, index);
        }
        let mut count = 0;
        let mut bodies = 0;
        let mut has_transform = false;
        for (distance, index) in nearest {
            if !distance.is_finite() {
                break;
            }
            let actor = &actors[index];
            let old = self.previous.iter().find(|p| p.id == actor.id);
            let mut bones = [Mat4::ZERO; JOINTS];
            let first = count;
            let mut low = Vec3::splat(f32::INFINITY);
            let mut high = -low;
            for (j, &(bone, bind)) in parts.iter().take(JOINTS).enumerate() {
                let offset = (index * stride + bone) * 16;
                let Some(cols) = palettes.get(offset..offset + 16) else {
                    continue;
                };
                // Centre the transform on the fitted box, keeping the bone's
                // original axes. The fit itself includes non-uniform scale.
                let mut world = actor.model * Mat4::from_cols_slice(cols);
                world.w_axis = world * bind.w_axis;
                let center = world.w_axis.truncate();
                if !world.is_finite() || world.determinant().abs() < 1e-8 {
                    continue;
                }
                bones[j] = world;
                if self.previous.is_empty() {
                    continue;
                }
                // A new or teleported joint must still compete for its pixels.
                // Otherwise a nearby limb (or a different actor) claims them.
                let base = JOINT_START + count * JOINT_FLOATS;
                data[base..base + 3].copy_from_slice(&center.to_array());
                low = low.min(center);
                high = high.max(center);
                count += 1;
                let previous = old.map_or(Mat4::ZERO, |last| last.bones[j]);
                let origin = previous.w_axis.truncate();
                if previous == Mat4::ZERO || origin.distance_squared(center) > 0.75 * 0.75 {
                    data[base + 3] = -1.;
                    continue;
                }
                // Transform only the local offset in the shader. Using the
                // centres as origins avoids subtracting two large translations.
                let mut relative = previous * world.inverse();
                relative.w_axis = previous.w_axis;
                has_transform = true;
                data[base + 3] = 0.;
                data[base + 4..base + 16]
                    .copy_from_slice(&relative.transpose().to_cols_array()[..12]);
            }
            if count > first {
                let base = ACTOR_START + bodies * 8;
                data[base..base + 4].copy_from_slice(&low.extend(first as f32).to_array());
                data[base + 4..base + 8].copy_from_slice(&high.extend(count as f32).to_array());
                bodies += 1;
            }
            self.current.push(Pose {
                id: actor.id,
                bones,
            });
        }
        std::mem::swap(&mut self.previous, &mut self.current);
        if !has_transform {
            return 0;
        }
        data[17] = bodies as f32;
        count
    }
}

pub(super) struct History {
    motion: Motion,
    pub layout: BindGroupLayout,
    pub(super) reflections: bool,
    params: Buffer,
    staging: Box<[f32; PARAM_FLOATS]>,
    groups: [BindGroup; 2],
    previous: Option<(Mat4, Vec3, Vec3, f32, Lighting)>,
    slot: usize,
}

fn reusable(old: Vec3, eye: Vec3, prior: Vec3, direction: Vec3, before: f32, budget: f32) -> bool {
    old.distance_squared(eye) < 4.0 && prior.dot(direction) > 0.9 && budget == before
}

impl History {
    pub fn new(r: &Renderer) -> Result<Self, RhiError> {
        let d = &r.device;
        let t = &r.view_targets[PRIMARY_VIEW_INDEX];
        let base_size = u64::from(t.width) * u64::from(t.height) * 8;
        let caps = d.capabilities();
        if !caps.fragment_history
            || caps.max_bind_groups < 4
            || base_size > caps.max_storage_binding.min(caps.max_buffer_size)
        {
            return Err(RhiError::Backend("unsupported RT history storage".into()));
        }
        let reflections_requested = r.ray_options.variant(r.visual_flags).reflection_temporal;
        let size_limit = caps.max_storage_binding.min(caps.max_buffer_size);
        let reflections = reflections_requested && base_size <= size_limit / 2;
        if reflections_requested && !reflections {
            log::warn!("RT reflection temporal disabled: history storage limit");
        }
        let size = if reflections { base_size * 2 } else { base_size };
        let entry = |binding, ty| BindGroupLayoutEntry {
            binding,
            visibility: ShaderStages::FRAGMENT,
            ty,
        };
        let layout = d.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "RT history".into(),
            entries: vec![
                entry(0, BindingType::UniformBuffer),
                entry(1, BindingType::StorageBufferReadOnly),
                entry(2, BindingType::StorageBufferReadWrite),
            ],
        })?;
        let params = d.create_buffer(&BufferDesc::new(
            "RT reprojection",
            (PARAM_FLOATS * 4) as u64,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let make = || d.create_buffer(&BufferDesc::new("RT history", size, BufferUsage::STORAGE));
        let a = make()?;
        let b = make()?;
        let bind = |read: &Buffer, write: &Buffer| {
            d.create_bind_group(&BindGroupDesc {
                layout: layout.clone(),
                label: "RT history".into(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: params.clone(),
                            offset: 0,
                            size: (PARAM_FLOATS * 4) as u64,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::StorageBuffer {
                            buffer: read.clone(),
                            offset: 0,
                            size,
                        },
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::StorageBuffer {
                            buffer: write.clone(),
                            offset: 0,
                            size,
                        },
                    },
                ],
            })
        };
        let groups = [bind(&a, &b)?, bind(&b, &a)?];
        Ok(Self {
            layout,
            params,
            staging: Box::new([0.; PARAM_FLOATS]),
            reflections,
            groups,
            motion: Motion::default(),
            previous: None,
            slot: 0,
        })
    }
    pub fn reset(&mut self) {
        self.previous = None;
    }

    pub fn group(&self) -> &BindGroup {
        &self.groups[self.slot]
    }
    pub fn prepare(
        &mut self,
        device: &dyn Device,
        camera: crate::view::Camera,
        aspect: f32,
        budget: f32,
        lighting: Lighting,
        guard: f32,
        actors: &[crate::crowd::Actor],
        palettes: &[f32],
        rig: &local_skin::RayActors,
        objects: Option<&mut rt_objects::Objects>,
        rigid_motion: bool,
    ) {
        if budget <= 0.0 {
            self.previous = None;
            return;
        }
        let eye = camera.position;
        let dir = (camera.target - eye).normalize_or_zero();
        let vp = camera.view_proj(aspect);
        let prev = self
            .previous
            .replace((vp, eye, dir, budget, lighting))
            .filter(|&(_, p, d, b, last)| {
                reusable(p, eye, d, dir, b, budget)
                    && lighting.stable(last)
                    // The flashlight cone moves much faster than the camera.
                    && (!lighting.torch || (d.dot(dir) > 0.998 && p.distance_squared(eye) < 0.09))
            });
        let data = self.staging.as_mut();
        // Every referenced entry is overwritten. Zero counts hide the tail
        // left by a larger crowd or a frame with motion enabled.
        data[..HEADER].fill(0.);
        if prev.is_none() {
            self.motion.previous.clear();
        }
        let joints = self
            .motion
            .capture(data, eye, actors, palettes, rig.stride, &rig.parts);
        if let Some(objects) = objects {
            if rigid_motion {
                data[18] = objects.capture(&mut data[HEADER..ACTOR_START], eye) as f32;
            } else {
                objects.reset_motion();
            }
        }
        if let Some((matrix, _, _, _, last)) = prev {
            data[..16].copy_from_slice(&matrix.to_cols_array());
            data[16] = 1.0;
            data[19] = lighting.rejection(last, guard);
        }
        self.slot ^= 1;
        let used = upload_len(joints, data[18] as usize);
        device.write_buffer(&self.params, 0, bytemuck::cast_slice(&data[..used]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reproject_joint(slot: &[f32], point: Vec3) -> Vec3 {
        let offset = (point - Vec3::from_slice(slot)).extend(1.);
        let row = |i: usize| glam::Vec4::from_slice(&slot[i..]).dot(offset);
        Vec3::new(row(4), row(8), row(12))
    }

    #[test]
    fn upload_covers_only_the_referenced_motion_records() {
        assert_eq!(upload_len(0, 0) * 4, 80);
        assert_eq!(upload_len(0, 1) * 4, 80 + 160);
        assert_eq!(upload_len(0, 8), ACTOR_START);
        assert_eq!(upload_len(1, 0) * 4, 80 + 8 * 160 + 8 * 32 + 64);
        assert_eq!(upload_len(96, 8), PARAM_FLOATS);
    }

    #[test]
    fn rotation_moves_the_surface_even_when_the_joint_centre_is_fixed() {
        let mut motion = Motion::default();
        let mut data = [0.; PARAM_FLOATS];
        let center = Vec3::new(-200., 4., 128.);
        let actors = [crate::crowd::Actor {
            id: 1,
            mask: 1,
            model: Mat4::from_translation(center),
        }];
        let parts = [(0, Mat4::from_scale(Vec3::new(0.1, 0.3, 0.2)))];
        let mut frame = |pose: Mat4| {
            motion.capture(&mut data, center, &actors, &pose.to_cols_array(), 1, &parts)
        };
        assert_eq!(frame(Mat4::IDENTITY), 0);
        assert_eq!(frame(Mat4::ZERO), 0);
        assert_eq!(frame(Mat4::IDENTITY), 0);
        assert_eq!(frame(Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2)), 1);
        let point = center + Vec3::Y * 0.25;
        let old = reproject_joint(&data[JOINT_START..], point);
        assert!(old.distance(center + Vec3::X * 0.25) < 1e-5);
    }

    #[test]
    fn actor_bounds_address_only_their_own_valid_joint_range() {
        let actors: Vec<_> = (0..10)
            .rev()
            .map(|id| crate::crowd::Actor {
                id,
                mask: 1,
                model: Mat4::from_translation(Vec3::X * id as f32),
            })
            .collect();
        let parts = [(0, Mat4::IDENTITY), (1, Mat4::from_translation(Vec3::Y))];
        let poses = [Mat4::IDENTITY.to_cols_array(); 20];
        let mut motion = Motion::default();
        let mut data = [0.; PARAM_FLOATS];
        for expected in [0, ACTORS * 2] {
            let count = motion.capture(
                &mut data,
                Vec3::ZERO,
                &actors,
                bytemuck::cast_slice(&poses),
                2,
                &parts,
            );
            assert_eq!(count, expected);
        }
        assert_eq!(data[17], ACTORS as f32);
        for i in 0..ACTORS {
            let x = i as f32;
            let base = ACTOR_START + i * 8;
            assert_eq!(
                &data[base..base + 8],
                &[x, 0., 0., 2. * x, x, 1., 0., 2. * x + 2.]
            );
        }
    }

    #[test]
    fn motion_matches_actor_ids_and_tracks_bone_animation() {
        let actor = |id, x| crate::crowd::Actor {
            id,
            mask: 1,
            model: Mat4::from_translation(Vec3::X * x),
        };
        let mut motion = Motion::default();
        let mut data = [0.; PARAM_FLOATS];
        let parts = [(0, Mat4::from_translation(Vec3::Y))];
        let mut poses = [Mat4::IDENTITY.to_cols_array(); 2];
        motion.capture(
            &mut data,
            Vec3::ZERO,
            &[actor(1, 2.), actor(2, 1.)],
            bytemuck::cast_slice(&poses),
            1,
            &parts,
        );
        assert_eq!(data[17], 0.);
        poses[0] = Mat4::from_translation(Vec3::Z * 0.25).to_cols_array();
        motion.capture(
            &mut data,
            Vec3::ZERO,
            &[actor(2, 1.5), actor(1, 5.)],
            bytemuck::cast_slice(&poses),
            1,
            &parts,
        );
        assert_eq!(data[17], 2.);
        // The second actor teleported. Its nearest joint vetoes history.
        assert_eq!(data[JOINT_START + JOINT_FLOATS + 3], -1.);
        assert_eq!(
            &data[ACTOR_START..ACTOR_START + 8],
            &[1.5, 1., 0.25, 0., 1.5, 1., 0.25, 1.]
        );
        let point = Vec3::new(1.5, 1., 0.25);
        assert_eq!(
            reproject_joint(&data[JOINT_START..], point),
            Vec3::new(1., 1., 0.)
        );
        motion.capture(&mut data, Vec3::ZERO, &[], &[], 1, &parts);
        assert!(motion.previous.is_empty());
        assert_eq!(data[17], 0.);
    }

    #[test]
    fn new_actor_blocks_neighbour_history_for_one_frame() {
        let actors = [(1, 0.), (2, 0.2)].map(|(id, x)| crate::crowd::Actor {
            id,
            mask: 1,
            model: Mat4::from_translation(Vec3::X * x),
        });
        let poses = [Mat4::IDENTITY.to_cols_array(); 2];
        let mut motion = Motion::default();
        let mut data = [0.; PARAM_FLOATS];
        let mut frame = |n, data: &mut [f32; PARAM_FLOATS]| {
            motion.capture(
                data,
                Vec3::ZERO,
                &actors[..n],
                bytemuck::cast_slice(&poses),
                1,
                &[(0, Mat4::IDENTITY)],
            )
        };
        assert_eq!(frame(1, &mut data), 0);
        assert_eq!(frame(2, &mut data), 2);
        assert_eq!(data[17], 2.);
        assert_eq!(data[JOINT_START + 3], 0.);
        let second = JOINT_START + JOINT_FLOATS;
        assert_eq!(&data[second..second + 4], &[0.2, 0., 0., -1.]);
        assert_eq!(frame(2, &mut data), 2);
        assert_eq!(data[second + 3], 0.);
    }

    #[test]
    fn motion_guards_use_one_history_fetch_and_compile_out_for_camera_only() {
        let shader = |vars| crate::shader_files::load_shader("ray_temporal.wgsl", false, vars);
        let camera = shader(&[]);
        let motion = shader(&[("rt_motion_vectors", "1")]);
        for src in [&camera, &motion] {
            assert_eq!(src.matches("rt_prior[").count(), 1);
        }
        for guard in ["bone.center.w < 0.0", "let tap_error ="] {
            assert!(motion.contains(guard));
            assert!(!camera.contains(guard));
        }
    }

    #[test]
    fn abrupt_lighting_changes_invalidate_history_but_gradual_weather_does_not() {
        let start = Lighting::default();
        let mut next = start;
        next.env.sun_intensity += 0.002;
        assert!(next.stable(start));
        next.env.sun_intensity += 0.25;
        assert!(!next.stable(start));
        for change in [
            Lighting {
                torch: true,
                ..start
            },
            Lighting {
                underground: true,
                ..start
            },
            Lighting {
                flash: 0.5,
                ..start
            },
        ] {
            assert!(!change.stable(start));
            assert!(!start.stable(change));
        }
    }

    #[test]
    fn guard_fades_reuse_during_lighting_changes() {
        let start = Lighting::default();
        let mut next = start;
        next.env.sun_intensity += 0.002;
        assert_eq!(next.rejection(start, 1.0), 0.0);
        next.env.sun_intensity += 0.02;
        assert!(next.stable(start));
        let rejection = next.rejection(start, 1.0);
        assert!((0.2..0.8).contains(&rejection));
        assert_eq!(next.rejection(start, 0.0), 0.0);
        assert_eq!(next.rejection(start, 0.5), 0.5 * rejection);
        assert_eq!(start.rejection(next, 1.0), rejection);
        assert_eq!(next.rejection(next, 1.0), 0.0);
    }

    #[test]
    fn weather_jumps_reject_history_outdoors() {
        let start = Lighting::default();
        for jump in [
            Lighting {
                wetness: 0.4,
                ..start
            },
            Lighting {
                snow_depth: 2.0,
                ..start
            },
            Lighting {
                cloud_shadow: 0.5,
                ..start
            },
            Lighting {
                celestial: Some((start.env, 0.8)),
                ..start
            },
        ] {
            assert!(jump.stable(start));
            assert_eq!(jump.rejection(start, 1.0), 1.0);
            assert_eq!(jump.rejection(start, 0.0), 0.0);
            let indoors = |weather| Lighting {
                underground: true,
                ..weather
            };
            assert_eq!(indoors(jump).rejection(indoors(start), 1.0), 0.0);
        }
    }

    #[test]
    fn temporal_variants_use_lighting_rejection_before_reading_history() {
        for variant in ["rt_temporal_reactive", "rt_motion_vectors", "rt_reflection_temporal"] {
            let source = crate::shader_files::load_shader(
                "ray_temporal.wgsl",
                false,
                &[(variant, "1")],
            );
            let consumers = if variant == "rt_reflection_temporal" { 2 } else { 1 };
            assert_eq!(source.matches("1.0 - rt_history.state.w").count(), consumers);
            assert_eq!(
                source.matches("history_gain > 0.0 && rt_history.state.x > 0.5").count(),
                consumers,
            );
        }
    }

    #[test]
    fn history_rejects_camera_cuts_and_budget_changes() {
        let keep = |pos, dir, b| reusable(Vec3::ZERO, pos, Vec3::Z, dir, 1.0, b);
        assert!(keep(Vec3::X * 0.02, Vec3::Z, 1.0));
        assert!(!keep(Vec3::X * 5.0, Vec3::Z, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::X, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::Z, 0.75));
    }
}
