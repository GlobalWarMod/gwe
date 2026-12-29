use super::*;
use wgpu::util::DeviceExt;

impl WgpuDevice {
    pub(super) fn build_scene(
        &self,
        vertices: &[u8],
        indices: &[u8],
    ) -> Result<Option<(BindGroupLayout, rhi::BindGroup, u32)>, RhiError> {
        use ray_query::Profile;
        let range = match Profile::requested() {
            Profile::Off => return Ok(None),
            Profile::Performance => 4,
            Profile::Quality => 9,
            Profile::Experimental => 16,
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
        let (layout, bg) = guarded_validation(d, || {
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
                    label: Some("rt-static"),
                    flags,
                    update_mode,
                },
                wgpu::BlasGeometrySizeDescriptors::Triangles {
                    descriptors: vec![size.clone()],
                },
            );
            let mut tlas = d.create_tlas(&wgpu::CreateTlasDescriptor {
                label: Some("rt-world"),
                flags,
                update_mode,
                max_instances: 1,
            });
            tlas[0] = Some(wgpu::TlasInstance::from_blas_untransformed(&blas));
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
            let mut encoder = d.create_command_encoder(&Default::default());
            encoder.build_acceleration_structures(
                &[wgpu::BlasBuildEntry {
                    blas: &blas,
                    geometry: wgpu::BlasGeometries::TriangleGeometries(vec![geom]),
                }],
                [&tlas],
            );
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
            (layout, bg)
        })
        .map_err(RhiError::Backend)?;
        Ok(Some((
            BindGroupLayout::new(WgpuBindGroupLayout(layout)),
            rhi::BindGroup::new(WgpuBindGroup(bg)),
            range,
        )))
    }
}
