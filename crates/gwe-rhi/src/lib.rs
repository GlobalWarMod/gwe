//! `gwe-rhi` — Render Hardware Interface **contract**.
//!
//! This crate defines the only render API the engine/game code may depend on:
//! traits, POD descriptors and opaque resource handles. No backend technology
//! types (wgpu, DX12, Vulkan, ...) are exposed here; adapters such as
//! `gwe-rhi-wgpu` implement [`RhiInstance`] / [`Device`] and store their
//! private state inside the opaque resource handles declared in this crate.

use std::any::Any;
use std::fmt;
use std::ops::{BitOr, BitOrAssign, Range};
use std::sync::Arc;

use gwe_platform::SharedWindow;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Error returned by any RHI operation. Errors are values, never panics.
#[derive(Clone, Debug)]
pub enum RhiError {
    /// Backend-specific failure (device creation, validation, submission).
    Backend(String),
    /// The requested feature/operation is not supported by this adapter.
    Unsupported(String),
    /// Swapchain / surface needs reconfiguration, or the adapter already
    /// reconfigured it once (`plan 88/S1`: exactly one reconfigure per
    /// acquire is done inside the adapter; the caller does not configure).
    SurfaceOutdated,
    /// Operation cannot be completed in the current state (e.g. surface not
    /// configured yet because the window is zero-sized).
    SurfaceUnavailable,
    /// Acquire of the next frame timed out (transient). The adapter already
    /// spent its bounded in-call deferral; retry after a short wait.
    SurfaceTimeout,
    /// Window/surface is occluded or zero-sized: wait for a window event
    /// (rare poll allowed), do not spin.
    SurfaceOccluded,
    /// Surface was lost and recreating it failed or its bounded recreate
    /// budget was exhausted; the message carries the diagnostic counts.
    SurfaceLost(String),
    /// Acquire failed with a validation error: reproducible diagnostic with
    /// the bounded retry counts; the surface is not used again until it is
    /// reconfigured.
    SurfaceValidation(String),
}

impl fmt::Display for RhiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RhiError::Backend(msg) => write!(f, "rhi backend error: {msg}"),
            RhiError::Unsupported(msg) => write!(f, "rhi unsupported: {msg}"),
            RhiError::SurfaceOutdated => write!(f, "rhi surface outdated"),
            RhiError::SurfaceUnavailable => write!(f, "rhi surface unavailable"),
            RhiError::SurfaceTimeout => write!(f, "rhi surface acquire timeout"),
            RhiError::SurfaceOccluded => write!(f, "rhi surface occluded"),
            RhiError::SurfaceLost(msg) => write!(f, "rhi surface lost: {msg}"),
            RhiError::SurfaceValidation(msg) => write!(f, "rhi surface validation: {msg}"),
        }
    }
}
impl std::error::Error for RhiError {}


/// Stage of shader preparation a failure belongs to (diagnostics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderErrorStage {
    /// Reading, preprocessing or parsing the shader source.
    Parse,
    /// Creating the backend shader module (SPIR-V or WGSL).
    Module,
    /// Creating a pipeline from shader module(s).
    Pipeline,
}

impl ShaderErrorStage {
    /// Lowercase stage token used in error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parse => "parse",
            Self::Module => "module",
            Self::Pipeline => "pipeline",
        }
    }
}

impl RhiError {
    /// Shader failure carrying the stage, shader file name, backend and
    /// adapter name (when the adapter info is known).
    pub fn shader(
        stage: ShaderErrorStage,
        file: &str,
        info: &AdapterInfo,
        detail: impl fmt::Display,
    ) -> RhiError {
        RhiError::Backend(format!(
            "shader `{file}` failed at {} stage on backend {} (adapter `{}`): {detail}",
            stage.as_str(),
            info.backend,
            info.name
        ))
    }
}

// ---------------------------------------------------------------------------
// Opaque resource handles
// ---------------------------------------------------------------------------

/// Object-safe base of every opaque resource owned by an adapter.
pub trait Resource: Send + Sync + 'static {
    fn as_any(&self) -> &dyn Any;
}

impl<T: Send + Sync + 'static> Resource for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Type-erased shared reference to an adapter-private resource.
#[derive(Clone)]
pub struct Opaque(Arc<dyn Resource>);

impl Opaque {
    pub fn new<R: Resource>(resource: R) -> Self {
        Self(Arc::new(resource))
    }

    /// Downcast to the concrete adapter type.
    pub fn get<T: 'static>(&self) -> Option<&T> {
        // Explicit deref: `Arc<dyn Resource>` itself implements `Resource`
        // through the blanket impl, so method resolution must target the
        // trait object, not the `Arc`.
        let inner: &dyn Resource = &*self.0;
        inner.as_any().downcast_ref::<T>()
    }
}

impl fmt::Debug for Opaque {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Opaque")
    }
}

macro_rules! opaque_handle {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug)]
        pub struct $name {
            inner: Opaque,
        }

        impl $name {
            /// Wraps an adapter-private resource payload.
            pub fn new<R: Resource>(resource: R) -> Self {
                Self { inner: Opaque::new(resource) }
            }

            pub fn opaque(&self) -> &Opaque {
                &self.inner
            }

            /// Adapter-private accessor (used by adapters only).
            pub fn backend<T: 'static>(&self) -> Option<&T> {
                self.inner.get::<T>()
            }
        }
    };
}

opaque_handle!(
    /// GPU buffer (vertex/index/uniform/staging).
    Buffer
);
opaque_handle!(
    /// GPU texture.
    Texture
);
opaque_handle!(
    /// View of a texture's subresource (default view in v0).
    TextureView
);
opaque_handle!(
    /// Sampler state.
    Sampler
);
opaque_handle!(
    /// Compiled shader module.
    Shader
);
opaque_handle!(
    /// Bind group layout.
    BindGroupLayout
);
opaque_handle!(
    /// Bound set of resources.
    BindGroup
);
opaque_handle!(
    /// Graphics pipeline state object.
    RenderPipeline
);
opaque_handle!(ComputePipeline);
opaque_handle!(
    /// Presentation surface owned by the window.
    Surface
);
opaque_handle!(
    /// GPU timestamp timer set (query set + double/triple buffered readback),
    /// created by [`Device::create_gpu_timers`]. Marks are written into the
    /// encoder with [`CommandEncoder::write_timestamp`] and read back
    /// non-blockingly with [`Device::resolve_gpu_timers`] /
    /// [`Device::poll_gpu_timers`].
    GpuTimers
);

/// Snapshot of GPU timestamp marks of one completed frame.
///
/// `marks_ms[i]` is the GPU timestamp (milliseconds, arbitrary origin, same
/// clock for the whole frame) written into slot `i`, or `None` when that slot
/// was not written / its result is not available yet. Pass durations are the
/// differences of two marks; the values are comparable within one frame only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuTimingFrame {
    pub marks_ms: Vec<Option<f64>>,
}

impl GpuTimingFrame {
    /// Duration between mark `from` and mark `to` in milliseconds, when both
    /// are available.
    pub fn span_ms(&self, from: u32, to: u32) -> Option<f64> {
        let a = (*self.marks_ms.get(from as usize)?)?;
        let b = (*self.marks_ms.get(to as usize)?)?;
        Some((b - a).max(0.0))
    }
}

