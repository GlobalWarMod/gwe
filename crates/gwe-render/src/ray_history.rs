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

pub(super) struct History {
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
            80,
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
                            size: 80,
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
        let mut data = [0f32; 20];
        if let Some((matrix, ..)) = prev {
            data[..16].copy_from_slice(&matrix.to_cols_array());
            data[16] = 1.0;
        }
        self.slot ^= 1;
        device.write_buffer(&self.params, 0, bytemuck::cast_slice(&data));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
