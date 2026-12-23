//! `gwe-rhi-wgpu` — RHI adapter built on `wgpu` 31.
//!
//! Implements the `gwe-rhi` contract (instance/device/encoder/resources/
//! surface/readback). All `wgpu` types are private to this crate and stored
//! inside the opaque resource handles defined by the contract.

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use gwe_platform::SharedWindow;
use gwe_rhi as rhi;
use rhi::{
    AdapterInfo, BindGroupDesc, BindGroupLayout, BindGroupLayoutDesc, Buffer, BufferDesc,
    BufferUsage, Capabilities, ColorAttachment, ColorTargetState, CommandEncoder, DepthAttachment,
    DepthStencilDesc, Device, DeviceDesc, FinishedCommands, IndexFormat, LoadOpColor, LoadOpDepth,
    PipelineDesc, RenderPassDesc, RenderPassEncoder, RenderPipeline, RhiError, RhiInstance, Sampler,
    SamplerDesc, Shader, ShaderDesc, ShaderSource, ShaderStages, StoreOp, Surface, SurfaceFrame,
    Texture, TextureData, TextureDesc, TextureResource, TextureUsage, TextureView,
};

// ---------------------------------------------------------------------------
// Conversions (contract types <-> wgpu types)
// ---------------------------------------------------------------------------

fn err<E: std::fmt::Display>(ctx: &str, e: E) -> RhiError {
    RhiError::Backend(format!("{ctx}: {e}"))
}

fn to_wgpu_format(f: rhi::Format) -> wgpu::TextureFormat {
    match f {
        rhi::Format::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        rhi::Format::Rgba8UnormSrgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        rhi::Format::Bgra8Unorm => wgpu::TextureFormat::Bgra8Unorm,
        rhi::Format::Bgra8UnormSrgb => wgpu::TextureFormat::Bgra8UnormSrgb,
        rhi::Format::R8Unorm => wgpu::TextureFormat::R8Unorm,
        rhi::Format::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
        rhi::Format::Depth16Unorm => wgpu::TextureFormat::Depth16Unorm,
        rhi::Format::Depth24Plus => wgpu::TextureFormat::Depth24Plus,
        rhi::Format::Depth32Float => wgpu::TextureFormat::Depth32Float,
    }
}

fn from_wgpu_format(f: wgpu::TextureFormat) -> Option<rhi::Format> {
    Some(match f {
        wgpu::TextureFormat::Rgba8Unorm => rhi::Format::Rgba8Unorm,
        wgpu::TextureFormat::Rgba8UnormSrgb => rhi::Format::Rgba8UnormSrgb,
        wgpu::TextureFormat::Bgra8Unorm => rhi::Format::Bgra8Unorm,
        wgpu::TextureFormat::Bgra8UnormSrgb => rhi::Format::Bgra8UnormSrgb,
        wgpu::TextureFormat::R8Unorm => rhi::Format::R8Unorm,
        wgpu::TextureFormat::Rgba16Float => rhi::Format::Rgba16Float,
        wgpu::TextureFormat::Depth16Unorm => rhi::Format::Depth16Unorm,
        wgpu::TextureFormat::Depth24Plus => rhi::Format::Depth24Plus,
        wgpu::TextureFormat::Depth32Float => rhi::Format::Depth32Float,
        _ => return None,
    })
}

fn to_wgpu_vertex_format(f: rhi::VertexFormat) -> wgpu::VertexFormat {
    match f {
        rhi::VertexFormat::Float32 => wgpu::VertexFormat::Float32,
        rhi::VertexFormat::Float32x2 => wgpu::VertexFormat::Float32x2,
        rhi::VertexFormat::Float32x3 => wgpu::VertexFormat::Float32x3,
        rhi::VertexFormat::Float32x4 => wgpu::VertexFormat::Float32x4,
        rhi::VertexFormat::Uint32 => wgpu::VertexFormat::Uint32,
        rhi::VertexFormat::Uint32x2 => wgpu::VertexFormat::Uint32x2,
        rhi::VertexFormat::Uint32x3 => wgpu::VertexFormat::Uint32x3,
        rhi::VertexFormat::Uint32x4 => wgpu::VertexFormat::Uint32x4,
    }
}

