use super::*;

pub(super) struct History {
    pub layout: BindGroupLayout,
    params: Buffer,
    groups: [BindGroup; 2],
    previous: Option<(Mat4, Vec3, Vec3, f32)>,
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
            .replace((vp, eye, dir, budget))
            .filter(|&(_, p, d, b)| reusable(p, eye, d, dir, b, budget));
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
    fn history_rejects_camera_cuts_and_budget_changes() {
        let keep = |pos, dir, b| reusable(Vec3::ZERO, pos, Vec3::Z, dir, 1.0, b);
        assert!(keep(Vec3::X * 0.02, Vec3::Z, 1.0));
        assert!(!keep(Vec3::X * 5.0, Vec3::Z, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::X, 1.0));
        assert!(!keep(Vec3::ZERO, Vec3::Z, 0.75));
    }
}