/// Texture handle with its default view and POD metadata.
#[derive(Clone, Debug)]
pub struct TextureHandle {
    texture: Texture,
    view: TextureView,
    width: u32,
    height: u32,
    format: Format,
    usage: TextureUsage,
    mip_levels: u32,
    samples: u32,
}

impl TextureHandle {
    pub fn new(
        texture: Texture,
        view: TextureView,
        width: u32,
        height: u32,
        format: Format,
    ) -> Self {
        Self {
            texture,
            view,
            width,
            height,
            format,
            usage: if format == Format::Depth32Float {
                TextureUsage::RENDER_ATTACHMENT
            } else {
                TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING
            },
            mip_levels: 1,
            samples: 1,
        }
    }

    pub fn from_desc(texture: Texture, view: TextureView, desc: &TextureDesc) -> Self {
        Self {
            texture, view, width: desc.width, height: desc.height, format: desc.format,
            usage: desc.usage, mip_levels: desc.mip_levels, samples: desc.sample_count,
        }
    }

    pub fn matches_desc(&self, desc: &TextureDesc) -> bool {
        self.width == desc.width && self.height == desc.height && self.format == desc.format
            && self.usage == desc.usage && self.mip_levels == desc.mip_levels
            && self.samples == desc.sample_count
    }

    pub fn allocation_bytes(&self) -> u64 {
        let mut bytes = 0u64;
        for i in 0..self.mip_levels.min(32) {
            bytes = bytes.saturating_add(self.format.row_bytes((self.width >> i).max(1))
                .saturating_mul(self.format.rows((self.height >> i).max(1)) as u64));
        }
        bytes.saturating_mul(self.samples as u64)
    }

    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    pub fn view(&self) -> &TextureView {
        &self.view
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn format(&self) -> Format {
        self.format
    }
}

// Re-export alias used by the public API: a texture always comes with a view.
pub use TextureHandle as TextureResource;

/// One acquired frame of a presentation surface.
pub struct SurfaceFrame {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub view: TextureView,
    inner: Opaque,
}

impl SurfaceFrame {
    pub fn new(
        width: u32,
        height: u32,
        format: Format,
        view: TextureView,
        inner: Opaque,
    ) -> Self {
        Self {
            width,
            height,
            format,
            view,
            inner,
        }
    }

    pub fn backend<T: 'static>(&self) -> Option<&T> {
        self.inner.get::<T>()
    }
}

// ---------------------------------------------------------------------------
// POD types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Extent2D {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    pub a: f64,
}

impl Color {
    pub const fn rgb(r: f64, g: f64, b: f64) -> Self {
        Self { r, g, b, a: 1.0 }
    }
}

/// Texture / render target formats used by the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Rgba8Unorm,
    Rgba8UnormSrgb,
    Bgra8Unorm,
    Bgra8UnormSrgb,
    R8Unorm,
    Rgba16Float,
    /// Single-channel 32-bit float (`R32Float`): linear depth copy of the
    /// water soft-depth pass (`textureLoad` only, unfilterable).
    R32Float,
    Depth16Unorm,
    Depth24Plus,
    Depth32Float,
    // --- block-compressed (BC) formats (DDS DXT1/DXT3/DXT5, ATI1/ATI2) ----
    /// BC1 (DXT1): RGB + 1-bit punch-through alpha, 8 bytes per 4x4 block.
    Bc1RgbaUnorm,
    Bc1RgbaUnormSrgb,
    /// BC2 (DXT3): RGBA with explicit 4-bit alpha, 16 bytes per 4x4 block.
    Bc2RgbaUnorm,
    Bc2RgbaUnormSrgb,
    /// BC3 (DXT5): RGBA with interpolated alpha, 16 bytes per 4x4 block.
    Bc3RgbaUnorm,
    Bc3RgbaUnormSrgb,
    /// BC4 (ATI1): single channel, 8 bytes per 4x4 block.
    Bc4Unorm,
    /// BC5 (ATI2): two channels (RG), 16 bytes per 4x4 block.
    Bc5Unorm,
}

impl Format {
    pub fn is_depth(self) -> bool {
        matches!(
            self,
            Format::Depth16Unorm | Format::Depth24Plus | Format::Depth32Float
        )
    }

    /// `true` for block-compressed formats (4x4 texel blocks, see
    /// [`Format::block_bytes`]).
    pub fn is_block_compressed(self) -> bool {
        matches!(
            self,
            Format::Bc1RgbaUnorm
                | Format::Bc1RgbaUnormSrgb
                | Format::Bc2RgbaUnorm
                | Format::Bc2RgbaUnormSrgb
                | Format::Bc3RgbaUnorm
                | Format::Bc3RgbaUnormSrgb
                | Format::Bc4Unorm
                | Format::Bc5Unorm
        )
    }

    /// Bytes of one 4x4 block for the compressed formats, `None` otherwise.
    pub fn block_bytes(self) -> Option<u32> {
        match self {
            Format::Bc1RgbaUnorm | Format::Bc1RgbaUnormSrgb | Format::Bc4Unorm => Some(8),
            Format::Bc2RgbaUnorm
            | Format::Bc2RgbaUnormSrgb
            | Format::Bc3RgbaUnorm
            | Format::Bc3RgbaUnormSrgb
            | Format::Bc5Unorm => Some(16),
            _ => None,
        }
    }

    /// Bytes per texel for the uncompressed formats (`0` for block-compressed
    /// formats: use [`Format::block_bytes`] / [`Format::row_bytes`] /
    /// [`Format::level_size`] for those).
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Format::R32Float => 4,
            Format::Rgba8Unorm
            | Format::Rgba8UnormSrgb
            | Format::Bgra8Unorm
            | Format::Bgra8UnormSrgb => 4,
            Format::R8Unorm => 1,
            Format::Rgba16Float => 8,
            Format::Depth16Unorm => 2,
            Format::Depth24Plus => 4,
            Format::Depth32Float => 4,
            Format::Bc1RgbaUnorm
            | Format::Bc1RgbaUnormSrgb
            | Format::Bc2RgbaUnorm
            | Format::Bc2RgbaUnormSrgb
            | Format::Bc3RgbaUnorm
            | Format::Bc3RgbaUnormSrgb
            | Format::Bc4Unorm
            | Format::Bc5Unorm => 0,
        }
    }

    /// Number of rows of one mip level of the given height: blocks of 4 for
    /// compressed formats, texels otherwise.
    pub fn rows(self, height: u32) -> u32 {
        if self.is_block_compressed() {
            (height.max(1)).div_ceil(4)
        } else {
            height.max(1)
        }
    }

    /// Bytes of one row of one mip level of the given width: `blocks_x *
    /// block_bytes` for compressed formats, `width * bytes_per_pixel`
    /// otherwise.
    pub fn row_bytes(self, width: u32) -> u64 {
        let w = width.max(1) as u64;
        match self.block_bytes() {
            Some(bb) => w.div_ceil(4) * bb as u64,
            None => w * self.bytes_per_pixel() as u64,
        }
    }

    /// Tightly packed byte size of one mip level of the given dimensions
    /// (compressed formats: `blocks_x * blocks_y * block_bytes`, the padding
    /// of the last partial row of blocks is not included twice).
    pub fn level_size(self, width: u32, height: u32) -> u64 {
        self.row_bytes(width) * self.rows(height) as u64
    }

    /// [`Format::row_bytes`] with checked arithmetic (`None` on overflow).
    pub fn checked_row_bytes(self, width: u32) -> Option<u64> {
        let w = width.max(1) as u64;
        match self.block_bytes() {
            Some(bb) => w.div_ceil(4).checked_mul(bb as u64),
            None => w.checked_mul(self.bytes_per_pixel() as u64),
        }
    }

    /// [`Format::level_size`] with checked arithmetic: the row bytes times the
    /// row count, both products checked (`None` on overflow or a zero row).
    pub fn checked_level_size(self, width: u32, height: u32) -> Option<u64> {
        self.checked_row_bytes(width)?.checked_mul(self.rows(height) as u64)
    }
}