fn to_wgpu_buffer_usage(u: BufferUsage) -> wgpu::BufferUsages {
    let mut out = wgpu::BufferUsages::empty();
    if u.contains(BufferUsage::VERTEX) {
        out |= wgpu::BufferUsages::VERTEX;
    }
    if u.contains(BufferUsage::INDEX) {
        out |= wgpu::BufferUsages::INDEX;
    }
    if u.contains(BufferUsage::UNIFORM) {
        out |= wgpu::BufferUsages::UNIFORM;
    }
    if u.contains(BufferUsage::COPY_SRC) {
        out |= wgpu::BufferUsages::COPY_SRC;
    }
    if u.contains(BufferUsage::COPY_DST) {
        out |= wgpu::BufferUsages::COPY_DST;
    }
    out
}

fn to_wgpu_texture_usage(u: TextureUsage) -> wgpu::TextureUsages {
    let mut out = wgpu::TextureUsages::empty();
    if u.contains(TextureUsage::RENDER_ATTACHMENT) {
        out |= wgpu::TextureUsages::RENDER_ATTACHMENT;
    }
    if u.contains(TextureUsage::TEXTURE_BINDING) {
        out |= wgpu::TextureUsages::TEXTURE_BINDING;
    }
    if u.contains(TextureUsage::COPY_SRC) {
        out |= wgpu::TextureUsages::COPY_SRC;
    }
    if u.contains(TextureUsage::COPY_DST) {
        out |= wgpu::TextureUsages::COPY_DST;
    }
    out
}

fn to_wgpu_filter(f: rhi::FilterMode) -> wgpu::FilterMode {
    match f {
        rhi::FilterMode::Nearest => wgpu::FilterMode::Nearest,
        rhi::FilterMode::Linear => wgpu::FilterMode::Linear,
    }
}

fn to_wgpu_address(a: rhi::AddressMode) -> wgpu::AddressMode {
    match a {
        rhi::AddressMode::ClampToEdge => wgpu::AddressMode::ClampToEdge,
        rhi::AddressMode::Repeat => wgpu::AddressMode::Repeat,
        rhi::AddressMode::MirrorRepeat => wgpu::AddressMode::MirrorRepeat,
    }
}

fn to_wgpu_compare(c: rhi::CompareFunction) -> wgpu::CompareFunction {
    match c {
        rhi::CompareFunction::Never => wgpu::CompareFunction::Never,
        rhi::CompareFunction::Less => wgpu::CompareFunction::Less,
        rhi::CompareFunction::Equal => wgpu::CompareFunction::Equal,
        rhi::CompareFunction::LessEqual => wgpu::CompareFunction::LessEqual,
        rhi::CompareFunction::Greater => wgpu::CompareFunction::Greater,
        rhi::CompareFunction::NotEqual => wgpu::CompareFunction::NotEqual,
        rhi::CompareFunction::GreaterEqual => wgpu::CompareFunction::GreaterEqual,
        rhi::CompareFunction::Always => wgpu::CompareFunction::Always,
    }
}

fn to_wgpu_stages(s: ShaderStages) -> wgpu::ShaderStages {
    let mut out = wgpu::ShaderStages::empty();
    if (s.0 & ShaderStages::VERTEX.0) != 0 {
        out |= wgpu::ShaderStages::VERTEX;
    }
    if (s.0 & ShaderStages::FRAGMENT.0) != 0 {
        out |= wgpu::ShaderStages::FRAGMENT;
    }
    out
}

fn align_up(v: u32, align: u32) -> u32 {
    (v + align - 1) / align * align
}

// ---------------------------------------------------------------------------
// Adapter-private resource payloads
// ---------------------------------------------------------------------------

struct WgpuBuffer(wgpu::Buffer);
struct WgpuTexture {
    texture: wgpu::Texture,
    view: Arc<wgpu::TextureView>,
    format: rhi::Format,
    width: u32,
    height: u32,
}
struct WgpuView(Arc<wgpu::TextureView>);
struct WgpuSampler(wgpu::Sampler);
struct WgpuShader(wgpu::ShaderModule);
struct WgpuBindGroupLayout(wgpu::BindGroupLayout);
struct WgpuBindGroup(wgpu::BindGroup);
struct WgpuPipeline(wgpu::RenderPipeline);
struct WgpuFinishedCommands(Mutex<Option<wgpu::CommandBuffer>>);

