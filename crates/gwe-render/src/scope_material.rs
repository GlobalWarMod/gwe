//! Primary-only optic meshes. Both cameras are submitted before Primary.
//! The texture bound for each authored surface never aliases its colour target.
use super::*;

struct Surface {
    pipeline: Pipeline,
    group: BindGroup,
    vertices: Buffer,
    indices: Buffer,
    count: u32,
    diagonal: f32,
}

pub(super) struct Materials {
    forward: Surface,
    rear: Surface,
    static_glass: BindGroup,
    uniform: Buffer,
    local: Mat4,
    pub(super) texture_bytes: u64,
    pub(super) geometry_bytes: u64,
    visible: bool,
    pub(super) reflection: Option<(u64, crate::Camera)>,
}

// Texture coordinates interpolate inside the UV triangles. The support
// of |x|+|y| in clip space is bounded by the largest vertex value.
// Include a filtering guard. RearView bends its UVs; its rim is opaque
// black at radius 1 and its maximum radial scale there is 0.96.
fn aperture_diagonal(vertices: &[[f32; 5]], rear: bool) -> f32 {
    let edge = vertices
        .iter()
        .map(|v| (2.0 * v[3] - 1.0).abs() + (2.0 * v[4] - 1.0).abs())
        .fold(0.0_f32, f32::max);
    if rear {
        edge.min(std::f32::consts::SQRT_2) * 0.96 + 0.04
    } else {
        edge + 0.04
    }
}

impl Renderer {
    /// Diagonal clip limit of the actual lens triangles. No extra planes
    /// for the player, demo cameras, or square UVs.
    pub fn optic_diagonal(&self, index: usize) -> Option<f32> {
        let materials = self.scope_materials.as_ref()?;
        let limit = match index {
            1 => materials.forward.diagonal,
            2 => materials.rear.diagonal,
            _ => return None,
        };
        (limit < 2.0).then_some(limit)
    }

