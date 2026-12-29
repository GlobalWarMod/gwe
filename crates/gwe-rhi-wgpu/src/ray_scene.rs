use super::*;
use wgpu::util::DeviceExt;

impl WgpuDevice {
    fn encode_blas(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        label: &str,
        vertices: &[u8],
        indices: &[u8],
    ) -> wgpu::Blas {
        let d = &self.device;
        let upload = |contents: &[u8]| {
            d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("rt-geometry"),
                contents,
                usage: wgpu::BufferUsages::BLAS_INPUT,
            })
        };
        let vb = upload(vertices);
        let ib = upload(indices);
        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: (vertices.len() / 12) as u32,
            index_format: Some(wgpu::IndexFormat::Uint32),
            index_count: Some((indices.len() / 4) as u32),
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };
        let flags = wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE;
        let update_mode = wgpu::AccelerationStructureUpdateMode::Build;
        let blas = d.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some(label),
                flags,
                update_mode,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );
        let geom = wgpu::BlasTriangleGeometry {
            size: &size,
            vertex_buffer: &vb,
            first_vertex: 0,
            vertex_stride: 12,
            index_buffer: Some(&ib),
            first_index: Some(0),
            transform_buffer: None,
            transform_buffer_offset: None,
        };
        encoder.build_acceleration_structures(
            &[wgpu::BlasBuildEntry {
                blas: &blas,
                geometry: wgpu::BlasGeometries::TriangleGeometries(vec![geom]),
            }],
            [],
        );
        blas
    }

    pub(super) fn build_scene(
        &self,
        vertices: &[u8],
        indices: &[u8],
    ) -> Result<Option<(BindGroupLayout, rhi::BindGroup, u32)>, RhiError> {
        use ray_query::Profile;
        let (range, budget) = match Profile::requested() {
            Profile::Off => return Ok(None),
            Profile::Performance => (4, 32),
            Profile::Quality => (9, 64),
            Profile::Experimental => (16, 128),
        };
        let d = &self.device;
        if !self.caps.rt || vertices.is_empty() || indices.is_empty() {
            return Ok(None);
        }
        let limits = d.limits();
        if vertices.len() % 12 != 0
            || indices.len() % 12 != 0
            || indices.len() / 12 > limits.max_blas_primitive_count as usize
            || vertices.len().max(indices.len()) as u64 > limits.max_buffer_size
        {
            return Err(RhiError::Unsupported(
                "ray scene exceeds geometry limits".into(),
            ));
        }
        let (layout, bg, actors) = guarded_validation(d, || {
            let mut encoder = d.create_command_encoder(&Default::default());
            let blas = self.encode_blas(&mut encoder, "rt-static", vertices, indices);
            let capacity = budget.min(limits.max_tlas_instance_count - 1);
            let proxy = if capacity > 0 && limits.max_blas_primitive_count >= 72 {
                let (v, i) = silhouette();
                Some(self.encode_blas(&mut encoder, "rt-actor", &v, &i))
            } else {
                None
            };
            let mut tlas = d.create_tlas(&wgpu::CreateTlasDescriptor {
                label: Some("rt-world"),
                flags: wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
                max_instances: 1 + capacity,
            });
            let mut world = wgpu::TlasInstance::from_blas_untransformed(&blas);
            world.mask = 1;
            tlas[0] = Some(world);
            encoder.build_acceleration_structures([], [&tlas]);
            self.queue.submit([encoder.finish()]);
            let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("rt-layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::AccelerationStructure {
                        vertex_return: false,
                    },
                    count: None,
                }],
            });
            let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rt-world"),
                layout: &layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: tlas.as_binding(),
                }],
            });
            let actors = proxy.map(|proxy| {
                Box::new(Mutex::new(Actors {
                    tlas,
                    proxy,
                    capacity: capacity as usize,
                    previous: Vec::new(),
                    pending: Vec::new(),
                    logged: false,
                }))
            });
            (layout, bg, actors)
        })
        .map_err(RhiError::Backend)?;
        Ok(Some((
            BindGroupLayout::new(WgpuBindGroupLayout(layout)),
            rhi::BindGroup::new(WgpuBindGroup(bg, actors)),
            range,
        )))
    }
}

pub(super) struct Actors {
    tlas: wgpu::Tlas,
    proxy: wgpu::Blas,
    capacity: usize,
    previous: Vec<[f32; 12]>,
    pending: Vec<[f32; 12]>,
    logged: bool,
}

