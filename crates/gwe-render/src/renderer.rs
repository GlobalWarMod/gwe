//! Multi-view renderer: builds a `FrameGraph` per view, encodes views in
//! parallel (rayon) into separate `CommandEncoder`s and submits them together.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use glam::Mat4;
use gwe_rhi as rhi;
use gwe_rhi::{
    BindGroup, BindGroupDesc, BindGroupEntry, BindGroupLayout, BindGroupLayoutDesc,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendMode, Buffer, BufferDesc, BufferUsage,
    ColorAttachment, ColorTargetState, CommandEncoder, CompareFunction, CullMode, DepthAttachment,
    DepthStencilDesc, Device, Format, FragmentState, IndexFormat, LoadOpColor, LoadOpDepth, PipelineDesc,
    PrimitiveDesc, RenderPassDesc, RenderPassEncoder, RenderPipeline as Pipeline,
    RhiError, Sampler, SamplerDesc, Shader, ShaderDesc, ShaderSource, ShaderStages, StoreOp,
    SurfaceFrame, TextureDesc, TextureResource, TextureUsage, TextureView, VertexAttribute,
    VertexBufferLayout, VertexFormat, VertexState, VertexStepMode,
};

use crate::framegraph::{
    AttachmentLoad, FrameGraph, PassAttachment, PassNode, PassStore, ResourceKind, TransientPool,
};
use crate::scene::{
    checker_texture_rgba8, cube_mesh, ground_transform, scene_objects, DEPTH_FORMAT,
    OFFSCREEN_COLOR_FORMAT, VERTEX_STRIDE,
};
use crate::shaders::{QUAD_WGSL, SCENE_WGSL};
use crate::view::{default_views, RenderView, ViewId};
use crate::world::{WorldMesh, WorldStats, WorldTexture, WORLD_VERTEX_FLOATS};

const CLEAR_BG: [f64; 4] = [0.045, 0.06, 0.09, 1.0];

/// Payload of a FrameGraph pass (interpreted by [`Renderer`]).
#[derive(Clone, Debug)]
pub enum ViewPass {
    Scene { view_index: usize },
    Composite { format: Format },
    Present { format: Format },
}

/// Per-frame execution report.
#[derive(Clone, Debug)]
pub struct ViewFrameStat {
    pub id: ViewId,
    pub name: String,
    pub rendered: bool,
    pub build_ms: f64,
    pub encode_ms: f64,
}

#[derive(Clone, Debug)]
pub struct FrameReport {
    pub frame_index: u64,
    pub cpu_ms: f64,
    pub encode_cpu_ms: f64,
    pub submit_ms: f64,
    pub views: Vec<ViewFrameStat>,
}

#[derive(Clone, Debug)]
pub struct ViewStats {
    pub id: ViewId,
    pub name: String,
    pub frames_rendered: u64,
    pub avg_build_ms: f64,
    pub avg_encode_ms: f64,
}

#[derive(Clone, Debug)]
pub struct RenderStats {
    pub frames: u64,
    pub avg_frame_cpu_ms: f64,
    pub avg_encode_cpu_ms: f64,
    pub avg_submit_ms: f64,
    pub views: Vec<ViewStats>,
}

struct ViewAcc {
    id: ViewId,
    name: String,
    build_ms_sum: f64,
    encode_ms_sum: f64,
    frames_rendered: u64,
}

struct Acc {
    frames: u64,
    cpu_ms_sum: f64,
    encode_ms_sum: f64,
    submit_ms_sum: f64,
    views: Vec<ViewAcc>,
}

#[allow(dead_code)]
struct QuadGpu {
    rect: [f32; 4],
    uniform: Buffer,
    bind_group: BindGroup,
}

struct ObjectGpu {
    uniform: Buffer,
    bind_group: BindGroup,
}

struct ViewTargetGpu {
    width: u32,
    height: u32,
    texture: TextureResource,
}

/// GPU side of the world mesh (static level geometry) uploaded via
/// [`Renderer::set_world`].
struct WorldGpu {
    vb: Buffer,
    ib: Buffer,
    vertex_count: u32,
    index_count: u32,
    texture_width: u32,
    texture_height: u32,
    #[allow(dead_code)]
    texture: TextureResource,
    /// Per-view `view_proj + identity model` uniform buffers.
    uniforms: Vec<Buffer>,
    /// Per-view bind groups (world uniform + world texture + repeat sampler).
    bind_groups: Vec<BindGroup>,
}

struct ViewEncoded {
    #[allow(dead_code)]
    view_index: usize,
    id: ViewId,
    name: String,
    commands: gwe_rhi::FinishedCommands,
    build_ms: f64,
    encode_ms: f64,
}