    /// Bind the two original OGF surfaces to their offscreen views. Each
    /// vertex is [x, y, z, u, v] in the optic model's local space.
    pub fn set_scope_materials(
        &mut self,
        scope: (&[[f32; 5]], &[u32]),
        glass: (&[[f32; 5]], &[u32]),
        local: Mat4,
        reticle: &WorldTexture,
        coating: &WorldTexture,
    ) -> Result<(), RhiError> {
        if !self.has_optic_views() || !local.is_finite() {
            return Err(RhiError::Backend(
                "missing optical views or invalid mount".into(),
            ));
        }
        let device = self.device.as_ref();
        let uniform = device.create_buffer(&BufferDesc::new(
            "optic-transform",
            64,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "optic-material".into(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
            ],
        })?;
        let build = |file: &str,
                     id: ViewId,
                     albedo: &WorldTexture,
                     (vertices, indices): (&[[f32; 5]], &[u32])|
         -> Result<(Surface, Option<BindGroup>), RhiError> {
            if vertices.is_empty()
                || indices.is_empty()
                || indices.len() % 3 != 0
                || indices.iter().any(|&i| i as usize >= vertices.len())
                || !vertices.iter().flatten().all(|v| v.is_finite())
            {
                return Err(RhiError::Backend(format!("invalid {file} geometry")));
            }
            let view = self
                .views
                .iter()
                .position(|v| v.id == id)
                .ok_or_else(|| RhiError::Backend(format!("missing {file} view")))?;
            let texture = upload_world_texture(device, file, albedo)?;
            let target = &self.view_targets[view].texture;
            let shader = device.create_shader(&ShaderDesc {
                label: file.into(),
                source: shader_source(device, file, self.hdr, &[])?,
            })?;
            let pipeline = device.create_pipeline(&PipelineDesc {
                label: file.into(),
                layout: vec![layout.clone()],
                vertex: VertexState {
                    shader: shader.clone(),
                    entry_point: "vs_main".into(),
                    buffers: vec![VertexBufferLayout {
                        stride: 20,
                        step_mode: VertexStepMode::Vertex,
                        attributes: vec![
                            VertexAttribute {
                                location: 0,
                                offset: 0,
                                format: VertexFormat::Float32x3,
                            },
                            VertexAttribute {
                                location: 1,
                                offset: 12,
                                format: VertexFormat::Float32x2,
                            },
                        ],
                    }],
                },
                fragment: Some(FragmentState {
                    shader,
                    entry_point: "fs_main".into(),
                    targets: vec![ColorTargetState {
                        format: if self.hdr {
                            Format::Rgba16Float
                        } else {
                            OFFSCREEN_COLOR_FORMAT
                        },
                        blend: BlendMode::Replace,
                    }],
                }),
                primitive: PrimitiveDesc {
                    topology: rhi::PrimitiveTopology::TriangleList,
                    cull: CullMode::None,
                    front_face: rhi::FrontFace::Ccw,
                },
                depth: Some(DepthStencilDesc {
                    format: DEPTH_FORMAT,
                    depth_write: false,
                    depth_compare: CompareFunction::LessEqual,
                }),
            })?;
            let bind = |input: &TextureResource| {
                device.create_bind_group(&BindGroupDesc {
                    label: file.into(),
                    layout: layout.clone(),
                    entries: vec![
                        BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::UniformBuffer {
                                buffer: uniform.clone(),
                                offset: 0,
                                size: 64,
                            },
                        },
                        BindGroupEntry {
                            binding: 1,
                            resource: BindingResource::Texture(input.clone()),
                        },
                        BindGroupEntry {
                            binding: 2,
                            resource: BindingResource::Sampler(self.sampler.clone()),
                        },
                        BindGroupEntry {
                            binding: 3,
                            resource: BindingResource::Texture(texture.clone()),
                        },
                    ],
                })
            };
            let group = bind(target)?;
            // No camera read or stale reflection in the 2D hip pose. Use
            // the authored glass in both shader inputs with the same UVs.
            let static_glass = (id == ViewId::REAR_VIEW)
                .then(|| bind(&texture))
                .transpose()?;
            let upload = |usage: BufferUsage, bytes: &[u8]| -> Result<Buffer, RhiError> {
                let b = device.create_buffer(&BufferDesc::new(
                    file,
                    bytes.len() as u64,
                    usage | BufferUsage::COPY_DST,
                ))?;
                device.write_buffer(&b, 0, bytes);
                Ok(b)
            };
            Ok((
                Surface {
                    pipeline,
                    group,
                    vertices: upload(BufferUsage::VERTEX, bytemuck::cast_slice(vertices))?,
                    indices: upload(BufferUsage::INDEX, bytemuck::cast_slice(indices))?,
                    count: indices.len() as u32,
                    diagonal: aperture_diagonal(vertices, id == ViewId::REAR_VIEW),
                },
                static_glass,
            ))
        };
        let (forward, _) = build(
            "models_lense_scope.wgsl",
            ViewId::SCOPE_LENS,
            reticle,
            scope,
        )?;
        let (rear, static_glass) =
            build("models_scope_glass.wgsl", ViewId::REAR_VIEW, coating, glass)?;
        self.scope_materials = Some(Materials {
            forward,
            rear,
            static_glass: static_glass.expect("rear material"),
            uniform,
            local,
            visible: false,
            reflection: None,
            texture_bytes: (reticle.data.len() + coating.data.len()) as u64,
            geometry_bytes: ((scope.0.len() + glass.0.len()) * 20
                + (scope.1.len() + glass.1.len()) * 4) as u64,
        });
        Ok(())
    }

    pub(super) fn set_lens_pose(&mut self, model: Option<Mat4>) {
        let camera = self.equipment_camera(self.views[PRIMARY_VIEW_INDEX].camera);
        let Some(m) = &mut self.scope_materials else {
            return;
        };
        m.visible = false;
        let Some(model) = model else { return };
        let (w, h) = self.primary_size;
        let vp = camera.view_proj(w as f32 / h as f32);
        let mvp = vp * model * m.local;
        if mvp.is_finite() {
            self.device
                .write_buffer(&m.uniform, 0, bytemuck::cast_slice(&mvp.to_cols_array()));
            m.visible = true;
        }
    }

    /// Reuse a stationary reflection for at most three frames. The first
    /// frame after ADS and appreciable motion must always refresh the glass.
    pub(super) fn reflection_due(&self, frame: u64) -> bool {
        let Some((last, old)) = self.scope_materials.as_ref().and_then(|m| m.reflection) else {
            return true;
        };
        let now = self.views[2].camera;
        let forward = |c: crate::Camera| (c.target - c.position).normalize_or_zero();
        frame.saturating_sub(last) >= 4
            || old.position.distance_squared(now.position) >= 0.01
            || forward(old).dot(forward(now)) < 0.9997
            || old.up.dot(now.up) < 0.9997
            || old.fov_y_deg != now.fov_y_deg
            || old.far != now.far
            || old.near != now.near
    }

    fn active_lens(&self) -> Option<(&Surface, &BindGroup)> {
        let mask = self.optic_views?;
        let m = self.scope_materials.as_ref()?;
        if !m.visible || self.optic_visible {
            return None;
        }
        if mask[1] {
            Some((&m.forward, &m.forward.group))
        } else if mask[2] {
            Some((&m.rear, &m.rear.group))
        } else {
            Some((&m.rear, &m.static_glass))
        }
    }

    pub(super) fn lens_draws(&self) -> u32 {
        u32::from(self.active_lens().is_some())
    }

    pub(super) fn record_scope_material(&self, pe: &mut dyn RenderPassEncoder, index: usize) {
        if index != PRIMARY_VIEW_INDEX {
            return;
        }
        let Some((lens, group)) = self.active_lens() else {
            return;
        };
        pe.set_pipeline(&lens.pipeline);
        pe.set_vertex_buffer(0, &lens.vertices, 0);
        pe.set_index_buffer(&lens.indices, IndexFormat::Uint32, 0);
        pe.set_bind_group(0, group, &[]);
        pe.draw_indexed(0..lens.count, 0, 0..1);
    }
}