impl Actors {
    pub(super) fn update(&mut self, device: &WgpuDevice, models: &[[f32; 16]]) {
        collect_models(&mut self.pending, models, self.capacity);
        if self.previous == self.pending {
            return;
        }
        // Slot zero always references the original level BLAS.
        for (i, &transform) in self.pending.iter().enumerate() {
            let mut actor = wgpu::TlasInstance::from_blas_transformed(&self.proxy, transform);
            actor.mask = 2;
            self.tlas[i + 1] = Some(actor);
        }
        for i in self.pending.len()..self.previous.len() {
            self.tlas[i + 1] = None;
        }
        let mut encoder = device.device.create_command_encoder(&Default::default());
        encoder.build_acceleration_structures([], [&self.tlas]);
        device.queue.submit([encoder.finish()]);
        if !self.logged && !self.pending.is_empty() {
            eprintln!(
                "RT TLAS: {} NPC instances (capacity {})",
                self.pending.len(),
                self.capacity
            );
            self.logged = true;
        }
        std::mem::swap(&mut self.previous, &mut self.pending);
    }
}

fn collect_models(out: &mut Vec<[f32; 12]>, models: &[[f32; 16]], capacity: usize) {
    out.clear();
    out.extend(
        models
            .iter()
            .filter_map(|m| {
                if !m.iter().all(|v| v.is_finite())
                    || [m[3], m[7], m[11], m[15]] != [0., 0., 0., 1.]
                {
                    return None;
                }
                // Vulkan requires an invertible linear part.
                let det = m[0] * (m[5] * m[10] - m[6] * m[9]) - m[4] * (m[1] * m[10] - m[2] * m[9])
                    + m[8] * (m[1] * m[6] - m[2] * m[5]);
                if !det.is_finite() || det.abs() < 1e-10 {
                    return None;
                }
                Some(std::array::from_fn(|i| m[(i % 4) * 4 + i / 4]))
            })
            .take(capacity),
    );
}

// Six closed boxes in metres, centred over the actor's feet.
fn silhouette() -> (Vec<u8>, Vec<u8>) {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let parts: [[f32; 5]; 6] = [
        [0., 1.53, 1.80, 0.11, 0.12],
        [0., 0.82, 1.53, 0.20, 0.14],
        [-0.27, 0.85, 1.48, 0.07, 0.08],
        [0.27, 0.85, 1.48, 0.07, 0.08],
        [-0.11, 0., 0.82, 0.09, 0.11],
        [0.11, 0., 0.82, 0.09, 0.11],
    ];
    for [x, bottom, top, w, d] in parts {
        let base = (vertices.len() / 12) as u32;
        for z in [-d, d] {
            for y in [bottom, top] {
                for px in [x - w, x + w] {
                    for v in [px, y, z] {
                        vertices.extend(v.to_le_bytes());
                    }
                }
            }
        }
        for i in [
            0, 2, 1, 1, 2, 3, 4, 5, 6, 5, 7, 6, 0, 4, 2, 2, 4, 6, 1, 3, 5, 3, 7, 5, 0, 1, 4, 1, 5,
            4, 2, 6, 3, 3, 6, 7,
        ] {
            indices.extend((base + i).to_le_bytes());
        }
    }
    (vertices, indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_affine_instances_can_be_cleared() {
        let mut rows = vec![];
        let model = [
            0., 0., -1., 0., 0., 1., 0., 0., 1., 0., 0., 0., 4., 5., 6., 1.,
        ];
        let mut singular = model;
        singular[5] = 0.;
        let mut other = model;
        other[12] = 12.;
        collect_models(&mut rows, &[[f32::NAN; 16], singular, model, other], 1);
        assert_eq!(rows, [[0., 0., 1., 4., 0., 1., 0., 5., -1., 0., 0., 6.]]);
        collect_models(&mut rows, &[], 1);
        assert!(rows.is_empty());
    }

    #[test]
    fn proxy_indices_are_in_bounds() {
        let (v, i) = silhouette();
        assert_eq!((v.len(), i.len()), (48 * 12, 72 * 12));
        assert!(
            i.chunks_exact(4)
                .all(|b| u32::from_le_bytes(b.try_into().unwrap()) < 48)
        );
    }
}