/// Full mip chain length of a `width x height` 2D texture (level 0 included).
pub fn max_mip_levels(width: u32, height: u32) -> u32 {
    let m = width.max(height).max(1);
    32 - m.leading_zeros()
}

/// Row pitch alignment of a texture copy (`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`).
pub const COPY_ROW_ALIGNMENT: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VertexFormat {
    Float32,
    Float32x2,
    Float32x3,
    Float32x4,
    Uint32,
    Uint32x2,
    Uint32x3,
    Uint32x4,
}

impl VertexFormat {
    pub fn byte_size(self) -> u32 {
        match self {
            VertexFormat::Float32 | VertexFormat::Uint32 => 4,
            VertexFormat::Float32x2 | VertexFormat::Uint32x2 => 8,
            VertexFormat::Float32x3 | VertexFormat::Uint32x3 => 12,
            VertexFormat::Float32x4 | VertexFormat::Uint32x4 => 16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexStepMode {
    Vertex,
    Instance,
}

#[derive(Clone, Debug)]
pub struct VertexAttribute {
    pub location: u32,
    pub offset: u32,
    pub format: VertexFormat,
}

#[derive(Clone, Debug)]
pub struct VertexBufferLayout {
    pub stride: u32,
    pub step_mode: VertexStepMode,
    pub attributes: Vec<VertexAttribute>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexFormat {
    Uint16,
    Uint32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimitiveTopology {
    TriangleList,
    TriangleStrip,
    LineList,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CullMode {
    None,
    Front,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontFace {
    Ccw,
    Cw,
}

#[derive(Clone, Debug)]
pub struct PrimitiveDesc {
    pub topology: PrimitiveTopology,
    pub cull: CullMode,
    pub front_face: FrontFace,
}

impl Default for PrimitiveDesc {
    fn default() -> Self {
        Self {
            topology: PrimitiveTopology::TriangleList,
            cull: CullMode::Back,
            front_face: FrontFace::Ccw,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareFunction {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Replace,
    AlphaBlend,
    /// Additive blending (`src * 1 + dst * 1`): glows, light planes.
    Additive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorTargetState {
    pub format: Format,
    pub blend: BlendMode,
}

#[derive(Clone, Debug)]
pub struct DepthStencilDesc {
    pub format: Format,
    pub depth_write: bool,
    pub depth_compare: CompareFunction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressMode {
    ClampToEdge,
    Repeat,
    MirrorRepeat,
}

// --- resource usage flags (own bitflags, no external crate needed) ---------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BufferUsage(pub u32);

impl BufferUsage {
    pub const NONE: BufferUsage = BufferUsage(0);
    pub const VERTEX: BufferUsage = BufferUsage(1 << 0);
    pub const INDEX: BufferUsage = BufferUsage(1 << 1);
    pub const UNIFORM: BufferUsage = BufferUsage(1 << 2);
    pub const COPY_SRC: BufferUsage = BufferUsage(1 << 3);
    pub const COPY_DST: BufferUsage = BufferUsage(1 << 4);
    /// Draw arguments, optionally generated by a compute dispatch.
    pub const INDIRECT: BufferUsage = BufferUsage(1 << 6);
    /// Shader storage, access mode is selected by the binding layout.
    pub const STORAGE: BufferUsage = BufferUsage(1 << 5);

    pub fn contains(self, other: BufferUsage) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for BufferUsage {
    type Output = BufferUsage;
    fn bitor(self, rhs: BufferUsage) -> BufferUsage {
        BufferUsage(self.0 | rhs.0)
    }
}

impl BitOrAssign for BufferUsage {
    fn bitor_assign(&mut self, rhs: BufferUsage) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TextureUsage(pub u32);

impl TextureUsage {
    pub const NONE: TextureUsage = TextureUsage(0);
    pub const RENDER_ATTACHMENT: TextureUsage = TextureUsage(1 << 0);
    pub const TEXTURE_BINDING: TextureUsage = TextureUsage(1 << 1);
    pub const COPY_SRC: TextureUsage = TextureUsage(1 << 2);
    pub const STORAGE_BINDING: TextureUsage = TextureUsage(1 << 4);
    pub const COPY_DST: TextureUsage = TextureUsage(1 << 3);

    pub fn contains(self, other: TextureUsage) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for TextureUsage {
    type Output = TextureUsage;
    fn bitor(self, rhs: TextureUsage) -> TextureUsage {
        TextureUsage(self.0 | rhs.0)
    }
}

impl BitOrAssign for TextureUsage {
    fn bitor_assign(&mut self, rhs: TextureUsage) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ShaderStages(pub u32);

impl ShaderStages {
    pub const COMPUTE: ShaderStages = ShaderStages(1 << 2);
    pub const VERTEX: ShaderStages = ShaderStages(1 << 0);
    pub const FRAGMENT: ShaderStages = ShaderStages(1 << 1);
    pub const VERTEX_FRAGMENT: ShaderStages = ShaderStages(1 << 0 | 1 << 1);
}

impl BitOr for ShaderStages {
    type Output = ShaderStages;
    fn bitor(self, rhs: ShaderStages) -> ShaderStages {
        ShaderStages(self.0 | rhs.0)
    }
}

// ---------------------------------------------------------------------------
// Capabilities / adapter info
// ---------------------------------------------------------------------------

/// Feature set reported by the adapter. The engine degrades based on these
/// flags instead of inspecting backend names.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    /// Different `CommandEncoder`s can be recorded on different threads in
    /// parallel and submitted together (DX12/Vulkan/Metal: true; GL: false).
    pub parallel_encoding: bool,
    /// Several render views (cameras/targets) can be rendered in one frame.
    pub multi_view: bool,
    /// Hardware ray tracing pipelines are available.
    pub rt: bool,
    /// Fragment shaders can access a pair of writable/read-only storage buffers.
    pub fragment_history: bool,
    /// Mesh shader pipelines are available.
    pub mesh_shaders: bool,
    /// Bindless-style resource arrays are available.
    pub bindless: bool,
    /// Compute shaders are available.
    pub compute_shaders: bool,
    pub indirect: bool,
    pub sampled_depth: bool,
    pub storage_r32float: bool,
    pub max_dispatch: u32,
    pub max_workgroup_invocations: u32,
    pub max_storage_binding: u64,
    pub max_bind_groups: u32,
    /// Timestamp queries are available at all (`wgpu::Features::TIMESTAMP_QUERY`).
    pub timestamp_queries: bool,
    /// GPU timestamps can be written from a command encoder outside render
    /// passes and resolved/read back by the device
    /// (`TIMESTAMP_QUERY | TIMESTAMP_QUERY_INSIDE_ENCODERS`). Only then
    /// [`Device::create_gpu_timers`] returns `Some` and GPU pass timings exist.
    pub gpu_timestamps: bool,
    /// Max colour attachments per render pass.
    pub max_color_attachments: u32,
    /// Block-compressed texture formats (BC1..BC5) are supported.
    pub bc_textures: bool,
    /// Maximum width / height of a 2D texture in the device limits
    /// (`max_texture_dimension_2d`). `0` = not reported by the device (stub
    /// devices in tests): the limit is not enforced.
    pub max_texture_dimension_2d: u32,
    /// Maximum array layers of a texture (`max_texture_array_layers`).
    /// `0` = not reported, the limit is not enforced.
    pub max_texture_array_layers: u32,
    /// Maximum single buffer size (`max_buffer_size`): also bounds a texture
    /// copy staging buffer. `0` = not reported, the limit is not enforced.
    pub max_buffer_size: u64,
}

impl Capabilities {
    /// Minimum for a depth reduction and an indexed indirect argument buffer.
    /// F (CPU frustum lists) requires none of these features.
    pub fn supports_depth_cull(&self) -> bool {
        self.compute_shaders && self.indirect && self.sampled_depth && self.storage_r32float
            && self.max_dispatch > 0 && self.max_workgroup_invocations >= 64
            && self.max_storage_binding >= 20 && self.max_bind_groups >= 1
    }

    /// `true` when `format` can be used as a texture format on this adapter:
    /// uncompressed formats always, block-compressed (BC1..BC5) only when
    /// [`Capabilities::bc_textures`] is set.
    pub fn supports_texture_format(&self, format: Format) -> bool {
        !format.is_block_compressed() || self.bc_textures
    }

    /// Validates a texture format before any backend resource is created.
    /// Returns a named [`RhiError::Unsupported`] error for a block-compressed
    /// format on an adapter without BC support (`bc_textures == false`).
    pub fn check_texture_format(&self, label: &str, format: Format) -> Result<(), RhiError> {
        if self.supports_texture_format(format) {
            return Ok(());
        }
        Err(RhiError::Unsupported(format!(
            "texture '{label}': format {format:?} is block-compressed (BC1-BC5) but the adapter \
             does not support BC textures (capabilities.bc_textures = false)"
        )))
    }

    /// Validates the dimensions of a texture before it is created against the
    /// device limits reported in `capabilities` (plan 94 D2): non-zero size,
    /// `max_texture_dimension_2d` per axis, `max_texture_array_layers` layers
    /// and a mip count that fits the full chain of the base level.
    pub fn check_texture_size(
        &self,
        label: &str,
        width: u32,
        height: u32,
        layers: u32,
        mip_levels: u32,
    ) -> Result<(), RhiError> {
        if width == 0 || height == 0 {
            return Err(RhiError::Unsupported(format!(
                "texture '{label}': zero size {width}x{height}"
            )));
        }
        if layers == 0 {
            return Err(RhiError::Unsupported(format!(
                "texture '{label}': zero array layers"
            )));
        }
        let max_dim = self.max_texture_dimension_2d;
        if max_dim > 0 && (width > max_dim || height > max_dim) {
            return Err(RhiError::Unsupported(format!(
                "texture '{label}': size {width}x{height} exceeds the device limit \
                 max_texture_dimension_2d = {max_dim}"
            )));
        }
        let max_layers = self.max_texture_array_layers;
        if max_layers > 0 && layers > max_layers {
            return Err(RhiError::Unsupported(format!(
                "texture '{label}': {layers} layers exceed the device limit \
                 max_texture_array_layers = {max_layers}"
            )));
        }
        let full_chain = max_mip_levels(width, height);
        if mip_levels == 0 || mip_levels > full_chain {
            return Err(RhiError::Unsupported(format!(
                "texture '{label}': {mip_levels} mip levels exceed the full chain \
                 ({full_chain}) of {width}x{height}"
            )));
        }
        Ok(())
    }

    /// Validates a full texture descriptor (format + size + layers + mips)
    /// against the device limits before the backend creates the resource.
    pub fn check_texture_desc(&self, desc: &TextureDesc) -> Result<(), RhiError> {
        self.check_texture_format(desc.label.as_str(), desc.format)?;
        self.check_texture_size(
            desc.label.as_str(),
            desc.width,
            desc.height,
            1,
            desc.mip_levels.max(1),
        )
    }

    /// Size of a texture copy staging buffer for `row_bytes` x `rows`: the row
    /// pitch is aligned up to [`COPY_ROW_ALIGNMENT`], every product is checked
    /// and the total must fit `max_buffer_size` (when reported). Returns the
    /// aligned staging size; over-budget requests are a named error, not an
    /// unchecked allocation.
    pub fn checked_copy_staging(
        &self,
        label: &str,
        row_bytes: u64,
        rows: u32,
    ) -> Result<u64, RhiError> {
        let align = COPY_ROW_ALIGNMENT as u64;
        let padded = row_bytes
            .checked_add(align - 1)
            .map(|v| v / align * align)
            .filter(|&v| v > 0)
            .ok_or_else(|| {
                RhiError::Unsupported(format!(
                    "copy '{label}': row pitch {row_bytes} overflows the 256-byte alignment"
                ))
            })?;
        let total = padded.checked_mul(rows as u64).ok_or_else(|| {
            RhiError::Unsupported(format!(
                "copy '{label}': staging size {padded} x {rows} rows overflows u64"
            ))
        })?;
        if self.max_buffer_size > 0 && total > self.max_buffer_size {
            return Err(RhiError::Unsupported(format!(
                "copy '{label}': staging buffer {total} bytes exceeds the device limit \
                 max_buffer_size = {} bytes",
                self.max_buffer_size
            )));
        }
        Ok(total)
    }

    /// [`Capabilities::checked_copy_staging`] for a `width x height` texture
    /// of `format`: the row pitch is `format.row_bytes(width)` computed with
    /// checked arithmetic.
    pub fn check_copy_staging(
        &self,
        label: &str,
        width: u32,
        height: u32,
        format: Format,
    ) -> Result<u64, RhiError> {
        let row_bytes = format.checked_row_bytes(width).ok_or_else(|| {
            RhiError::Unsupported(format!(
                "copy '{label}': {width} px row pitch overflows u64"
            ))
        })?;
        let rows = format.rows(height);
        self.checked_copy_staging(label, row_bytes, rows)
    }
}

#[derive(Clone, Debug, Default)]
pub struct AdapterInfo {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub vendor: u32,
    pub device: u32,
    pub driver: String,
    pub driver_info: String,
}

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerPreference {
    None,
    LowPower,
    HighPerformance,
}

#[derive(Clone, Debug)]
pub struct DeviceDesc {
    pub label: String,
    pub power_preference: PowerPreference,
    /// Startup ray profile (0 off, 1 performance, 2 quality, 3 experimental).
    /// None delegates to the backend default, including legacy environment settings.
    pub rt_profile: Option<u32>,
}

impl Default for DeviceDesc {
    fn default() -> Self {
        Self {
            label: "gwe-device".to_string(),
            power_preference: PowerPreference::HighPerformance,
            rt_profile: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BufferDesc {
    pub label: String,
    pub size: u64,
    pub usage: BufferUsage,
    pub mapped_at_creation: bool,
}

impl BufferDesc {
    pub fn new(label: &str, size: u64, usage: BufferUsage) -> Self {
        Self {
            label: label.to_string(),
            size,
            usage,
            mapped_at_creation: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextureDesc {
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub usage: TextureUsage,
    pub sample_count: u32,
    pub mip_levels: u32,
}

impl TextureDesc {
    pub fn new(label: &str, width: u32, height: u32, format: Format, usage: TextureUsage) -> Self {
        Self {
            label: label.to_string(),
            width,
            height,
            format,
            usage,
            sample_count: 1,
            mip_levels: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SamplerDesc {
    pub label: String,
    pub mag_filter: FilterMode,
    pub min_filter: FilterMode,
    /// Filtering between mip levels (ignored for single-level textures).
    pub mipmap_filter: FilterMode,
    /// Requested anisotropic filtering level (`None` or `Some(1)` = off).
    /// Adapters clamp it to what they support (and disable it when a filter
    /// mode is not linear).
    pub anisotropy: Option<u8>,
    pub address_u: AddressMode,
    pub address_v: AddressMode,
    pub address_w: AddressMode,
}

impl Default for SamplerDesc {
    fn default() -> Self {
        Self {
            label: "sampler".to_string(),
            mag_filter: FilterMode::Linear,
            min_filter: FilterMode::Linear,
            // Preserves the historical behaviour (wgpu default) for callers
            // that do not ask for mip filtering explicitly.
            mipmap_filter: FilterMode::Nearest,
            anisotropy: None,
            address_u: AddressMode::ClampToEdge,
            address_v: AddressMode::ClampToEdge,
            address_w: AddressMode::ClampToEdge,
        }
    }
}

/// One mip level passed to [`Device::create_texture_with_mips`].
#[derive(Clone, Copy, Debug)]
pub struct TextureMipData<'a> {
    /// Mip level (`0` = base image).
    pub level: u32,
    /// Dimensions of this level (halved per level from the base size).
    pub width: u32,
    pub height: u32,
    /// Tightly packed level payload (block rows for compressed formats).
    pub data: &'a [u8],
}

/// Pipeline stage of a shader entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderStage {
    Vertex,
    Fragment,
    Compute,
}

/// Entry point metadata of a shader module: name, stage and compute workgroup
/// size (`[1, 1, 1]` for vertex and fragment entry points).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderEntryPoint {
    pub name: String,
    pub stage: ShaderStage,
    pub workgroup_size: [u32; 3],
}

#[derive(Clone, Debug)]
pub enum ShaderSource {
    /// WGSL source text.
    Wgsl(String),
    /// Precompiled SPIR-V module (4-byte words, little endian on disk) with
    /// the entry point metadata it exports (name, stage, compute workgroup
    /// size). Backends that support raw SPIR-V input (Vulkan passthrough)
    /// feed it to the driver without re-parsing WGSL; other backends may
    /// reject it.
    SpirV {
        words: Vec<u32>,
        entry_points: Vec<ShaderEntryPoint>,
        /// Original preprocessed WGSL text, kept so a backend can retry once
        /// with it when the precompiled SPIR-V module or a pipeline built
        /// from it is rejected by the device.
        fallback_wgsl: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct ShaderDesc {
    /// Shader file name or stable label; included in error diagnostics.
    pub label: String,
    pub source: ShaderSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingType {
    UniformBuffer,
    StorageBufferReadOnly,
    StorageBufferReadWrite,
    StorageR32FloatWrite,
    Texture2D,
    /// `texture_2d<f32>` with an **unfilterable** float sample type (e.g.
    /// `R32Float`): bound for `textureLoad` only, no filtering sampler.
    Texture2DUnfilterable,
    /// Depth texture sampled as `texture_depth_2d` (`textureLoad` in WGSL;
    /// depth formats are not filterable, so no filtering sampler applies).
    Texture2DDepth,
    SamplerFiltering,
    SamplerNonFiltering,
}

#[derive(Clone, Debug)]
pub struct BindGroupLayoutEntry {
    pub binding: u32,
    pub visibility: ShaderStages,
    pub ty: BindingType,
}

#[derive(Clone, Debug)]
pub struct BindGroupLayoutDesc {
    pub label: String,
    pub entries: Vec<BindGroupLayoutEntry>,
}

#[derive(Clone, Debug)]
pub enum BindingResource {
    UniformBuffer {
        buffer: Buffer,
        offset: u64,
        size: u64,
    },
    /// Read-only storage buffer (`BindingType::StorageBufferReadOnly`).
    StorageBuffer {
        buffer: Buffer,
        offset: u64,
        size: u64,
    },
    Texture(TextureResource),
    TextureView(TextureView),
    Sampler(Sampler),
}

#[derive(Clone, Debug)]
pub struct BindGroupEntry {
    pub binding: u32,
    pub resource: BindingResource,
}

#[derive(Clone, Debug)]
pub struct BindGroupDesc {
    pub label: String,
    pub layout: BindGroupLayout,
    pub entries: Vec<BindGroupEntry>,
}

#[derive(Clone, Debug)]
pub struct VertexState {
    pub shader: Shader,
    pub entry_point: String,
    pub buffers: Vec<VertexBufferLayout>,
}

#[derive(Clone, Debug)]
pub struct FragmentState {
    pub shader: Shader,
    pub entry_point: String,
    pub targets: Vec<ColorTargetState>,
}

#[derive(Clone, Debug)]
pub struct PipelineDesc {
    pub label: String,
    pub layout: Vec<BindGroupLayout>,
    pub vertex: VertexState,
    pub fragment: Option<FragmentState>,
    pub primitive: PrimitiveDesc,
    pub depth: Option<DepthStencilDesc>,
}

// --- render pass -----------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub enum LoadOpColor {
    Load,
    Clear(Color),
}

#[derive(Clone, Copy, Debug)]
pub enum LoadOpDepth {
    Load,
    Clear(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreOp {
    Store,
    Discard,
}

#[derive(Clone, Copy, Debug)]
pub struct ColorAttachment<'a> {
    pub view: &'a TextureView,
    pub load: LoadOpColor,
    pub store: StoreOp,
}

#[derive(Clone, Copy, Debug)]
pub struct DepthAttachment<'a> {
    pub view: &'a TextureView,
    pub load: LoadOpDepth,
    pub store: StoreOp,
}

#[derive(Clone, Debug, Default)]
pub struct RenderPassDesc<'a> {
    pub label: &'a str,
    pub colors: Vec<ColorAttachment<'a>>,
    pub depth: Option<DepthAttachment<'a>>,
}

// --- readback --------------------------------------------------------------

/// Tightly packed texture pixels read back from the GPU (width * height * bpp).
#[derive(Clone, Debug)]
pub struct TextureData {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Command encoding & device
// ---------------------------------------------------------------------------

/// Commands finished on a worker thread, ready to be submitted by the owner of
/// the device/queue.
#[derive(Clone, Debug)]
pub struct FinishedCommands {
    inner: Opaque,
}

impl FinishedCommands {
    pub fn new<R: Resource>(resource: R) -> Self {
        Self {
            inner: Opaque::new(resource),
        }
    }

    pub fn backend<T: 'static>(&self) -> Option<&T> {
        self.inner.get::<T>()
    }
}

/// Commands recorded inside an active render pass.
pub trait RenderPassEncoder {
    fn set_pipeline(&mut self, pipeline: &RenderPipeline);
    fn set_bind_group(&mut self, index: u32, group: &BindGroup, dynamic_offsets: &[u32]);
    fn set_vertex_buffer(&mut self, slot: u32, buffer: &Buffer, offset: u64);
    fn set_index_buffer(&mut self, buffer: &Buffer, format: IndexFormat, offset: u64);
    fn set_viewport(&mut self, x: f32, y: f32, width: f32, height: f32);
    /// Restricts rasterization to the given pixel rectangle of the current
    /// render target (top-left origin; `width`/`height` describe the target
    /// bounds used for clamping). The default implementation is a no-op so
    /// existing adapters keep working; adapters that support scissor override
    /// it. Empty rectangles are ignored by implementations.
    fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let _ = (x, y, width, height);
    }
    fn draw_indexed_indirect(&mut self, _args: &Buffer, _offset: u64) -> Result<(), RhiError> {
        Err(RhiError::Unsupported("indexed indirect".into()))
    }
    fn draw(&mut self, vertices: Range<u32>, instances: Range<u32>);
    fn draw_indexed(&mut self, indices: Range<u32>, base_vertex: i32, instances: Range<u32>);
}

/// Recorded command list. `Send` so it can be recorded on a worker thread and
/// finished/submitted from the render thread.
pub trait CommandEncoder: Send {
    /// A complete compute pass. Each dispatch ends before subsequent commands
    /// consume the written storage as indirect arguments or sampled textures.
    fn dispatch(&mut self, _pipeline: &ComputePipeline, _groups: &[BindGroup],
                _workgroups: [u32; 3]) -> Result<(), RhiError> {
        Err(RhiError::Unsupported("compute".into()))
    }
    fn clear_buffer(&mut self, _buffer: &Buffer) -> Result<(), RhiError> {
        Err(RhiError::Unsupported("clear buffer".into()))
    }

    /// Opens a render pass and invokes `record` with the pass encoder.
    fn begin_render_pass(
        &mut self,
        desc: &RenderPassDesc<'_>,
        record: &mut dyn FnMut(&mut dyn RenderPassEncoder),
    );

    /// Closes the encoder and produces submit-ready commands.
    fn finish(self: Box<Self>) -> Result<FinishedCommands, RhiError>;

    /// Writes a GPU timestamp into slot `index` of `timers` at this point of
    /// the command stream. Only valid when the device reported
    /// [`Capabilities::gpu_timestamps`]; the default implementation is a no-op
    /// so encoders of adapters without timestamp support need no code.
    fn write_timestamp(&mut self, timers: &GpuTimers, index: u32) {
        let _ = (timers, index);
    }
}

/// Snapshot of the device allocator's GPU memory usage (`Device::allocator_report`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryReport {
    /// Sum of the bytes used by all live allocations.
    pub allocated_bytes: u64,
    /// Number of live allocations.
    pub allocation_count: u32,
    /// Number of reserved memory blocks (allocations are sub-allocated from them).
    pub block_count: u32,
    /// Bytes reserved in backing blocks, including unused space.
    pub reserved_bytes: Option<u64>,
    /// Driver / OS memory budget when the backend reports one.
    pub budget_bytes: Option<u64>,
}

/// Indexed opaque triangles in world space. Empty slices clear a dynamic layer.
pub type RayTriangles<'a> = (&'a [[f32; 3]], &'a [u32]);

/// The GPU device / queue pair. `Send + Sync`: resources may be created from
/// any thread and buffer uploads (`write_buffer`) are thread-safe.
pub trait Device: Send + Sync {
    /// Build a static opaque triangle scene once on world publication.
    /// Returns the fragment layout, scene binding and local ray budget in metres.
    fn ray_scene(&self, _positions: &[u8], _indices: &[u8], _energy: &[u8])
        -> Result<Option<(BindGroupLayout, BindGroup, u32)>, RhiError> { Ok(None) }

    /// Replace the scene's actor proxies before rendering. Column-major affine
    /// transforms of centred unit boxes, up to 16 per actor, nearest actors first.
    /// Empty clears all actors.
    fn update_ray_actors(&self, _scene: &BindGroup, _models: &[[f32; 16]]) {}

    /// Maximum primitives per dynamic layer (NPCs and moving objects).
    fn ray_triangle_limit(&self) -> usize { 0 }

    /// Publish all dynamic layers together, preserving the static level.
    fn update_ray_geometry(&self, scene: &BindGroup, models: &[[f32; 16]],
        _npc: RayTriangles<'_>, _objects: RayTriangles<'_>) {
        self.update_ray_actors(scene, models);
    }

    /// Non-zero first_instance in indexed indirect draws.
    fn indirect_first_instance(&self) -> bool { false }
    fn adapter_info(&self) -> AdapterInfo;
    fn capabilities(&self) -> Capabilities;

    fn create_buffer(&self, desc: &BufferDesc) -> Result<Buffer, RhiError>;
    fn write_buffer(&self, buffer: &Buffer, offset: u64, data: &[u8]);

    fn create_compute_pipeline(&self, _shader: &Shader, _entry: &str,
                               _layouts: &[BindGroupLayout]) -> Result<ComputePipeline, RhiError> {
        Err(RhiError::Unsupported("compute".into()))
    }
    fn mip_view(&self, _texture: &TextureResource, _level: u32) -> Result<TextureView, RhiError> {
        Err(RhiError::Unsupported("texture mip view".into()))
    }

    fn create_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError>;
    /// Creates a texture and uploads tightly packed `data` (row-major, bpp of
    /// the format; block rows for compressed formats). Requires `COPY_DST |
    /// TEXTURE_BINDING` in the descriptor. Only mip level 0 is uploaded.
    fn create_texture_with_data(
        &self,
        desc: &TextureDesc,
        data: &[u8],
    ) -> Result<TextureResource, RhiError>;
    /// Replaces full-width rows of an uncompressed, single-sample mip 0.
    fn write_texture_rows(
        &self,
        _texture: &TextureResource,
        _first_row: u32,
        _row_count: u32,
        _data: &[u8],
    ) -> Result<(), RhiError> {
        Err(RhiError::Unsupported("texture row upload".into()))
    }
    /// Creates a texture and uploads one slice per mip level (`level` 0 is the
    /// base image; block-compressed formats take tightly packed block rows).
    /// `desc.mip_levels` must cover every uploaded level. Levels without a
    /// slice stay zero-initialised.
    ///
    /// The default implementation delegates single-level uploads to
    /// [`Device::create_texture_with_data`]; adapters override it to upload
    /// full mip chains.
    fn create_texture_with_mips(
        &self,
        desc: &TextureDesc,
        mips: &[TextureMipData<'_>],
    ) -> Result<TextureResource, RhiError> {
        if desc.mip_levels > 1 || mips.len() > 1 {
            return Err(RhiError::Unsupported(
                "multi-mip texture upload is not supported by this adapter".to_string(),
            ));
        }
        match mips.first() {
            Some(m) => self.create_texture_with_data(desc, m.data),
            None => self.create_texture(desc),
        }
    }
    /// Startup-only upload hook. Adapters without support for partial
    /// writes retain the original atomic upload and account for it once.
    #[doc(hidden)]
    fn create_texture_with_mips_paced(
        &self,
        desc: &TextureDesc,
        mips: &[TextureMipData<'_>],
        _max_bytes: usize,
        charge: &mut dyn FnMut(usize) -> Result<(), RhiError>,
    ) -> Result<TextureResource, RhiError> {
        charge(mips.iter().map(|m| m.data.len()).sum())?;
        self.create_texture_with_mips(desc, mips)
    }

    fn create_sampler(&self, desc: &SamplerDesc) -> Result<Sampler, RhiError>;
    fn create_shader(&self, desc: &ShaderDesc) -> Result<Shader, RhiError>;
    fn create_bind_group_layout(
        &self,
        desc: &BindGroupLayoutDesc,
    ) -> Result<BindGroupLayout, RhiError>;
    fn create_bind_group(&self, desc: &BindGroupDesc) -> Result<BindGroup, RhiError>;
    fn create_pipeline(&self, desc: &PipelineDesc) -> Result<RenderPipeline, RhiError>;

    /// Starts recording a new command list (may be called from any thread).
    fn begin_encoder(&self, label: &str) -> Result<Box<dyn CommandEncoder>, RhiError>;
    /// Submits finished command lists in order (single submitter thread).
    fn submit(&self, commands: Vec<FinishedCommands>) -> Result<(), RhiError>;
    /// Advances GPU work; `wait = true` blocks until submitted work completes.
    fn poll(&self, wait: bool);

    /// Nonblocking marker for work submitted before this call, when supported.
    /// Readers use Acquire ordering after polling the device.
    fn submitted_work_done(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }

    /// GPU allocator usage snapshot; `None` when the backend cannot report it
    /// (the default). Cheap enough to poll from the statistics overlay a few
    /// times per second.
    fn allocator_report(&self) -> Option<MemoryReport> {
        None
    }

    /// Copies the whole texture to a staging buffer and returns tightly packed
    /// pixels. Requires `COPY_SRC` usage on the texture. Blocks until done.
    fn read_texture(&self, texture: &Texture) -> Result<TextureData, RhiError>;

    /// (Re)configures a surface swapchain for the given size.
    ///
    /// A zero width or height is a real zero-sized window (minimized /
    /// hidden): the swapchain keeps its previous configuration and no
    /// configure call is issued; the previous format is returned when known.
    ///
    /// The adapter is the single owner of surface recovery (`plan 88/S1`):
    /// one outdated reconfigure, one lost-surface recreate and bounded
    /// timeout/validation retries happen inside [`Device::acquire_frame`],
    /// never in the caller.
    fn configure_surface(
        &self,
        surface: &Surface,
        width: u32,
        height: u32,
        vsync: bool,
    ) -> Result<Format, RhiError>;
    /// Acquires the next swapchain frame.
    ///
    /// Error classes are distinct values: [`RhiError::SurfaceTimeout`]
    /// (transient, retry after a short deferral), [`RhiError::SurfaceOccluded`]
    /// (wait for a window event / rare poll), [`RhiError::SurfaceOutdated`]
    /// (one reconfigure was already spent), [`RhiError::SurfaceLost`] (the
    /// recreate attempt failed; diagnostic in the message),
    /// [`RhiError::SurfaceValidation`] (reproducible validation error with
    /// bounded retries).
    fn acquire_frame(&self, surface: &Surface) -> Result<SurfaceFrame, RhiError>;
    /// Presents an acquired frame (call after `submit`).
    fn present(&self, frame: SurfaceFrame) -> Result<(), RhiError>;

    // --- GPU timers ---------------------------------------------------------

    /// Creates a GPU timestamp timer set with `max_marks` slots.
    ///
    /// Returns `Ok(None)` when GPU timestamps are unavailable (see
    /// [`Capabilities::gpu_timestamps`]); callers must then skip all
    /// timestamp work. The returned handle is reusable every frame.
    fn create_gpu_timers(&self, max_marks: u32) -> Result<Option<GpuTimers>, RhiError> {
        let _ = max_marks;
        Ok(None)
    }

    /// Resolves the timestamps written during the frame that was just submitted
    /// into `timers` and starts an asynchronous read-back. Non-blocking. Call
    /// once per frame after `submit`, before the next frame writes timestamps
    /// again.
    ///
    /// Implementations use a fixed-size ring of read-back buffers, so the
    /// values harvested here belong to the frame resolved `LAG` frames earlier
    /// (the adapter reports `LAG` through this contract); a mapping that has
    /// not finished by the time its ring slot is reused is discarded rather
    /// than waited for.
    fn resolve_gpu_timers(&self, timers: &GpuTimers) -> Result<(), RhiError> {
        let _ = timers;
        Ok(())
    }

    /// Returns the GPU timestamps (milliseconds, see [`GpuTimingFrame`]) that
    /// became available since the last call: the marks of the frame resolved
    /// `LAG` frames before the most recent [`Device::resolve_gpu_timers`].
    ///
    /// Non-blocking. An empty `marks_ms` means no new frame completed yet;
    /// `None` entries are slots that were never written.
    fn poll_gpu_timers(&self, timers: &GpuTimers) -> Vec<Option<f64>> {
        let _ = timers;
        Vec::new()
    }

    /// Number of frames between [`Device::resolve_gpu_timers`] and the marks
    /// returned by [`Device::poll_gpu_timers`] (`0` when GPU timers are not
    /// supported).
    fn gpu_timer_lag(&self) -> u32 {
        3
    }

    /// Convenience wrapper around [`Device::poll_gpu_timers`].
    fn poll_gpu_frame(&self, timers: &GpuTimers) -> GpuTimingFrame {
        GpuTimingFrame {
            marks_ms: self.poll_gpu_timers(timers),
        }
    }

    // --- backend pipeline cache -----------------------------------------

    /// `true` when the backend/adapter can use a pipeline cache. Callers check
    /// this before reading a persisted blob from disk; a backend without
    /// support also rejects [`Device::set_pipeline_cache`].
    fn pipeline_cache_supported(&self) -> bool {
        false
    }

    /// Installs a backend pipeline cache (Vulkan `VkPipelineCache`)
    /// initialised from a previously persisted [`Device::pipeline_cache_data`]
    /// blob (`None` starts an empty cache). Returns `true` when the backend
    /// supports pipeline caches and accepted the blob.
    fn set_pipeline_cache(&self, _blob: Option<&[u8]>) -> bool {
        false
    }

    /// Serialises the current backend pipeline cache blob, if supported.
    fn pipeline_cache_data(&self) -> Option<Vec<u8>> {
        None
    }
}

/// Entry point of an RHI adapter.
pub trait RhiInstance: Send + Sync {
    /// Creates a presentation surface backed by the platform window.
    fn create_surface(&self, window: &SharedWindow) -> Result<Surface, RhiError>;
    /// Opens a device; `surface` selects an adapter compatible with it.
    fn open_device(
        &self,
        surface: Option<&Surface>,
        desc: &DeviceDesc,
    ) -> Result<Box<dyn Device>, RhiError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_uncompressed_helpers() {
        let f = Format::Rgba8Unorm;
        assert!(!f.is_block_compressed());
        assert_eq!(f.block_bytes(), None);
        assert_eq!(f.bytes_per_pixel(), 4);
        assert_eq!(f.rows(17), 17);
        assert_eq!(f.row_bytes(10), 40);
        assert_eq!(f.level_size(10, 20), 800);
        assert_eq!(Format::R8Unorm.level_size(3, 5), 15);
        assert_eq!(Format::Rgba16Float.row_bytes(2), 16);
        assert_eq!(Format::Depth16Unorm.level_size(4, 4), 32);
    }

    #[test]
    fn format_bc_helpers() {
        for f in [
            Format::Bc1RgbaUnorm,
            Format::Bc1RgbaUnormSrgb,
            Format::Bc2RgbaUnorm,
            Format::Bc2RgbaUnormSrgb,
            Format::Bc3RgbaUnorm,
            Format::Bc3RgbaUnormSrgb,
            Format::Bc4Unorm,
            Format::Bc5Unorm,
        ] {
            assert!(f.is_block_compressed(), "{f:?} must be block compressed");
            assert_eq!(f.bytes_per_pixel(), 0, "{f:?} has no per-pixel size");
        }
        assert_eq!(Format::Bc1RgbaUnorm.block_bytes(), Some(8));
        assert_eq!(Format::Bc4Unorm.block_bytes(), Some(8));
        assert_eq!(Format::Bc2RgbaUnorm.block_bytes(), Some(16));
        assert_eq!(Format::Bc3RgbaUnorm.block_bytes(), Some(16));
        assert_eq!(Format::Bc5Unorm.block_bytes(), Some(16));

        // 1024x1024 BC1: 256x256 blocks * 8 bytes = 512 KiB.
        let bc1 = Format::Bc1RgbaUnorm;
        assert_eq!(bc1.rows(1024), 256);
        assert_eq!(bc1.row_bytes(1024), 256 * 8);
        assert_eq!(bc1.level_size(1024, 1024), 512 * 1024);
        // Partial blocks round up: 10x6 -> 3x2 blocks.
        assert_eq!(bc1.rows(6), 2);
        assert_eq!(bc1.row_bytes(10), 3 * 8);
        assert_eq!(bc1.level_size(10, 6), 3 * 2 * 8);
        // 1x1 mip still occupies one full block.
        assert_eq!(bc1.level_size(1, 1), 8);
        assert_eq!(Format::Bc5Unorm.level_size(3, 3), 16);
        // Full BC1 chain of 8x8: 32 + 8 + 8 + 8 = 56 bytes.
        let mut total = 0u64;
        let (mut w, mut h) = (8u32, 8u32);
        for _ in 0..4 {
            total += bc1.level_size(w, h);
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        assert_eq!(total, 56);
    }

    #[test]
    fn sampler_desc_defaults() {
        let d = SamplerDesc::default();
        assert_eq!(d.mag_filter, FilterMode::Linear);
        assert_eq!(d.min_filter, FilterMode::Linear);
        assert_eq!(d.mipmap_filter, FilterMode::Nearest);
        assert_eq!(d.anisotropy, None);
        assert_eq!(d.address_u, AddressMode::ClampToEdge);
    }

    #[test]
    fn bc_texture_capability_gate() {
        let no_bc = Capabilities {
            bc_textures: false,
            ..Default::default()
        };
        let with_bc = Capabilities {
            bc_textures: true,
            ..Default::default()
        };
        let bc_formats = [
            Format::Bc1RgbaUnorm,
            Format::Bc1RgbaUnormSrgb,
            Format::Bc2RgbaUnorm,
            Format::Bc2RgbaUnormSrgb,
            Format::Bc3RgbaUnorm,
            Format::Bc3RgbaUnormSrgb,
            Format::Bc4Unorm,
            Format::Bc5Unorm,
        ];
        for f in bc_formats {
            assert!(!no_bc.supports_texture_format(f), "{f:?} must be gated");
            let err = no_bc.check_texture_format("bc-tex", f).unwrap_err();
            assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("bc-tex"), "{msg}");
            assert!(msg.contains("BC"), "{msg}");
            assert!(with_bc.supports_texture_format(f));
            assert!(with_bc.check_texture_format("bc-tex", f).is_ok());
            // The gate does not depend on the texture dimensions.
            for (w, h) in [(1u32, 1u32), (12, 20)] {
                assert!(f.level_size(w, h) > 0);
                assert!(no_bc.check_texture_format("bc-size", f).is_err());
            }
        }
        for f in [
            Format::Rgba8Unorm,
            Format::Rgba8UnormSrgb,
            Format::Rgba16Float,
            Format::R8Unorm,
            Format::Depth32Float,
        ] {
            assert!(no_bc.supports_texture_format(f), "{f:?} is uncompressed");
            assert!(no_bc.check_texture_format("plain", f).is_ok());
        }
    }

    #[test]
    fn memory_report_defaults_and_fields() {
        // `Device::allocator_report` default returns `None` (no report) and a
        // report carries the allocator totals; the budget is optional.
        let empty = MemoryReport::default();
        assert_eq!(empty.allocated_bytes, 0);
        assert_eq!(empty.allocation_count, 0);
        assert_eq!(empty.block_count, 0);
        assert_eq!(empty.budget_bytes, None);
        let r = MemoryReport {
            allocated_bytes: 64 * 1024 * 1024,
            allocation_count: 42,
            block_count: 3,
            reserved_bytes: Some(128 * 1024 * 1024),
            budget_bytes: Some(8 * 1024 * 1024 * 1024),
        };
        assert_eq!(r.allocated_bytes, 67_108_864);
        assert_eq!(r.allocation_count, 42);
        assert_eq!(r.block_count, 3);
        assert_eq!(r.budget_bytes, Some(8_589_934_592));
    }

    #[test]
    fn device_limits_are_checked_with_checked_arithmetic() {
        let caps = Capabilities {
            max_texture_dimension_2d: 8192,
            max_texture_array_layers: 4,
            max_buffer_size: 256 * 1024 * 1024,
            ..Default::default()
        };
        // Axis limit +/- 1 (plan 94 D2): 8192 passes, 8193 is a named error.
        assert!(caps.check_texture_size("edge", 8192, 64, 1, 1).is_ok());
        let err = caps.check_texture_size("over", 8193, 64, 1, 1).unwrap_err();
        assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("max_texture_dimension_2d = 8192"));
        assert!(caps.check_texture_size("over-h", 64, 8193, 1, 1).is_err());
        assert!(caps.check_texture_size("zero", 0, 64, 1, 1).is_err());
        // Layers and mip chain.
        assert!(caps.check_texture_size("l4", 64, 64, 4, 1).is_ok());
        assert!(caps.check_texture_size("l5", 64, 64, 5, 1).is_err());
        assert!(caps.check_texture_size("mips", 64, 64, 1, 7).is_ok());
        assert!(caps.check_texture_size("mips-over", 64, 64, 1, 8).is_err());
        // A stub device without reported limits skips the checks.
        let stub = Capabilities::default();
        assert!(stub.check_texture_size("unbounded", 100_000, 100_000, 1, 1).is_ok());
        // Staging copy: row pitch aligned to 256, product checked against
        // max_buffer_size. 8192x4320 Rgba16Float = 65536 * 4320 = 283 115 520.
        let edge = caps
            .check_copy_staging("edge", 8192, 64, Format::Rgba16Float)
            .unwrap();
        assert_eq!(edge, 65_536 * 64);
        let err = caps
            .check_copy_staging("big", 8192, 4320, Format::Rgba16Float)
            .unwrap_err();
        assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("max_buffer_size"));
        // Overflowing products are refused, never wrapped.
        assert!(Format::Rgba16Float.checked_row_bytes(u32::MAX).is_some());
        assert!(Format::Rgba16Float
            .checked_level_size(1, 1)
            .is_some());
        assert!(caps.checked_copy_staging("ovf", u64::MAX, 2).is_err());
    }
}