#[derive(Clone)]
struct SurfaceState {
    #[allow(dead_code)]
    config: wgpu::SurfaceConfiguration,
    format: rhi::Format,
    width: u32,
    height: u32,
    vsync: bool,
}

struct WgpuSurface {
    surface: wgpu::Surface<'static>,
    state: Mutex<Option<SurfaceState>>,
}

struct WgpuSurfaceFrame {
    texture: Mutex<Option<wgpu::SurfaceTexture>>,
}

// ---------------------------------------------------------------------------
// Instance
// ---------------------------------------------------------------------------

/// `wgpu`-backed RHI instance.
pub struct WgpuInstance {
    instance: wgpu::Instance,
}

impl WgpuInstance {
    pub fn new() -> Result<Self, RhiError> {
        let desc = wgpu::InstanceDescriptor::new_without_display_handle();
        Ok(Self {
            instance: wgpu::Instance::new(desc),
        })
    }
}

impl RhiInstance for WgpuInstance {
    fn create_surface(&self, window: &SharedWindow) -> Result<Surface, RhiError> {
        let surface = self
            .instance
            .create_surface(window.clone())
            .map_err(|e| err("create_surface", e))?;
        Ok(Surface::new(WgpuSurface {
            surface,
            state: Mutex::new(None),
        }))
    }

    fn open_device(
        &self,
        surface: Option<&Surface>,
        desc: &DeviceDesc,
    ) -> Result<Box<dyn Device>, RhiError> {
        let wsurf = match surface {
            Some(s) => Some(
                s.backend::<WgpuSurface>()
                    .ok_or_else(|| RhiError::Backend("surface from another adapter".into()))?,
            ),
            None => None,
        };
        let power = match desc.power_preference {
            rhi::PowerPreference::None => wgpu::PowerPreference::None,
            rhi::PowerPreference::LowPower => wgpu::PowerPreference::LowPower,
            rhi::PowerPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
        };
        let adapter = pollster::block_on(
            self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: power,
                force_fallback_adapter: false,
                compatible_surface: wsurf.map(|s| &s.surface),
                apply_limit_buckets: false,
            }),
        )
        .map_err(|e| err("request_adapter", e))?;

        let info = adapter.get_info();
        let features = adapter.features();
        let limits = adapter.limits();
        // Keep the conservative defaults except for the buffer size limit:
        // a single level vertex buffer can exceed the 256 MiB default, so ask
        // for whatever the adapter reports.
        let required_limits = wgpu::Limits {
            max_buffer_size: limits.max_buffer_size,
            ..wgpu::Limits::default()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some(desc.label.as_str()),
            required_features: wgpu::Features::empty(),
            required_limits,
            ..Default::default()
        }))
        .map_err(|e| err("request_device", e))?;

        let parallel = matches!(
            info.backend,
            wgpu::Backend::Dx12 | wgpu::Backend::Vulkan | wgpu::Backend::Metal
        );
        let caps = Capabilities {
            parallel_encoding: parallel,
            multi_view: true,
            rt: false,
            mesh_shaders: features.contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER),
            bindless: features.contains(wgpu::Features::BUFFER_BINDING_ARRAY)
                && features.contains(wgpu::Features::TEXTURE_BINDING_ARRAY),
            compute_shaders: true,
            timestamp_queries: features.contains(wgpu::Features::TIMESTAMP_QUERY),
            max_color_attachments: limits.max_color_attachments,
        };
        let adapter_info = AdapterInfo {
            name: info.name.clone(),
            backend: format!("{:?}", info.backend),
            device_type: format!("{:?}", info.device_type),
            vendor: info.vendor,
            device: info.device,
            driver: info.driver.clone(),
            driver_info: info.driver_info.clone(),
        };
        Ok(Box::new(WgpuDevice {
            device,
            queue,
            adapter,
            info: adapter_info,
            caps,
        }))
    }
}
// ---------------------------------------------------------------------------
// Device
// ---------------------------------------------------------------------------

struct WgpuDevice {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::Adapter,
    info: AdapterInfo,
    caps: Capabilities,
}

