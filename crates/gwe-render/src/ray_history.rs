use super::*;

#[derive(Clone, Copy, Default)]
pub(super) struct Lighting {
    pub env: Environment,
    pub torch: bool,
    pub underground: bool,
    pub flash: f32,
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
}

const ACTORS: usize = 8;
const JOINTS: usize = 12;
const RIGID_START: usize = 20 + ACTORS * JOINTS * 8;
const PARAM_FLOATS: usize = RIGID_START + rt_objects::RIGID_LIMIT * rt_objects::RIGID_FLOATS;

struct Pose {
    id: u64,
    centers: [Vec3; JOINTS],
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
    ) {
        self.current.clear();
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
        for (distance, index) in nearest {
            if !distance.is_finite() {
                break;
            }
            let actor = &actors[index];
            let old = self.previous.iter().find(|p| p.id == actor.id);
            let mut centers = [Vec3::NAN; JOINTS];
            for (j, &(bone, bind)) in parts.iter().take(JOINTS).enumerate() {
                let offset = (index * stride + bone) * 16;
                let Some(cols) = palettes.get(offset..offset + 16) else {
                    continue;
                };
                let world = actor.model * Mat4::from_cols_slice(cols) * bind;
                let center = world.w_axis.truncate();
                if !center.is_finite() {
                    continue;
                }
                centers[j] = center;
                let Some(last) = old else {
                    continue;
                };
                let delta = last.centers[j] - center;
                if !delta.is_finite() || delta.length_squared() > 0.75 * 0.75 {
                    continue;
                }
                let base = 20 + count * 8;
                data[base..base + 3].copy_from_slice(&center.to_array());
                data[base + 4..base + 7].copy_from_slice(&delta.to_array());
                count += 1;
            }
            self.current.push(Pose {
                id: actor.id,
                centers,
            });
        }
        data[17] = count as f32;
        std::mem::swap(&mut self.previous, &mut self.current);
    }
}

pub(super) struct History {
    motion: Motion,
    pub layout: BindGroupLayout,
    params: Buffer,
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
        let size = u64::from(t.width) * u64::from(t.height) * 8;
        let caps = d.capabilities();
        if !caps.fragment_history
            || caps.max_bind_groups < 4
            || size > caps.max_storage_binding.min(caps.max_buffer_size)
        {
            return Err(RhiError::Backend("unsupported RT history storage".into()));
        }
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
        let mut data = [0f32; PARAM_FLOATS];
        if prev.is_none() {
            self.motion.previous.clear();
        }
        self.motion
            .capture(&mut data, eye, actors, palettes, rig.stride, &rig.parts);
        if let Some(objects) = objects {
            if rigid_motion {
                data[18] = objects.capture(&mut data[RIGID_START..], eye) as f32;
            } else {
                objects.reset_motion();
            }
        }
        if let Some((matrix, ..)) = prev {
            data[..16].copy_from_slice(&matrix.to_cols_array());
            data[16] = 1.0;
        }
        self.slot ^= 1;
        let used = RIGID_START + data[18] as usize * rt_objects::RIGID_FLOATS;
        device.write_buffer(&self.params, 0, bytemuck::cast_slice(&data[..used]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(data[17], 1.); // A teleported actor has no usable velocity.
        assert_eq!(&data[20..23], &[1.5, 1., 0.25]);
        assert_eq!(&data[24..27], &[-0.5, 0., -0.25]);
        motion.capture(&mut data, Vec3::ZERO, &[], &[], 1, &parts);
        assert!(motion.previous.is_empty());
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
    fn history_rejects_camera_cuts_and_budget_changes() {
        let keep = |pos, dir, b| reusable(Vec3::ZERO, pos, Vec3::Z, dir, 1.0, b);
        assert!(keep(Vec3::X * 0.02, Vec3::Z, 1.0));
        assert!(!keep(Vec3::X * 5.0, Vec3::Z, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::X, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::Z, 0.75));
    }
}
