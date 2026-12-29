use super::*;
use wgpu::util::DeviceExt;

// Static radiance is mandatory. The equal-sized material plane is
// optional and must never be truncated in the middle of a triangle table.
fn ray_table_bytes(triangles: usize, bytes: usize, limit: u64) -> Option<usize> {
    let baked = triangles.checked_mul(4)?;
    if baked as u64 > limit || (bytes != baked && bytes != baked.checked_mul(2)?) {
        return None;
    }
    Some(if bytes as u64 <= limit { bytes } else { baked })
}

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
        energy: &[u8],
    ) -> Result<Option<(BindGroupLayout, rhi::BindGroup, u32)>, RhiError> {
        use ray_query::Profile;
        let (range, budget) = match self.rt_profile {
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
        let limit = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size as u64);
        let bytes = ray_table_bytes(indices.len() / 12, energy.len(), limit)
            .ok_or_else(|| RhiError::Unsupported("invalid or oversized ray energy table".into()))?;
        if vertices.len() % 12 != 0
            || indices.len() % 12 != 0
            || indices.len() / 12 > limits.max_blas_primitive_count as usize
            || vertices.len().max(indices.len()) as u64 > limits.max_buffer_size
        {
            return Err(RhiError::Unsupported(
                "ray scene exceeds geometry limits".into(),
            ));
        }
        if bytes < energy.len() {
            log::warn!(
                "RT static materials exceed {limit} bytes, using screen data for the second bounce"
            );
        }
        let energy = &energy[..bytes];
        let (layout, bg, actors) = guarded_validation(d, || {
            let mut encoder = d.create_command_encoder(&Default::default());
            let blas = self.encode_blas(&mut encoder, "rt-static", vertices, indices);
            let layers = if self.ray_triangle_limit() > 0 { 2 } else { 0 };
            let capacity = (budget * 16u32).min(limits.max_tlas_instance_count - 1 - layers);
            let proxy = if capacity > 0 && limits.max_blas_primitive_count >= 12 {
                let (v, i) = unit_box();
                Some(self.encode_blas(&mut encoder, "rt-actor", &v, &i))
            } else {
                None
            };
            let mut tlas = d.create_tlas(&wgpu::CreateTlasDescriptor {
                label: Some("rt-world"),
                flags: wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
                max_instances: 1 + capacity + layers,
            });
            let mut world = wgpu::TlasInstance::from_blas_untransformed(&blas);
            world.mask = 1;
            tlas[0] = Some(world);
            encoder.build_acceleration_structures([], [&tlas]);
            self.queue.submit([encoder.finish()]);
            let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("rt-layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::AccelerationStructure {
                            vertex_return: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
            let baked = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("rt-baked"),
                contents: energy,
                usage: wgpu::BufferUsages::STORAGE,
            });
            let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rt-world"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: tlas.as_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: baked.as_entire_binding(),
                    },
                ],
            });
            let actors = proxy.map(|proxy| {
                Box::new(Mutex::new(Actors {
                    tlas,
                    proxy,
                    capacity: capacity as usize,
                    previous: Vec::new(),
                    pending: Vec::new(),
                    logged: false,
                    seen_layers: [false; 2],
                    layers: [None, None],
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
    seen_layers: [bool; 2],
    layers: [Option<Dynamic>; 2],
}

// Keep input buffers and BLAS while topology size is stable. A moving
// skeleton only uploads positions. Stationary doors need no GPU work.
struct Dynamic {
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    size: wgpu::BlasTriangleGeometrySizeDescriptor,
    blas: wgpu::Blas,
}

fn valid_layer((v, i): rhi::RayTriangles<'_>, limit: usize) -> bool {
    !i.is_empty()
        && i.len() % 3 == 0
        && i.len() / 3 <= limit
        && v.len() <= limit * 3
        && i.iter().all(|&x| (x as usize) < v.len())
        && v.iter().flatten().all(|x| x.is_finite())
}

impl Dynamic {
    fn new(device: &wgpu::Device, vertices: usize, indices: usize) -> Self {
        let buffer = |size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rt-dynamic"),
                size,
                usage: wgpu::BufferUsages::BLAS_INPUT | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count: vertices as u32,
            index_format: Some(wgpu::IndexFormat::Uint32),
            index_count: Some(indices as u32),
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };
        let blas = device.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some("rt-dynamic"),
                flags: wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );
        Self {
            positions: Vec::new(),
            indices: Vec::new(),
            vb: buffer(vertices as u64 * 12),
            ib: buffer(indices as u64 * 4),
            size,
            blas,
        }
    }

    fn build(
        &mut self,
        device: &WgpuDevice,
        encoder: &mut wgpu::CommandEncoder,
        (v, i): rhi::RayTriangles<'_>,
    ) {
        if self.positions != v {
            self.positions.clear();
            self.positions.extend_from_slice(v);
            let mut dst = device
                .queue
                .write_buffer_with(&self.vb, 0, NonZeroU64::new(self.vb.size()).unwrap())
                .unwrap();
            for (n, x) in v.iter().flatten().enumerate() {
                dst.slice(n * 4..n * 4 + 4)
                    .copy_from_slice(&x.to_le_bytes());
            }
        }
        if self.indices != i {
            self.indices.clear();
            self.indices.extend_from_slice(i);
            let mut dst = device
                .queue
                .write_buffer_with(&self.ib, 0, NonZeroU64::new(self.ib.size()).unwrap())
                .unwrap();
            for (n, x) in i.iter().enumerate() {
                dst.slice(n * 4..n * 4 + 4)
                    .copy_from_slice(&x.to_le_bytes());
            }
        }
        let geom = wgpu::BlasTriangleGeometry {
            size: &self.size,
            vertex_buffer: &self.vb,
            first_vertex: 0,
            vertex_stride: 12,
            index_buffer: Some(&self.ib),
            first_index: Some(0),
            transform_buffer: None,
            transform_buffer_offset: None,
        };
        encoder.build_acceleration_structures(
            &[wgpu::BlasBuildEntry {
                blas: &self.blas,
                geometry: wgpu::BlasGeometries::TriangleGeometries(vec![geom]),
            }],
            [],
        );
    }
}

impl Actors {
    pub(super) fn update(
        &mut self,
        device: &WgpuDevice,
        models: &[[f32; 16]],
        layers: [rhi::RayTriangles<'_>; 2],
    ) {
        collect_models(&mut self.pending, models, self.capacity);
        let mut encoder = None;
        let mut dirty = self.previous != self.pending;
        for (k, (v, i)) in layers.into_iter().enumerate() {
            let slot = 1 + self.capacity + k;
            let layer = &mut self.layers[k];
            if layer
                .as_ref()
                .is_some_and(|old| old.positions == v && old.indices == i)
            {
                continue;
            }
            if i.is_empty() || !valid_layer((v, i), device.ray_triangle_limit()) {
                if layer.take().is_some() {
                    self.tlas[slot] = None;
                    dirty = true;
                }
                continue;
            }
            if !layer
                .as_ref()
                .is_some_and(|old| old.positions.len() == v.len() && old.indices.len() == i.len())
            {
                *layer = Some(Dynamic::new(&device.device, v.len(), i.len()));
            }
            if !self.seen_layers[k] {
                eprintln!("RT dynamic BLAS {}: {} vertices, {} triangles",
                    ["NPC", "objects"][k], v.len(), i.len() / 3);
                self.seen_layers[k] = true;
            }
            let mesh = layer.as_mut().unwrap();
            mesh.build(
                device,
                encoder.get_or_insert_with(|| {
                    device.device.create_command_encoder(&Default::default())
                }),
                (v, i),
            );
            let mut instance = wgpu::TlasInstance::from_blas_untransformed(&mesh.blas);
            instance.mask = if k == 0 { 2 } else { 4 };
            self.tlas[slot] = Some(instance);
            dirty = true;
        }
        if !dirty {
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
        let mut encoder =
            encoder.unwrap_or_else(|| device.device.create_command_encoder(&Default::default()));
        encoder.build_acceleration_structures([], [&self.tlas]);
        device.queue.submit([encoder.finish()]);
        if !self.logged && !self.pending.is_empty() {
            eprintln!(
                "RT TLAS: {} NPC bone boxes (capacity {})",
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

// One centred unit cube BLAS shared by every animated bone.
fn unit_box() -> (Vec<u8>, Vec<u8>) {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for z in [-0.5f32, 0.5] {
        for y in [-0.5, 0.5] {
            for x in [-0.5, 0.5] {
                for v in [x, y, z] {
                    vertices.extend(v.to_le_bytes());
                }
            }
        }
    }
    for i in [
        0u32, 2, 1, 1, 2, 3, 4, 5, 6, 5, 7, 6, 0, 4, 2, 2, 4, 6, 1, 3, 5, 3, 7, 5, 0, 1, 4, 1, 5,
        4, 2, 6, 3, 3, 6, 7,
    ] {
        indices.extend(i.to_le_bytes());
    }
    (vertices, indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_ray_table_preserves_baked_prefix_at_device_limit() {
        assert_eq!(ray_table_bytes(3, 24, 24), Some(24));
        assert_eq!(ray_table_bytes(3, 24, 23), Some(12));
        assert_eq!(ray_table_bytes(3, 24, 12), Some(12));
        assert_eq!(ray_table_bytes(3, 12, 12), Some(12));
        assert_eq!(ray_table_bytes(3, 24, 11), None);
        for malformed in [0, 8, 16, 20, 28] {
            assert_eq!(ray_table_bytes(3, malformed, 128), None);
        }
    }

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
        let (v, i) = unit_box();
        assert_eq!((v.len(), i.len()), (8 * 12, 12 * 12));
        assert!(i
            .chunks_exact(4)
            .all(|b| u32::from_le_bytes(b.try_into().unwrap()) < 8));
    }
}

#[test]
fn dynamic_layers_reject_invalid_geometry_before_upload() {
    let v = [[0.; 3]; 3];
    assert!(valid_layer((&v, &[0, 1, 2]), 1));
    assert!(!valid_layer((&v, &[0, 1, 2]), 0));
    assert!(!valid_layer((&v, &[0, 1, 3]), 1));
    assert!(!valid_layer((&v, &[0, 1]), 1));
    assert!(!valid_layer((&[[f32::NAN; 3]; 3], &[0, 1, 2]), 1));
}