fn poll_device(device: &wgpu::Device, wait: bool) {
    let poll_type = if wait {
        wgpu::PollType::wait_indefinitely()
    } else {
        wgpu::PollType::Poll
    };
    if let Err(e) = device.poll(poll_type) {
        log::warn!("wgpu poll failed: {e:?}");
    }
}

impl WgpuDevice {
    fn make_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(desc.label.as_str()),
            size: wgpu::Extent3d {
                width: desc.width,
                height: desc.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: desc.mip_levels.max(1),
            sample_count: desc.sample_count.max(1),
            dimension: wgpu::TextureDimension::D2,
            format: to_wgpu_format(desc.format),
            usage: to_wgpu_texture_usage(desc.usage),
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = Arc::new(texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let handle = Texture::new(WgpuTexture {
            texture,
            view: view.clone(),
            format: desc.format,
            width: desc.width,
            height: desc.height,
        });
        let view_handle = TextureView::new(WgpuView(view));
        Ok(TextureResource::new(handle, view_handle, desc.width, desc.height, desc.format))
    }
}

impl Device for WgpuDevice {
    fn adapter_info(&self) -> AdapterInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }

    fn create_buffer(&self, desc: &BufferDesc) -> Result<Buffer, RhiError> {
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(desc.label.as_str()),
            size: desc.size,
            usage: to_wgpu_buffer_usage(desc.usage),
            mapped_at_creation: desc.mapped_at_creation,
        });
        Ok(Buffer::new(WgpuBuffer(buffer)))
    }

    fn write_buffer(&self, buffer: &Buffer, offset: u64, data: &[u8]) {
        let b = buffer
            .backend::<WgpuBuffer>()
            .expect("buffer from another adapter");
        self.queue.write_buffer(&b.0, offset, data);
    }

    fn create_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
        self.make_texture(desc)
    }

    fn create_texture_with_data(
        &self,
        desc: &TextureDesc,
        data: &[u8],
    ) -> Result<TextureResource, RhiError> {
        let bpp = desc.format.bytes_per_pixel();
        let expected = (desc.width * desc.height * bpp) as usize;
        if data.len() < expected {
            return Err(RhiError::Backend(format!(
                "texture data too small: {} < {}",
                data.len(),
                expected
            )));
        }
        let handle = self.make_texture(desc)?;
        let wt = handle
            .texture()
            .backend::<WgpuTexture>()
            .expect("texture from another adapter");
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &wt.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data[..expected],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(desc.width * bpp),
                rows_per_image: Some(desc.height),
            },
            wgpu::Extent3d {
                width: desc.width,
                height: desc.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(handle)
    }

    fn create_sampler(&self, desc: &SamplerDesc) -> Result<Sampler, RhiError> {
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some(desc.label.as_str()),
            address_mode_u: to_wgpu_address(desc.address_u),
            address_mode_v: to_wgpu_address(desc.address_v),
            address_mode_w: to_wgpu_address(desc.address_w),
            mag_filter: to_wgpu_filter(desc.mag_filter),
            min_filter: to_wgpu_filter(desc.min_filter),
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Ok(Sampler::new(WgpuSampler(sampler)))
    }

    fn create_shader(&self, desc: &ShaderDesc) -> Result<Shader, RhiError> {
        let ShaderSource::Wgsl(code) = &desc.source;
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(desc.label.as_str()),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(code.as_str())),
        });
        Ok(Shader::new(WgpuShader(module)))
    }

    fn create_bind_group_layout(
        &self,
        desc: &BindGroupLayoutDesc,
    ) -> Result<BindGroupLayout, RhiError> {
        let entries: Vec<wgpu::BindGroupLayoutEntry> = desc
            .entries
            .iter()
            .map(|e| {
                let ty = match e.ty {
                    rhi::BindingType::UniformBuffer => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    rhi::BindingType::StorageBufferReadOnly => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    rhi::BindingType::Texture2D => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    rhi::BindingType::SamplerFiltering => {
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
                    }
                    rhi::BindingType::SamplerNonFiltering => {
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering)
                    }
                };
                wgpu::BindGroupLayoutEntry {
                    binding: e.binding,
                    visibility: to_wgpu_stages(e.visibility),
                    ty,
                    count: None,
                }
            })
            .collect();
        let layout = self
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(desc.label.as_str()),
                entries: &entries,
            });
        Ok(BindGroupLayout::new(WgpuBindGroupLayout(layout)))
    }

    fn create_bind_group(&self, desc: &BindGroupDesc) -> Result<rhi::BindGroup, RhiError> {
        let layout = desc
            .layout
            .backend::<WgpuBindGroupLayout>()
            .ok_or_else(|| RhiError::Backend("layout from another adapter".into()))?;
        let mut entries = Vec::with_capacity(desc.entries.len());
        for e in &desc.entries {
            let resource = match &e.resource {
                rhi::BindingResource::UniformBuffer {
                    buffer,
                    offset,
                    size,
                } => {
                    let b = buffer
                        .backend::<WgpuBuffer>()
                        .ok_or_else(|| RhiError::Backend("buffer from another adapter".into()))?;
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &b.0,
                        offset: *offset,
                        size: NonZeroU64::new(*size),
                    })
                }
                rhi::BindingResource::Texture(tex) => {
                    let t = tex
                        .texture()
                        .backend::<WgpuTexture>()
                        .ok_or_else(|| RhiError::Backend("texture from another adapter".into()))?;
                    wgpu::BindingResource::TextureView(&t.view)
                }
                rhi::BindingResource::Sampler(s) => {
                    let s = s
                        .backend::<WgpuSampler>()
                        .ok_or_else(|| RhiError::Backend("sampler from another adapter".into()))?;
                    wgpu::BindingResource::Sampler(&s.0)
                }
            };
            entries.push(wgpu::BindGroupEntry {
                binding: e.binding,
                resource,
            });
        }
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(desc.label.as_str()),
            layout: &layout.0,
            entries: &entries,
        });
        Ok(rhi::BindGroup::new(WgpuBindGroup(bg)))
    }

    fn create_pipeline(&self, desc: &PipelineDesc) -> Result<RenderPipeline, RhiError> {
        let layouts: Vec<Option<&wgpu::BindGroupLayout>> = desc
            .layout
            .iter()
            .map(|l| {
                l.backend::<WgpuBindGroupLayout>()
                    .map(|l| Some(&l.0))
                    .ok_or_else(|| RhiError::Backend("pipeline layout from another adapter".into()))
            })
            .collect::<Result<_, _>>()?;
        let pipeline_layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(desc.label.as_str()),
                bind_group_layouts: &layouts,
                immediate_size: 0,
            });

        let vs = &desc.vertex;
        let vs_shader = vs
            .shader
            .backend::<WgpuShader>()
            .ok_or_else(|| RhiError::Backend("shader from another adapter".into()))?;
        let attr_lists: Vec<Vec<wgpu::VertexAttribute>> = vs
            .buffers
            .iter()
            .map(|b| {
                b.attributes
                    .iter()
                    .map(|a| wgpu::VertexAttribute {
                        format: to_wgpu_vertex_format(a.format),
                        offset: a.offset as u64,
                        shader_location: a.location,
                    })
                    .collect()
            })
            .collect();
        let vertex_buffers: Vec<Option<wgpu::VertexBufferLayout<'_>>> = vs
            .buffers
            .iter()
            .zip(attr_lists.iter())
            .map(|(b, attrs)| {
                Some(wgpu::VertexBufferLayout {
                    array_stride: b.stride as u64,
                    step_mode: match b.step_mode {
                        rhi::VertexStepMode::Vertex => wgpu::VertexStepMode::Vertex,
                        rhi::VertexStepMode::Instance => wgpu::VertexStepMode::Instance,
                    },
                    attributes: attrs,
                })
            })
            .collect();

        let vertex_state = wgpu::VertexState {
            module: &vs_shader.0,
            entry_point: Some(vs.entry_point.as_str()),
            compilation_options: Default::default(),
            buffers: &vertex_buffers,
        };

        let fs_shader = match &desc.fragment {
            Some(fs) => Some((
                fs,
                fs.shader
                    .backend::<WgpuShader>()
                    .ok_or_else(|| RhiError::Backend("shader from another adapter".into()))?,
            )),
            None => None,
        };
        let targets: Vec<Option<wgpu::ColorTargetState>> = match &fs_shader {
            Some((fs, _)) => fs
                .targets
                .iter()
                .map(|t: &ColorTargetState| {
                    Some(wgpu::ColorTargetState {
                        format: to_wgpu_format(t.format),
                        blend: match t.blend {
                            rhi::BlendMode::Replace => None,
                            rhi::BlendMode::AlphaBlend => Some(wgpu::BlendState::ALPHA_BLENDING),
                        },
                        write_mask: wgpu::ColorWrites::ALL,
                    })
                })
                .collect(),
            None => Vec::new(),
        };
        let fragment_state = fs_shader.as_ref().map(|(fs, shader)| wgpu::FragmentState {
            module: &shader.0,
            entry_point: Some(fs.entry_point.as_str()),
            compilation_options: Default::default(),
            targets: &targets,
        });

        let depth_stencil = desc
            .depth
            .as_ref()
            .map(|d: &DepthStencilDesc| wgpu::DepthStencilState {
                format: to_wgpu_format(d.format),
                depth_write_enabled: Some(d.depth_write),
                depth_compare: Some(to_wgpu_compare(d.depth_compare)),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            });

        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(desc.label.as_str()),
                layout: Some(&pipeline_layout),
                vertex: vertex_state,
                primitive: wgpu::PrimitiveState {
                    topology: match desc.primitive.topology {
                        rhi::PrimitiveTopology::TriangleList => wgpu::PrimitiveTopology::TriangleList,
                        rhi::PrimitiveTopology::TriangleStrip => {
                            wgpu::PrimitiveTopology::TriangleStrip
                        }
                        rhi::PrimitiveTopology::LineList => wgpu::PrimitiveTopology::LineList,
                    },
                    strip_index_format: None,
                    front_face: match desc.primitive.front_face {
                        rhi::FrontFace::Ccw => wgpu::FrontFace::Ccw,
                        rhi::FrontFace::Cw => wgpu::FrontFace::Cw,
                    },
                    cull_mode: match desc.primitive.cull {
                        rhi::CullMode::None => None,
                        rhi::CullMode::Front => Some(wgpu::Face::Front),
                        rhi::CullMode::Back => Some(wgpu::Face::Back),
                    },
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                depth_stencil,
                multisample: wgpu::MultisampleState::default(),
                fragment: fragment_state,
                multiview_mask: None,
                cache: None,
            });
        Ok(RenderPipeline::new(WgpuPipeline(pipeline)))
    }

    fn begin_encoder(&self, label: &str) -> Result<Box<dyn CommandEncoder>, RhiError> {
        let encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
        Ok(Box::new(WgpuEncoder {
            encoder: Some(encoder),
        }))
    }

    fn submit(&self, commands: Vec<FinishedCommands>) -> Result<(), RhiError> {
        let mut buffers = Vec::with_capacity(commands.len());
        for cmd in commands {
            let c = cmd
                .backend::<WgpuFinishedCommands>()
                .ok_or_else(|| RhiError::Backend("commands from another adapter".into()))?;
            let cb = c
                .0
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| RhiError::Backend("commands already submitted".into()))?;
            buffers.push(cb);
        }
        self.queue.submit(buffers);
        Ok(())
    }

    fn poll(&self, wait: bool) {
        poll_device(&self.device, wait);
    }

    fn read_texture(&self, texture: &Texture) -> Result<TextureData, RhiError> {
        let wt = texture
            .backend::<WgpuTexture>()
            .ok_or_else(|| RhiError::Backend("texture from another adapter".into()))?;
        let bpp = wt.format.bytes_per_pixel();
        let row_bytes = wt.width * bpp;
        let padded_row = align_up(row_bytes, wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let staging_size = (padded_row as u64) * (wt.height as u64);

        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gwe-readback"),
            size: staging_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gwe-readback"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &wt.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(wt.height),
                },
            },
            wgpu::Extent3d {
                width: wt.width,
                height: wt.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        poll_device(&self.device, true);
        let map_result = rx
            .recv()
            .map_err(|e| RhiError::Backend(format!("readback channel: {e}")))?;
        map_result.map_err(|e| err("map_async", e))?;

        let view = staging
            .slice(..)
            .get_mapped_range()
            .map_err(|e| err("get_mapped_range", e))?;
        let mut data = vec![0u8; (row_bytes as usize) * (wt.height as usize)];
        for y in 0..wt.height as usize {
            let src = y * padded_row as usize;
            let dst = y * row_bytes as usize;
            data[dst..dst + row_bytes as usize]
                .copy_from_slice(&view[src..src + row_bytes as usize]);
        }
        drop(view);
        staging.unmap();
        Ok(TextureData {
            width: wt.width,
            height: wt.height,
            format: wt.format,
            data,
        })
    }

    fn configure_surface(
        &self,
        surface: &Surface,
        width: u32,
        height: u32,
        vsync: bool,
    ) -> Result<rhi::Format, RhiError> {
        let wsurf = surface
            .backend::<WgpuSurface>()
            .ok_or_else(|| RhiError::Backend("surface from another adapter".into()))?;
        let caps = wsurf.surface.get_capabilities(&self.adapter);
        // Prefer non-sRGB unorm formats: the engine writes display-ready values.
        let pick = [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ]
        .into_iter()
        .find(|f| caps.formats.contains(f))
        .or_else(|| caps.formats.first().copied())
        .ok_or_else(|| RhiError::Backend("surface has no formats".into()))?;
        let format = from_wgpu_format(pick)
            .ok_or_else(|| RhiError::Unsupported(format!("surface format {pick:?}")))?;
        let mut config = wsurf
            .surface
            .get_default_config(&self.adapter, width.max(1), height.max(1))
            .ok_or_else(|| RhiError::Unsupported("surface not supported by adapter".into()))?;
        config.format = pick;
        config.present_mode = if vsync {
            wgpu::PresentMode::AutoVsync
        } else {
            wgpu::PresentMode::AutoNoVsync
        };
        config.usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        config.desired_maximum_frame_latency = 2;
        wsurf.surface.configure(&self.device, &config);
        *wsurf.state.lock().unwrap() = Some(SurfaceState {
            config,
            format,
            width: width.max(1),
            height: height.max(1),
            vsync,
        });
        Ok(format)
    }

    fn acquire_frame(&self, surface: &Surface) -> Result<SurfaceFrame, RhiError> {
        let wsurf = surface
            .backend::<WgpuSurface>()
            .ok_or_else(|| RhiError::Backend("surface from another adapter".into()))?;
        for attempt in 0..2 {
            let Some(state) = wsurf.state.lock().unwrap().clone() else {
                return Err(RhiError::SurfaceOutdated);
            };
            match wsurf.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(st)
                | wgpu::CurrentSurfaceTexture::Suboptimal(st) => {
                    let view = Arc::new(
                        st.texture
                            .create_view(&wgpu::TextureViewDescriptor::default()),
                    );
                    let view_handle = TextureView::new(WgpuView(view));
                    return Ok(SurfaceFrame::new(
                        state.width,
                        state.height,
                        state.format,
                        view_handle,
                        rhi::Opaque::new(WgpuSurfaceFrame {
                            texture: Mutex::new(Some(st)),
                        }),
                    ));
                }
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    if attempt == 0 {
                        self.configure_surface(surface, state.width, state.height, state.vsync)?;
                        continue;
                    }
                    return Err(RhiError::SurfaceOutdated);
                }
                wgpu::CurrentSurfaceTexture::Timeout
                | wgpu::CurrentSurfaceTexture::Occluded
                | wgpu::CurrentSurfaceTexture::Validation => {
                    return Err(RhiError::SurfaceUnavailable);
                }
            }
        }
        Err(RhiError::SurfaceOutdated)
    }

    fn present(&self, frame: SurfaceFrame) -> Result<(), RhiError> {
        let payload = frame
            .backend::<WgpuSurfaceFrame>()
            .ok_or_else(|| RhiError::Backend("frame from another adapter".into()))?;
        let st = payload
            .texture
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| RhiError::Backend("frame already presented".into()))?;
        self.queue.present(st);
        Ok(())
    }
}
// ---------------------------------------------------------------------------
// Command encoder / render pass
// ---------------------------------------------------------------------------