/// Renderer configuration (primary output size + optional swapchain format).
#[derive(Clone, Debug)]
pub struct RendererConfig {
    pub width: u32,
    pub height: u32,
    /// Surface format when rendering to a window; `None` in headless mode.
    pub surface_format: Option<Format>,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            surface_format: None,
        }
    }
}

/// Multi-view renderer. Owns all GPU resources and the view list.
#[allow(dead_code)]
pub struct Renderer {
    device: Arc<dyn Device>,
    views: Vec<RenderView>,
    primary_size: (u32, u32),
    surface_format: Option<Format>,

    mesh_vb: Buffer,
    mesh_ib: Buffer,
    index_count: u32,
    checker_tex: TextureResource,
    sampler: Sampler,
    scene_layout: BindGroupLayout,
    quad_layout: BindGroupLayout,
    scene_pipeline: Pipeline,
    /// Same vertex/fragment code as `scene_pipeline`, but double-sided: X-Ray
    /// level geometry is D3D9-compiled and its winding is not re-validated.
    world_pipeline: Pipeline,
    world_sampler: Sampler,
    quad_pipelines: HashMap<Format, Pipeline>,

    /// Optional static world geometry (real level) drawn in every view.
    world: Option<WorldGpu>,
    view_targets: Vec<ViewTargetGpu>,
    view_objects: Vec<Vec<ObjectGpu>>,
    object_models: Vec<Mat4>,
    insert_quads: Vec<QuadGpu>,
    present_quad: Option<QuadGpu>,

    pool: TransientPool,
    frame_index: u64,
    acc: Acc,
}

fn px_rect_ndc(x: f32, y: f32, w: f32, h: f32, sw: f32, sh: f32) -> [f32; 4] {
    [
        -1.0 + 2.0 * x / sw,
        1.0 - 2.0 * y / sh,
        2.0 * w / sw,
        2.0 * h / sh,
    ]
}

fn f32_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