struct WgpuEncoder {
    encoder: Option<wgpu::CommandEncoder>,
}

struct WgpuRenderPass<'a> {
    pass: wgpu::RenderPass<'a>,
}

fn to_wgpu_store(s: StoreOp) -> wgpu::StoreOp {
    match s {
        StoreOp::Store => wgpu::StoreOp::Store,
        StoreOp::Discard => wgpu::StoreOp::Discard,
    }
}

impl CommandEncoder for WgpuEncoder {
    fn begin_render_pass(
        &mut self,
        desc: &RenderPassDesc<'_>,
        record: &mut dyn FnMut(&mut dyn RenderPassEncoder),
    ) {
        let encoder = self.encoder.as_mut().expect("encoder already finished");
        let color_atts: Vec<Option<wgpu::RenderPassColorAttachment<'_>>> = desc
            .colors
            .iter()
            .map(|c: &ColorAttachment<'_>| {
                let view = c
                    .view
                    .backend::<WgpuView>()
                    .expect("view from another adapter");
                let load = match c.load {
                    LoadOpColor::Load => wgpu::LoadOp::Load,
                    LoadOpColor::Clear(col) => wgpu::LoadOp::Clear(wgpu::Color {
                        r: col.r,
                        g: col.g,
                        b: col.b,
                        a: col.a,
                    }),
                };
                Some(wgpu::RenderPassColorAttachment {
                    view: &view.0,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: to_wgpu_store(c.store),
                    },
                })
            })
            .collect();
        let depth_att = desc.depth.as_ref().map(|d: &DepthAttachment<'_>| {
            let view = d
                .view
                .backend::<WgpuView>()
                .expect("depth view from another adapter");
            let load = match d.load {
                LoadOpDepth::Load => wgpu::LoadOp::Load,
                LoadOpDepth::Clear(v) => wgpu::LoadOp::Clear(v),
            };
            wgpu::RenderPassDepthStencilAttachment {
                view: &view.0,
                depth_ops: Some(wgpu::Operations {
                    load,
                    store: to_wgpu_store(d.store),
                }),
                stencil_ops: None,
            }
        });
        let rpd = wgpu::RenderPassDescriptor {
            label: Some(desc.label),
            color_attachments: &color_atts,
            depth_stencil_attachment: depth_att,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        };
        let pass = encoder.begin_render_pass(&rpd);
        let mut rpe = WgpuRenderPass { pass };
        record(&mut rpe);
    }

    fn finish(self: Box<Self>) -> Result<FinishedCommands, RhiError> {
        let mut me = *self;
        let encoder = me
            .encoder
            .take()
            .ok_or_else(|| RhiError::Backend("encoder already finished".into()))?;
        Ok(FinishedCommands::new(WgpuFinishedCommands(Mutex::new(Some(
            encoder.finish(),
        )))))
    }
}

impl RenderPassEncoder for WgpuRenderPass<'_> {
    fn set_pipeline(&mut self, pipeline: &RenderPipeline) {
        let p = pipeline
            .backend::<WgpuPipeline>()
            .expect("pipeline from another adapter");
        self.pass.set_pipeline(&p.0);
    }

    fn set_bind_group(&mut self, index: u32, group: &rhi::BindGroup, dynamic_offsets: &[u32]) {
        let g = group
            .backend::<WgpuBindGroup>()
            .expect("bind group from another adapter");
        self.pass.set_bind_group(index, &g.0, dynamic_offsets);
    }

    fn set_vertex_buffer(&mut self, slot: u32, buffer: &Buffer, offset: u64) {
        let b = buffer
            .backend::<WgpuBuffer>()
            .expect("buffer from another adapter");
        self.pass.set_vertex_buffer(slot, b.0.slice(offset..));
    }

    fn set_index_buffer(&mut self, buffer: &Buffer, format: IndexFormat, offset: u64) {
        let b = buffer
            .backend::<WgpuBuffer>()
            .expect("buffer from another adapter");
        let fmt = match format {
            IndexFormat::Uint16 => wgpu::IndexFormat::Uint16,
            IndexFormat::Uint32 => wgpu::IndexFormat::Uint32,
        };
        self.pass.set_index_buffer(b.0.slice(offset..), fmt);
    }

    fn set_viewport(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.pass.set_viewport(x, y, width, height, 0.0, 1.0);
    }

    fn draw(&mut self, vertices: std::ops::Range<u32>, instances: std::ops::Range<u32>) {
        self.pass.draw(vertices, instances);
    }

    fn draw_indexed(
        &mut self,
        indices: std::ops::Range<u32>,
        base_vertex: i32,
        instances: std::ops::Range<u32>,
    ) {
        self.pass.draw_indexed(indices, base_vertex, instances);
    }
}