impl Renderer {
    /// Creates all shared resources, pipelines, per-view targets and per-view
    /// object uniform buffers.
    pub fn new(device: Arc<dyn Device>, config: RendererConfig) -> Result<Self, RhiError> {
        let primary_size = (config.width.max(1), config.height.max(1));

        // --- bind group layouts -------------------------------------------
        let make_layout = |label: &str| -> Result<BindGroupLayout, RhiError> {
            device.create_bind_group_layout(&BindGroupLayoutDesc {
                label: label.to_string(),
                entries: vec![
                    BindGroupLayoutEntry {
                        binding: 0,
                        visibility: ShaderStages::VERTEX_FRAGMENT,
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
                ],
            })
        };
        let scene_layout = make_layout("scene-layout")?;
        let quad_layout = make_layout("quad-layout")?;

        // --- shaders --------------------------------------------------------
        let scene_shader: Shader = device.create_shader(&ShaderDesc {
            label: "scene.wgsl".to_string(),
            source: ShaderSource::Wgsl(SCENE_WGSL.to_string()),
        })?;
        let quad_shader = device.create_shader(&ShaderDesc {
            label: "quad.wgsl".to_string(),
            source: ShaderSource::Wgsl(QUAD_WGSL.to_string()),
        })?;

        // --- scene pipeline -------------------------------------------------
        let scene_pipeline = device.create_pipeline(&PipelineDesc {
            label: "scene-pipeline".to_string(),
            layout: vec![scene_layout.clone()],
            vertex: VertexState {
                shader: scene_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 2,
                            offset: 20,
                            format: VertexFormat::Float32x3,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: scene_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: OFFSCREEN_COLOR_FORMAT,
                    blend: BlendMode::Replace,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::Back,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: Some(DepthStencilDesc {
                format: DEPTH_FORMAT,
                depth_write: true,
                depth_compare: CompareFunction::Less,
            }),
        })?;

        // --- quad pipelines (per target color format) -----------------------
        let make_quad_pipeline = |format: Format, label: &str| -> Result<Pipeline, RhiError> {
            device.create_pipeline(&PipelineDesc {
                label: label.to_string(),
                layout: vec![quad_layout.clone()],
                vertex: VertexState {
                    shader: quad_shader.clone(),
                    entry_point: "vs_main".to_string(),
                    buffers: Vec::new(),
                },
                fragment: Some(FragmentState {
                    shader: quad_shader.clone(),
                    entry_point: "fs_main".to_string(),
                    targets: vec![ColorTargetState {
                        format,
                        blend: BlendMode::Replace,
                    }],
                }),
                primitive: PrimitiveDesc {
                    topology: rhi::PrimitiveTopology::TriangleList,
                    cull: CullMode::None,
                    front_face: rhi::FrontFace::Ccw,
                },
                depth: None,
            })
        };
        let mut quad_pipelines: HashMap<Format, Pipeline> = HashMap::new();
        quad_pipelines.insert(
            OFFSCREEN_COLOR_FORMAT,
            make_quad_pipeline(OFFSCREEN_COLOR_FORMAT, "quad-pipeline-offscreen")?,
        );
        if let Some(fmt) = config.surface_format {
            if !quad_pipelines.contains_key(&fmt) {
                quad_pipelines.insert(fmt, make_quad_pipeline(fmt, "quad-pipeline-surface")?);
            }
        }

        // --- world pipeline (level geometry, double-sided) ------------------
        let world_pipeline = device.create_pipeline(&PipelineDesc {
            label: "world-pipeline".to_string(),
            layout: vec![scene_layout.clone()],
            vertex: VertexState {
                shader: scene_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 2,
                            offset: 20,
                            format: VertexFormat::Float32x3,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: scene_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: OFFSCREEN_COLOR_FORMAT,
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
                depth_write: true,
                depth_compare: CompareFunction::Less,
            }),
        })?;

        // World textures tile across level surfaces: repeat addressing, linear
        // filtering; works for any texture size (not only powers of two).
        let world_sampler = device.create_sampler(&SamplerDesc {
            label: "world-repeat".to_string(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            address_u: rhi::AddressMode::Repeat,
            address_v: rhi::AddressMode::Repeat,
            address_w: rhi::AddressMode::Repeat,
        })?;

        // --- sampler + procedural checker texture ---------------------------
        let sampler = device.create_sampler(&SamplerDesc {
            label: "linear-clamp".to_string(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            address_u: rhi::AddressMode::ClampToEdge,
            address_v: rhi::AddressMode::ClampToEdge,
            address_w: rhi::AddressMode::ClampToEdge,
        })?;
        let tex_size = 64u32;
        let checker_data = checker_texture_rgba8(tex_size);
        let checker_tex = device.create_texture_with_data(
            &TextureDesc::new(
                "checker",
                tex_size,
                tex_size,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &checker_data,
        )?;

        // --- mesh buffers ---------------------------------------------------
        let mesh = cube_mesh();
        let vb_bytes = f32_bytes(&mesh.vertices);
        let mesh_vb = device.create_buffer(&BufferDesc::new(
            "cube-vb",
            vb_bytes.len() as u64,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&mesh_vb, 0, &vb_bytes);
        let ib_bytes: Vec<u8> = mesh.indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        let mesh_ib = device.create_buffer(&BufferDesc::new(
            "cube-ib",
            ib_bytes.len() as u64,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&mesh_ib, 0, &ib_bytes);
        let index_count = mesh.indices.len() as u32;

        // --- views + targets ------------------------------------------------
        let views = default_views(primary_size);
        let mut view_targets = Vec::with_capacity(views.len());
        for (i, view) in views.iter().enumerate() {
            let (w, h) = if i == 0 {
                primary_size
            } else {
                view.render_size(primary_size)
            };
            let texture = device.create_texture(&TextureDesc::new(
                &format!("view-{}-target", view.name),
                w,
                h,
                OFFSCREEN_COLOR_FORMAT,
                TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_SRC,
            ))?;
            view_targets.push(ViewTargetGpu {
                width: w,
                height: h,
                texture,
            });
        }

        // --- per-view object uniforms + bind groups -------------------------
        let mut object_models = scene_objects();
        object_models.push(ground_transform());
        let mut view_objects: Vec<Vec<ObjectGpu>> = Vec::with_capacity(views.len());
        for (vi, _view) in views.iter().enumerate() {
            let mut objs = Vec::with_capacity(object_models.len());
            for (oi, _) in object_models.iter().enumerate() {
                let uniform = device.create_buffer(&BufferDesc::new(
                    &format!("view{vi}-obj{oi}-uniform"),
                    128,
                    BufferUsage::UNIFORM | BufferUsage::COPY_DST,
                ))?;
                let bind_group = device.create_bind_group(&BindGroupDesc {
                    label: format!("view{vi}-obj{oi}-bg"),
                    layout: scene_layout.clone(),
                    entries: vec![
                        BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::UniformBuffer {
                                buffer: uniform.clone(),
                                offset: 0,
                                size: 128,
                            },
                        },
                        BindGroupEntry {
                            binding: 1,
                            resource: BindingResource::Texture(checker_tex.clone()),
                        },
                        BindGroupEntry {
                            binding: 2,
                            resource: BindingResource::Sampler(sampler.clone()),
                        },
                    ],
                })?;
                objs.push(ObjectGpu { uniform, bind_group });
            }
            view_objects.push(objs);
        }

        // --- composite quads (secondary views drawn into Primary) -----------
        let (sw, sh) = (primary_size.0 as f32, primary_size.1 as f32);
        let mut insert_quads = Vec::new();
        if let Some(quad) = Self::make_quad(
            &*device,
            &quad_layout,
            &sampler,
            &view_targets[1].texture,
            px_rect_ndc(sw - 280.0 - 28.0, 28.0, 280.0, 280.0, sw, sh),
        )? {
            insert_quads.push(quad);
        }
        if let Some(quad) = Self::make_quad(
            &*device,
            &quad_layout,
            &sampler,
            &view_targets[2].texture,
            px_rect_ndc(28.0, sh - 144.0 - 28.0, 256.0, 144.0, sw, sh),
        )? {
            insert_quads.push(quad);
        }

        // --- present quad (primary offscreen -> swapchain) ------------------
        let present_quad = match config.surface_format {
            Some(_) => Self::make_quad(
                &*device,
                &quad_layout,
                &sampler,
                &view_targets[0].texture,
                [-1.0, 1.0, 2.0, 2.0],
            )?,
            None => None,
        };

        let acc = Acc {
            frames: 0,
            cpu_ms_sum: 0.0,
            encode_ms_sum: 0.0,
            submit_ms_sum: 0.0,
            views: views
                .iter()
                .map(|v| ViewAcc {
                    id: v.id,
                    name: v.name.clone(),
                    build_ms_sum: 0.0,
                    encode_ms_sum: 0.0,
                    frames_rendered: 0,
                })
                .collect(),
        };

        log::info!(
            "renderer: {} views, primary {}x{}, surface format {:?}",
            views.len(),
            primary_size.0,
            primary_size.1,
            config.surface_format
        );
        for (v, t) in views.iter().zip(view_targets.iter()) {
            log::info!(
                "renderer: view '{}' target {}x{} interval={} scale={} fov={:.1}",
                v.name,
                t.width,
                t.height,
                v.frame_interval,
                v.resolution_scale,
                v.camera.fov_y_deg
            );
        }

        Ok(Self {
            device,
            views,
            primary_size,
            surface_format: config.surface_format,
            mesh_vb,
            mesh_ib,
            index_count,
            checker_tex,
            sampler,
            scene_layout,
            quad_layout,
            scene_pipeline,
            world_pipeline,
            world_sampler,
            quad_pipelines,
            world: None,
            view_targets,
            view_objects,
            object_models,
            insert_quads,
            present_quad,
            pool: TransientPool::new(),
            frame_index: 0,
            acc,
        })
    }

    /// Uploads static world geometry (a real level) and its base texture; it
    /// is then drawn in the scene pass of every view.
    ///
    /// `mesh` carries interleaved `pos(3f) uv(2f) normal(3f)` vertices plus
    /// `u32` triangle indices; `texture` carries tightly packed RGBA8 pixels.
    /// An empty mesh clears the current world. Malformed input is reported as
    /// an error (never a panic).
    pub fn set_world(
        &mut self,
        mesh: &WorldMesh,
        texture: &WorldTexture,
    ) -> Result<WorldStats, RhiError> {
        if mesh.is_empty() {
            self.world = None;
            return Ok(WorldStats::default());
        }
        if mesh.vertices.len() % WORLD_VERTEX_FLOATS != 0 {
            return Err(RhiError::Backend(format!(
                "world mesh vertex data is not a multiple of {WORLD_VERTEX_FLOATS} floats"
            )));
        }
        if !texture.is_valid() {
            return Err(RhiError::Backend(format!(
                "world texture is invalid: {}x{} with {} bytes",
                texture.width,
                texture.height,
                texture.rgba8.len()
            )));
        }
        let vertex_count = mesh.vertex_count();
        let index_count = mesh.indices.len();
        if vertex_count == 0 || index_count < 3 {
            self.world = None;
            return Ok(WorldStats::default());
        }

        // --- vertex / index buffers -----------------------------------------
        // Large uploads are split into chunks so no backend needs a single
        // multi-megabyte staging buffer.
        const UPLOAD_CHUNK: usize = 16 * 1024 * 1024;
        let vb_bytes = f32_bytes(&mesh.vertices);
        let vb = self.device.create_buffer(&BufferDesc::new(
            "world-vb",
            vb_bytes.len() as u64,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        for (i, chunk) in vb_bytes.chunks(UPLOAD_CHUNK).enumerate() {
            self.device
                .write_buffer(&vb, (i * UPLOAD_CHUNK) as u64, chunk);
        }
        let mut ib_bytes: Vec<u8> = Vec::with_capacity(index_count * 4);
        for idx in &mesh.indices {
            ib_bytes.extend_from_slice(&idx.to_le_bytes());
        }
        let ib = self.device.create_buffer(&BufferDesc::new(
            "world-ib",
            ib_bytes.len() as u64,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        for (i, chunk) in ib_bytes.chunks(UPLOAD_CHUNK).enumerate() {
            self.device
                .write_buffer(&ib, (i * UPLOAD_CHUNK) as u64, chunk);
        }

        // --- texture ---------------------------------------------------------
        let tex = self.device.create_texture_with_data(
            &TextureDesc::new(
                "world-texture",
                texture.width,
                texture.height,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &texture.rgba8,
        )?;

        // --- per-view uniform buffers + bind groups --------------------------
        let mut uniforms = Vec::with_capacity(self.views.len());
        let mut bind_groups = Vec::with_capacity(self.views.len());
        for vi in 0..self.views.len() {
            let uniform = self.device.create_buffer(&BufferDesc::new(
                &format!("view{vi}-world-uniform"),
                128,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            let bind_group = self.device.create_bind_group(&BindGroupDesc {
                label: format!("view{vi}-world-bg"),
                layout: self.scene_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: 128,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(tex.clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Sampler(self.world_sampler.clone()),
                    },
                ],
            })?;
            uniforms.push(uniform);
            bind_groups.push(bind_group);
        }

        let stats = WorldStats {
            vertices: vertex_count as u32,
            indices: index_count as u32,
            triangles: (index_count / 3) as u32,
            texture_width: texture.width,
            texture_height: texture.height,
        };
        log::info!(
            "renderer: world mesh uploaded: {} vertices ({} bytes vb), {} indices ({} triangles, {} bytes ib), texture {}x{} ({} bytes)",
            stats.vertices,
            vb_bytes.len(),
            stats.indices,
            stats.triangles,
            ib_bytes.len(),
            stats.texture_width,
            stats.texture_height,
            texture.rgba8.len()
        );
        self.world = Some(WorldGpu {
            vb,
            ib,
            vertex_count: stats.vertices,
            index_count: stats.indices,
            texture_width: stats.texture_width,
            texture_height: stats.texture_height,
            texture: tex,
            uniforms,
            bind_groups,
        });
        Ok(stats)
    }

    /// Drops the uploaded world mesh (back to the procedural test scene only).
    pub fn clear_world(&mut self) {
        self.world = None;
    }

    /// Summary of the currently uploaded world mesh, if any.
    pub fn world_stats(&self) -> Option<WorldStats> {
        self.world.as_ref().map(|w| WorldStats {
            vertices: w.vertex_count,
            indices: w.index_count,
            triangles: w.index_count / 3,
            texture_width: w.texture_width,
            texture_height: w.texture_height,
        })
    }

    fn make_quad(
        device: &dyn Device,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        texture: &TextureResource,
        rect: [f32; 4],
    ) -> Result<Option<QuadGpu>, RhiError> {
        let uniform = device.create_buffer(&BufferDesc::new(
            "quad-uniform",
            16,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&uniform, 0, &f32_bytes(&rect));
        let bind_group = device.create_bind_group(&BindGroupDesc {
            label: "quad-bg".to_string(),
            layout: layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: uniform.clone(),
                        offset: 0,
                        size: 16,
                    },
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Texture(texture.clone()),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::Sampler(sampler.clone()),
                },
            ],
        })?;
        Ok(Some(QuadGpu {
            rect,
            uniform,
            bind_group,
        }))
    }

    /// Mutable access to the view list (app animates cameras here).
    pub fn views_mut(&mut self) -> &mut [RenderView] {
        &mut self.views
    }

    pub fn views(&self) -> &[RenderView] {
        &self.views
    }

    pub fn primary_size(&self) -> (u32, u32) {
        self.primary_size
    }

    /// Primary view color target (final composited image, RGBA8).
    pub fn primary_texture(&self) -> &gwe_rhi::Texture {
        self.view_targets[0].texture.texture()
    }
    /// Renders one frame: builds FrameGraphs for all due views, encodes them
    /// in parallel (rayon) into separate command encoders, submits everything
    /// from this thread and presents the swapchain frame if provided.
    pub fn frame(&mut self, surface_frame: Option<SurfaceFrame>) -> Result<FrameReport, RhiError> {
        let frame_start = Instant::now();
        let frame_index = self.frame_index;
        self.frame_index += 1;

        let active: Vec<usize> = self
            .views
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_due(frame_index))
            .map(|(i, _)| i)
            .collect();

        // Parallel CPU encoding: one FrameGraph + CommandEncoder per view.
        let results: Vec<Result<ViewEncoded, RhiError>> = if self.device.capabilities().parallel_encoding
            && active.len() > 1
        {
            use rayon::prelude::*;
            let me: &Renderer = self;
            active
                .par_iter()
                .map(|&vi| me.encode_view(vi))
                .collect()
        } else {
            active.iter().map(|&vi| self.encode_view(vi)).collect()
        };

        let mut commands = Vec::with_capacity(results.len() + 1);
        let mut view_stats: Vec<ViewFrameStat> = Vec::with_capacity(self.views.len());
        let mut encode_cpu_ms = 0.0f64;
        for result in results {
            let encoded = result?;
            encode_cpu_ms = encode_cpu_ms.max(encoded.encode_ms + encoded.build_ms);
            view_stats.push(ViewFrameStat {
                id: encoded.id,
                name: encoded.name.clone(),
                rendered: true,
                build_ms: encoded.build_ms,
                encode_ms: encoded.encode_ms,
            });
            // Accumulate per-view stats.
            if let Some(acc) = self.acc.views.iter_mut().find(|a| a.id == encoded.id) {
                acc.build_ms_sum += encoded.build_ms;
                acc.encode_ms_sum += encoded.encode_ms;
                acc.frames_rendered += 1;
            }
            commands.push(encoded.commands);
        }
        // Views that were skipped this frame (frame_interval).
        for v in &self.views {
            if !view_stats.iter().any(|s| s.id == v.id) {
                view_stats.push(ViewFrameStat {
                    id: v.id,
                    name: v.name.clone(),
                    rendered: false,
                    build_ms: 0.0,
                    encode_ms: 0.0,
                });
            }
        }

        // Present blit: primary offscreen target -> swapchain frame.
        if let Some(frame) = surface_frame.as_ref() {
            let mut present_fg: FrameGraph<ViewPass> = FrameGraph::new("present");
            let dst = present_fg.import_texture(frame.view.clone());
            let format = frame.format;
            present_fg.add_pass(PassNode {
                name: "present_blit".to_string(),
                color: Some(PassAttachment {
                    resource: dst,
                    load: AttachmentLoad::ClearColor([0.0, 0.0, 0.0, 1.0]),
                    store: PassStore::Store,
                }),
                depth: None,
                reads: Vec::new(),
                writes: vec![dst],
                payload: ViewPass::Present { format },
            });
            let p_start = Instant::now();
            let mut encoder = self.device.begin_encoder("present")?;
            self.execute_graph(&present_fg, &mut *encoder)?;
            let cmd = encoder.finish()?;
            commands.push(cmd);
            log::debug!("present encode {:.3} ms", p_start.elapsed().as_secs_f64() * 1000.0);
        }

        let submit_start = Instant::now();
        self.device.submit(commands)?;
        let submit_ms = submit_start.elapsed().as_secs_f64() * 1000.0;

        // Present the acquired swapchain frame after submission.
        if let Some(frame) = surface_frame {
            self.device.present(frame)?;
        }

        let cpu_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
        self.acc.frames += 1;
        self.acc.cpu_ms_sum += cpu_ms;
        self.acc.encode_ms_sum += encode_cpu_ms;
        self.acc.submit_ms_sum += submit_ms;

        let report = FrameReport {
            frame_index,
            cpu_ms,
            encode_cpu_ms,
            submit_ms,
            views: view_stats,
        };
        log::debug!(
            "frame {}: cpu {:.3} ms (max view chain {:.3} ms), submit {:.3} ms",
            frame_index,
            report.cpu_ms,
            report.encode_cpu_ms,
            report.submit_ms
        );
        Ok(report)
    }

    /// Averages accumulated since [`Renderer::new`].
    pub fn stats(&self) -> RenderStats {
        let frames = self.acc.frames.max(1);
        RenderStats {
            frames: self.acc.frames,
            avg_frame_cpu_ms: self.acc.cpu_ms_sum / frames as f64,
            avg_encode_cpu_ms: self.acc.encode_ms_sum / frames as f64,
            avg_submit_ms: self.acc.submit_ms_sum / frames as f64,
            views: self
                .acc
                .views
                .iter()
                .map(|v| ViewStats {
                    id: v.id,
                    name: v.name.clone(),
                    frames_rendered: v.frames_rendered,
                    avg_build_ms: if v.frames_rendered > 0 {
                        v.build_ms_sum / v.frames_rendered as f64
                    } else {
                        0.0
                    },
                    avg_encode_ms: if v.frames_rendered > 0 {
                        v.encode_ms_sum / v.frames_rendered as f64
                    } else {
                        0.0
                    },
                })
                .collect(),
        }
    }


    /// Builds the FrameGraph of one view, records its encoder and returns
    /// finished commands. Runs on a rayon worker thread.
    fn encode_view(&self, view_index: usize) -> Result<ViewEncoded, RhiError> {
        let t0 = Instant::now();
        let view = &self.views[view_index];
        let target = &self.view_targets[view_index];
        let (w, h) = (target.width, target.height);
        let aspect = w as f32 / h.max(1) as f32;
        let view_proj = view.camera.view_proj(aspect);

        // --- FrameGraph for this view ---------------------------------------
        let mut fg: FrameGraph<ViewPass> = FrameGraph::new(view.name.clone());
        let depth = fg.create_depth_target(w, h, DEPTH_FORMAT);
        let color = fg.import_texture(target.texture.view().clone());
        fg.add_pass(PassNode {
            name: format!("{}-scene", view.name),
            color: Some(PassAttachment {
                resource: color,
                load: AttachmentLoad::ClearColor(CLEAR_BG),
                store: PassStore::Store,
            }),
            depth: Some(PassAttachment {
                resource: depth,
                load: AttachmentLoad::ClearDepth(1.0),
                store: PassStore::Discard,
            }),
            reads: Vec::new(),
            writes: vec![color, depth],
            payload: ViewPass::Scene { view_index },
        });
        if view_index == 0 {
            // Primary: composite secondary view textures as quads on top.
            fg.add_pass(PassNode {
                name: "primary-composite".to_string(),
                color: Some(PassAttachment {
                    resource: color,
                    load: AttachmentLoad::Load,
                    store: PassStore::Store,
                }),
                depth: None,
                reads: Vec::new(),
                writes: vec![color],
                payload: ViewPass::Composite {
                    format: OFFSCREEN_COLOR_FORMAT,
                },
            });
        }
        let sched = fg.schedule();
        let build_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Upload per-object uniforms for this view (this view's own buffers).
        let vp = view_proj.to_cols_array();
        for (oi, model) in self.object_models.iter().enumerate() {
            let m = model.to_cols_array();
            let mut data = [0u8; 128];
            for i in 0..16 {
                data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&m[i].to_le_bytes());
            }
            self.device
                .write_buffer(&self.view_objects[view_index][oi].uniform, 0, &data);
        }
        // World mesh: world-space vertices, so the model matrix is identity.
        if let Some(world) = &self.world {
            if let Some(uniform) = world.uniforms.get(view_index) {
                let mut data = [0u8; 128];
                let id = Mat4::IDENTITY.to_cols_array();
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&id[i].to_le_bytes());
                }
                self.device.write_buffer(uniform, 0, &data);
            }
        }

        // --- Record commands for this view ----------------------------------
        let enc_start = Instant::now();
        let mut encoder = self.device.begin_encoder(&view.name)?;
        self.execute_graph_with_schedule(&fg, &sched, &mut *encoder)?;
        let commands = encoder.finish()?;
        let encode_ms = enc_start.elapsed().as_secs_f64() * 1000.0;

        Ok(ViewEncoded {
            view_index,
            id: view.id,
            name: view.name.clone(),
            commands,
            build_ms,
            encode_ms,
        })
    }

    fn resolve_view(
        &self,
        fg: &FrameGraph<ViewPass>,
        transients: &HashMap<u32, TextureResource>,
        id: crate::framegraph::ResourceId,
    ) -> Option<TextureView> {
        if let Some(view) = fg.imported_view(id) {
            return Some(view.clone());
        }
        transients.get(&id.0).map(|t| t.view().clone())
    }

    /// Executes a graph (computes a schedule first).
    fn execute_graph(
        &self,
        fg: &FrameGraph<ViewPass>,
        encoder: &mut dyn CommandEncoder,
    ) -> Result<(), RhiError> {
        let sched = fg.schedule();
        self.execute_graph_with_schedule(fg, &sched, encoder)
    }

    fn execute_graph_with_schedule(
        &self,
        fg: &FrameGraph<ViewPass>,
        sched: &crate::framegraph::Schedule,
        encoder: &mut dyn CommandEncoder,
    ) -> Result<(), RhiError> {
        let mut transients: HashMap<u32, TextureResource> = HashMap::new();
        for (order_idx, &pass_idx) in sched.order.iter().enumerate() {
            // Acquire transient resources whose lifetime starts here.
            for rid in 0..fg.resource_count() {
                if let Some((first, _)) = sched.lifetimes[rid] {
                    if first == order_idx {
                        let kind = fg.resource_kind(crate::framegraph::ResourceId(rid as u32));
                        if matches!(kind, ResourceKind::TransientColor { .. } | ResourceKind::TransientDepth { .. }) {
                            let tex = self.pool.acquire(&*self.device, kind)?;
                            transients.insert(rid as u32, tex);
                        }
                    }
                }
            }

            let pass = &fg.passes()[pass_idx];
            let color_view = match &pass.color {
                Some(att) => Some(self.resolve_view(fg, &transients, att.resource).ok_or_else(
                    || RhiError::Backend(format!("pass '{}': color resource is not available", pass.name)),
                )?),
                None => None,
            };
            let depth_view = match &pass.depth {
                Some(att) => Some(self.resolve_view(fg, &transients, att.resource).ok_or_else(
                    || RhiError::Backend(format!("pass '{}': depth resource is not available", pass.name)),
                )?),
                None => None,
            };

            let mut desc = RenderPassDesc {
                label: pass.name.as_str(),
                colors: Vec::new(),
                depth: None,
            };
            if let (Some(att), Some(view)) = (&pass.color, &color_view) {
                desc.colors.push(ColorAttachment {
                    view,
                    load: match att.load {
                        AttachmentLoad::Load => LoadOpColor::Load,
                        AttachmentLoad::ClearColor(c) => LoadOpColor::Clear(rhi::Color {
                            r: c[0],
                            g: c[1],
                            b: c[2],
                            a: c[3],
                        }),
                        AttachmentLoad::ClearDepth(_) => LoadOpColor::Load,
                    },
                    store: match att.store {
                        PassStore::Store => StoreOp::Store,
                        PassStore::Discard => StoreOp::Discard,
                    },
                });
            }
            if let (Some(att), Some(view)) = (&pass.depth, &depth_view) {
                desc.depth = Some(DepthAttachment {
                    view,
                    load: match att.load {
                        AttachmentLoad::Load => LoadOpDepth::Load,
                        AttachmentLoad::ClearDepth(d) => LoadOpDepth::Clear(d),
                        AttachmentLoad::ClearColor(_) => LoadOpDepth::Load,
                    },
                    store: match att.store {
                        PassStore::Store => StoreOp::Store,
                        PassStore::Discard => StoreOp::Discard,
                    },
                });
            }

            match &pass.payload {
                ViewPass::Scene { view_index: vi } => {
                    let vi = *vi;
                    encoder.begin_render_pass(&desc, &mut |pe| self.record_scene(pe, vi));
                }
                ViewPass::Composite { format } => {
                    let format = *format;
                    encoder.begin_render_pass(&desc, &mut |pe| self.record_insert_quads(pe, format));
                }
                ViewPass::Present { format } => {
                    let format = *format;
                    encoder.begin_render_pass(&desc, &mut |pe| self.record_present(pe, format));
                }
            }

            // Release transients whose lifetime ends here.
            for rid in 0..fg.resource_count() {
                if let Some((_, last)) = sched.lifetimes[rid] {
                    if last == order_idx {
                        if let Some(tex) = transients.remove(&(rid as u32)) {
                            self.pool.release(tex);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn record_scene(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        pe.set_pipeline(&self.scene_pipeline);
        pe.set_vertex_buffer(0, &self.mesh_vb, 0);
        pe.set_index_buffer(&self.mesh_ib, IndexFormat::Uint32, 0);
        let objects = &self.view_objects[view_index];
        for obj in objects.iter() {
            pe.set_bind_group(0, &obj.bind_group, &[]);
            pe.draw_indexed(0..self.index_count, 0, 0..1);
        }
        if let Some(world) = &self.world {
            if let Some(bg) = world.bind_groups.get(view_index) {
                pe.set_pipeline(&self.world_pipeline);
                pe.set_vertex_buffer(0, &world.vb, 0);
                pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
                pe.set_bind_group(0, bg, &[]);
                pe.draw_indexed(0..world.index_count, 0, 0..1);
            }
        }
    }

    fn record_insert_quads(&self, pe: &mut dyn RenderPassEncoder, format: Format) {
        let Some(pipeline) = self.quad_pipelines.get(&format) else {
            log::warn!("no quad pipeline for format {format:?}");
            return;
        };
        pe.set_pipeline(pipeline);
        for quad in &self.insert_quads {
            pe.set_bind_group(0, &quad.bind_group, &[]);
            pe.draw(0..6, 0..1);
        }
    }

    fn record_present(&self, pe: &mut dyn RenderPassEncoder, format: Format) {
        let Some(pipeline) = self.quad_pipelines.get(&format) else {
            log::warn!("no present pipeline for format {format:?}");
            return;
        };
        let Some(quad) = &self.present_quad else {
            return;
        };
        pe.set_pipeline(pipeline);
        pe.set_bind_group(0, &quad.bind_group, &[]);
        pe.draw(0..6, 0..1);
    }
}