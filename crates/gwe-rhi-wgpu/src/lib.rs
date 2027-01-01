//! `gwe-rhi-wgpu` — RHI adapter built on `wgpu` 31.
//!
//! Implements the `gwe-rhi` contract (instance/device/encoder/resources/
//! surface/readback). All `wgpu` types are private to this crate and stored
//! inside the opaque resource handles defined by the contract.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gwe_platform::SharedWindow;
use gwe_rhi as rhi;
use rhi::{
    AdapterInfo, BindGroupDesc, BindGroupLayout, BindGroupLayoutDesc, Buffer, BufferDesc,
    BufferUsage, Capabilities, ColorAttachment, ColorTargetState, CommandEncoder, DepthAttachment,
    DepthStencilDesc, Device, DeviceDesc, FinishedCommands, IndexFormat, LoadOpColor, LoadOpDepth,
    PipelineDesc, RenderPassDesc, RenderPassEncoder, RenderPipeline, RhiError, RhiInstance, Sampler,
    SamplerDesc, Shader, ShaderDesc, ShaderEntryPoint, ShaderErrorStage, ShaderSource, ShaderStages,
    StoreOp, Surface, SurfaceFrame, Texture, TextureData, TextureDesc, TextureMipData,
    TextureResource, TextureUsage, TextureView,
};

mod backend;
mod ray_query;
mod ray_scene;
mod deferred_writes;
#[cfg(test)]
mod indirect_test;
mod surface_recovery;
pub use backend::RenderBackend;

/// Default for r_rt_profile before applying archive and command-line overrides.
pub fn default_rt_profile() -> u32 {
    ray_query::Profile::requested() as u32
}

use deferred_writes::DeferredWrites;
use surface_recovery::{
    AcquireOutcome, ConfigurePlan, Fault, Recovery, SurfaceRecovery,
};

#[cfg(feature = "tracy")]
mod tracy_gpu;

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
        rhi::Format::R32Float => wgpu::TextureFormat::R32Float,
        rhi::Format::Depth16Unorm => wgpu::TextureFormat::Depth16Unorm,
        rhi::Format::Depth24Plus => wgpu::TextureFormat::Depth24Plus,
        rhi::Format::Depth32Float => wgpu::TextureFormat::Depth32Float,
        rhi::Format::Bc1RgbaUnorm => wgpu::TextureFormat::Bc1RgbaUnorm,
        rhi::Format::Bc1RgbaUnormSrgb => wgpu::TextureFormat::Bc1RgbaUnormSrgb,
        rhi::Format::Bc2RgbaUnorm => wgpu::TextureFormat::Bc2RgbaUnorm,
        rhi::Format::Bc2RgbaUnormSrgb => wgpu::TextureFormat::Bc2RgbaUnormSrgb,
        rhi::Format::Bc3RgbaUnorm => wgpu::TextureFormat::Bc3RgbaUnorm,
        rhi::Format::Bc3RgbaUnormSrgb => wgpu::TextureFormat::Bc3RgbaUnormSrgb,
        rhi::Format::Bc4Unorm => wgpu::TextureFormat::Bc4RUnorm,
        rhi::Format::Bc5Unorm => wgpu::TextureFormat::Bc5RgUnorm,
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
        wgpu::TextureFormat::R32Float => rhi::Format::R32Float,
        wgpu::TextureFormat::Depth16Unorm => rhi::Format::Depth16Unorm,
        wgpu::TextureFormat::Depth24Plus => rhi::Format::Depth24Plus,
        wgpu::TextureFormat::Depth32Float => rhi::Format::Depth32Float,
        wgpu::TextureFormat::Bc1RgbaUnorm => rhi::Format::Bc1RgbaUnorm,
        wgpu::TextureFormat::Bc1RgbaUnormSrgb => rhi::Format::Bc1RgbaUnormSrgb,
        wgpu::TextureFormat::Bc2RgbaUnorm => rhi::Format::Bc2RgbaUnorm,
        wgpu::TextureFormat::Bc2RgbaUnormSrgb => rhi::Format::Bc2RgbaUnormSrgb,
        wgpu::TextureFormat::Bc3RgbaUnorm => rhi::Format::Bc3RgbaUnorm,
        wgpu::TextureFormat::Bc3RgbaUnormSrgb => rhi::Format::Bc3RgbaUnormSrgb,
        wgpu::TextureFormat::Bc4RUnorm => rhi::Format::Bc4Unorm,
        wgpu::TextureFormat::Bc5RgUnorm => rhi::Format::Bc5Unorm,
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
    if u.contains(BufferUsage::INDIRECT) {
        out |= wgpu::BufferUsages::INDIRECT;
    }
    if u.contains(BufferUsage::STORAGE) {
        out |= wgpu::BufferUsages::STORAGE;
    }
    out
}

fn to_wgpu_texture_usage(u: TextureUsage) -> wgpu::TextureUsages {
    let mut out = wgpu::TextureUsages::empty();
    if u.contains(TextureUsage::STORAGE_BINDING) {
        out |= wgpu::TextureUsages::STORAGE_BINDING;
    }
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

fn to_wgpu_mipmap_filter(f: rhi::FilterMode) -> wgpu::MipmapFilterMode {
    match f {
        rhi::FilterMode::Nearest => wgpu::MipmapFilterMode::Nearest,
        rhi::FilterMode::Linear => wgpu::MipmapFilterMode::Linear,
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
    if (s.0 & ShaderStages::COMPUTE.0) != 0 {
        out |= wgpu::ShaderStages::COMPUTE;
    }
    if (s.0 & ShaderStages::VERTEX.0) != 0 {
        out |= wgpu::ShaderStages::VERTEX;
    }
    if (s.0 & ShaderStages::FRAGMENT.0) != 0 {
        out |= wgpu::ShaderStages::FRAGMENT;
    }
    out
}
// ---------------------------------------------------------------------------
// Adapter-private resource payloads
// ---------------------------------------------------------------------------

/// Buffer payload: the wgpu buffer, its per-device id and a handle to the
/// device's deferred write store (`plan 88/S2`). Staged bytes die with the
/// last handle to the buffer.
struct WgpuBuffer {
    buffer: wgpu::Buffer,
    id: u64,
    writes: Arc<Mutex<DeferredWrites<wgpu::Buffer>>>,
}

impl Drop for WgpuBuffer {
    fn drop(&mut self) {
        let mut writes = self
            .writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writes.remove_buffer(self.id);
    }
}
struct WgpuTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    format: rhi::Format,
    width: u32,
    height: u32,
}
/// GPU texture view payload. `wgpu::TextureView` is already a refcounted
/// handle (cheap `Clone`), so no extra `Arc` wrapper is needed per view (the
/// swapchain acquire path creates one view per frame).
struct WgpuView(wgpu::TextureView);
struct WgpuSampler(wgpu::Sampler);
/// Runs `f` inside a validation error scope so wgpu validation failures come
/// back as values instead of reaching wgpu's panicking default error handler.
fn guarded_validation<T>(device: &wgpu::Device, f: impl FnOnce() -> T) -> Result<T, String> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let value = f();
    match pollster::block_on(scope.pop()) {
        Some(e) => Err(e.to_string()),
        None => Ok(value),
    }
}

/// Outcome of a one-shot source fallback. The primary source (precompiled
/// SPIR-V) is tried once; on failure the original WGSL is tried exactly once
/// when available. There is no second retry and no recursion.
#[derive(Debug, PartialEq, Eq)]
enum FallbackOutcome<T, E> {
    /// Primary attempt succeeded (no retry ran).
    Primary(T),
    /// Primary failed, the single WGSL retry succeeded.
    RetriedOk { value: T, primary_error: E },
    /// Primary failed and no WGSL source was available.
    PrimaryFailed { primary_error: E },
    /// Primary and the single WGSL retry both failed.
    RetryFailed { primary_error: E, retry_error: E },
}

fn try_with_wgsl_fallback<T, E>(
    fallback_wgsl: Option<&str>,
    primary: impl FnOnce() -> Result<T, E>,
    retry_wgsl: impl FnOnce(&str) -> Result<T, E>,
) -> FallbackOutcome<T, E> {
    match primary() {
        Ok(value) => FallbackOutcome::Primary(value),
        Err(primary_error) => match fallback_wgsl {
            Some(wgsl) => match retry_wgsl(wgsl) {
                Ok(value) => FallbackOutcome::RetriedOk {
                    value,
                    primary_error,
                },
                Err(retry_error) => FallbackOutcome::RetryFailed {
                    primary_error,
                    retry_error,
                },
            },
            None => FallbackOutcome::PrimaryFailed { primary_error },
        },
    }
}

/// Shader handle payload: the active module plus the optional WGSL fallback
/// used for one retry when the device rejects the SPIR-V module or a
/// pipeline built from it.
struct WgpuShader {
    module: wgpu::ShaderModule,
    /// Original WGSL text when `module` came from precompiled SPIR-V.
    fallback_wgsl: Option<String>,
    /// WGSL module built lazily for the pipeline retry (cached per handle).
    retry_module: OnceLock<wgpu::ShaderModule>,
}

impl WgpuShader {
    fn new(module: wgpu::ShaderModule, fallback_wgsl: Option<String>) -> Self {
        Self {
            module,
            fallback_wgsl,
            retry_module: OnceLock::new(),
        }
    }

    /// WGSL module for the one-shot pipeline retry, created on first use.
    /// `None` when the shader has no WGSL fallback; `Some(Err)` when the
    /// WGSL module itself fails validation.
    fn wgsl_retry_module(
        &self,
        device: &wgpu::Device,
        label: &str,
    ) -> Option<Result<&wgpu::ShaderModule, String>> {
        let code = self.fallback_wgsl.as_deref()?;
        if let Some(module) = self.retry_module.get() {
            return Some(Ok(module));
        }
        let created = guarded_validation(device, || {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(code)),
            })
        });
        Some(match created {
            Ok(module) => Ok(self.retry_module.get_or_init(|| module)),
            Err(e) => Err(e),
        })
    }
}
struct WgpuBindGroupLayout(wgpu::BindGroupLayout);
struct WgpuBindGroup(wgpu::BindGroup, Option<Box<Mutex<ray_scene::Actors>>>);
struct WgpuPipeline(wgpu::RenderPipeline);
struct WgpuFinishedCommands {
    buffer: Mutex<Option<wgpu::CommandBuffer>>,
    #[cfg(feature = "tracy")]
    bounds: tracy_gpu::Bounds,
}

// ---------------------------------------------------------------------------
// GPU timestamp timers (wgpu query set + ring of read-back buffers)
// ---------------------------------------------------------------------------

/// Number of read-back slots: frame N writes marks, resolves them into slot
/// `N % RING`, and reads the mapping of the slot that is about to be reused
/// (`RING` frames earlier). The ring is deliberately deep: the GPU may be
/// several frames behind the CPU when the frame loop is uncapped, and the
/// harvest must never block the render thread. Report `RING` through
/// `Device::gpu_timer_lag` so callers can pair the marks with the frame.
const TIMER_RING: usize = 16;

#[derive(Debug, Default)]
struct MapState {
    /// `map_async` callback has run.
    done: bool,
    /// `map_async` succeeded (`false` = mapping error).
    ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    /// Buffer is unmapped and free for the next resolve.
    Free,
    /// `map_async` was requested, the callback has not run yet.
    Mapped,
}

struct TimerSlot {
    /// `QUERY_RESOLVE | COPY_SRC` destination of `resolve_query_set`.
    resolve_buf: wgpu::Buffer,
    /// `MAP_READ | COPY_DST` buffer copied from `resolve_buf` and mapped.
    map_buf: wgpu::Buffer,
    state: SlotState,
    map_state: Arc<Mutex<MapState>>,
}

struct TimersState {
    ring: Vec<TimerSlot>,
    /// Ring slot used by the next `resolve_gpu_timers`.
    next: usize,
    /// Marks harvested by the most recent resolve, handed out once by
    /// `poll_gpu_timers` (empty when that frame's mapping was not ready).
    pending: Vec<Option<f64>>,
}

struct WgpuGpuTimers {
    #[cfg(feature = "tracy")]
    track: Option<Arc<tracy_gpu::Track>>,
    query_set: wgpu::QuerySet,
    max_marks: u32,
    /// Nanoseconds per timestamp tick (`Queue::get_timestamp_period`).
    period_ns: f32,
    state: Mutex<TimersState>,
}

#[derive(Clone)]
struct SurfaceState {
    #[allow(dead_code)]
    config: wgpu::SurfaceConfiguration,
    format: rhi::Format,
    width: u32,
    height: u32,
    vsync: bool,
}

/// Current swapchain slot of one surface.
#[derive(Default)]
struct SurfaceSlot {
    current: Option<SurfaceState>,
    /// Last configure request was zero-sized (hidden window): the swapchain
    /// keeps its previous configuration (`plan 88/S1`).
    zero_sized: bool,
}

struct WgpuSurface {
    /// Recreated on `Lost` (wgpu needs a fresh surface from the instance).
    surface: Mutex<wgpu::Surface<'static>>,
    instance: Arc<wgpu::Instance>,
    window: SharedWindow,
    slot: Mutex<SurfaceSlot>,
    /// Single recovery owner state: bounded reconfigure / recreate / retries.
    recovery: Mutex<SurfaceRecovery>,
}

struct WgpuSurfaceFrame {
    texture: Mutex<Option<wgpu::SurfaceTexture>>,
}

// ---------------------------------------------------------------------------
// Instance
// ---------------------------------------------------------------------------

/// `wgpu`-backed RHI instance.
pub struct WgpuInstance {
    instance: Arc<wgpu::Instance>,
    backend: RenderBackend,
}

impl WgpuInstance {
    pub fn new() -> Result<Self, RhiError> {
        Self::with_backend(RenderBackend::Auto)
    }

    /// Restrict discovery before creating either a surface or a device.
    pub fn with_backend(backend: RenderBackend) -> Result<Self, RhiError> {
        let desc = backend.descriptor().map_err(RhiError::Unsupported)?;
        log::info!("requested graphics backend: {}", backend.as_str());
        Ok(Self {
            instance: Arc::new(wgpu::Instance::new(desc)),
            backend,
        })
    }

    fn init_error(&self, step: &str, error: impl std::fmt::Display) -> RhiError {
        match self.backend {
            RenderBackend::Auto => err(step, error),
            backend => RhiError::Backend(format!(
                "{step} failed with r_backend={}: {error} (try --backend auto)",
                backend.as_str()
            )),
        }
    }
}

impl RhiInstance for WgpuInstance {
    fn create_surface(&self, window: &SharedWindow) -> Result<Surface, RhiError> {
        let surface = self
            .instance
            .create_surface(window.clone())
            .map_err(|e| self.init_error("create_surface", e))?;
        Ok(Surface::new(WgpuSurface {
            surface: Mutex::new(surface),
            instance: self.instance.clone(),
            window: window.clone(),
            slot: Mutex::new(SurfaceSlot::default()),
            recovery: Mutex::new(SurfaceRecovery::new()),
        }))
    }

    fn open_device(
        &self,
        surface: Option<&Surface>,
        desc: &DeviceDesc,
    ) -> Result<Box<dyn Device>, RhiError> {
        ray_query::Profile::resolve(desc.rt_profile, ray_query::Profile::requested)
            .open(|profile| self.open_with_profile(surface, desc, profile))
    }
}

impl WgpuInstance {
    fn open_with_profile(
        &self,
        surface: Option<&Surface>,
        desc: &DeviceDesc,
        profile: ray_query::Profile,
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
        let surface_guard = wsurf.map(|s| s.surface.lock().unwrap());
        let adapter = pollster::block_on(
            self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: power,
                force_fallback_adapter: false,
                compatible_surface: surface_guard.as_deref(),
                apply_limit_buckets: false,
            }),
        )
        .map_err(|e| self.init_error("request_adapter", e))?;
        drop(surface_guard);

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
        // GPU pass timings need timestamps written from a command encoder
        // (outside render passes). Request them only when the adapter has them.
        let mut required_features = features & wgpu::Features::INDIRECT_FIRST_INSTANCE;
        let gpu_timestamps = features.contains(wgpu::Features::TIMESTAMP_QUERY)
            && features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
        if gpu_timestamps {
            required_features |=
                wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        }
        // Block-compressed (BC1..BC5) material textures need this feature.
        let bc_textures = features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
        if bc_textures {
            required_features |= wgpu::Features::TEXTURE_COMPRESSION_BC;
        }
        // Raw SPIR-V input (shader compilation cache): passthrough shaders
        // hand precompiled SPIR-V straight to Vulkan; pipeline caches persist
        // the compiled PSOs across runs.
        // DX12 advertises passthrough for HLSL/DXIL. Our cache holds SPIR-V.
        let passthrough_shaders = info.backend == wgpu::Backend::Vulkan
            && features.contains(wgpu::Features::PASSTHROUGH_SHADERS);
        if passthrough_shaders {
            required_features |= wgpu::Features::PASSTHROUGH_SHADERS;
        }
        let pipeline_cache_supported = features.contains(wgpu::Features::PIPELINE_CACHE);
        if pipeline_cache_supported {
            required_features |= wgpu::Features::PIPELINE_CACHE;
        }
        let mut request = wgpu::DeviceDescriptor {
            label: Some(desc.label.as_str()),
            required_features,
            required_limits,
            ..Default::default()
        };
        match profile.supported(info.backend, features, &limits) {
            Ok(true) => {
                request.required_features |= wgpu::Features::EXPERIMENTAL_RAY_QUERY;
                request.required_limits = request.required_limits
                    .using_acceleration_structure_values(limits.clone());
                // SAFETY: explicit opt-in to wgpu 31's experimental API, which may
                // contain UB even in safe calls. Report any such bugs upstream.
                request.experimental_features = unsafe { wgpu::ExperimentalFeatures::enabled() };
            }
            Ok(false) => {}
            Err(reason) => eprintln!("RT profile {profile:?} unavailable ({reason}), using off"),
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&request))
            .map_err(|e| self.init_error("request_device", e))?;

        // Real device limits, not the adapter's ideal numbers: `device.limits()`
        // returns the limits the device was actually created with (plan 94 D2).
        let device_limits = device.limits();
        let rt = device.features().contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
        if rt {
            eprintln!("RT profile {profile:?}: Vulkan ray queries enabled on device");
        }
        let parallel = matches!(
            info.backend,
            wgpu::Backend::Dx12 | wgpu::Backend::Vulkan | wgpu::Backend::Metal
        );
        let downlevel = adapter.get_downlevel_capabilities().flags;
        let supports = |format, usages| {
            adapter.get_texture_format_features(format).allowed_usages.contains(usages)
        };
        let caps = Capabilities {
            parallel_encoding: parallel,
            multi_view: true,
            rt,
            fragment_history: downlevel.contains(
                wgpu::DownlevelFlags::FRAGMENT_WRITABLE_STORAGE | wgpu::DownlevelFlags::FRAGMENT_STORAGE,
            )
                && device_limits.max_storage_buffers_per_shader_stage >= 2,
            mesh_shaders: features.contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER),
            bindless: features.contains(wgpu::Features::BUFFER_BINDING_ARRAY)
                && features.contains(wgpu::Features::TEXTURE_BINDING_ARRAY),
            compute_shaders: downlevel.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS),
            indirect: downlevel.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION),
            sampled_depth: supports(wgpu::TextureFormat::Depth32Float,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT),
            storage_r32float: supports(wgpu::TextureFormat::R32Float,
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING),
            max_dispatch: device_limits.max_compute_workgroups_per_dimension,
            max_workgroup_invocations: device_limits.max_compute_invocations_per_workgroup,
            max_storage_binding: device_limits.max_storage_buffer_binding_size as u64,
            max_bind_groups: device_limits.max_bind_groups,
            timestamp_queries: features.contains(wgpu::Features::TIMESTAMP_QUERY),
            gpu_timestamps,
            max_color_attachments: device_limits.max_color_attachments,
            bc_textures,
            max_texture_dimension_2d: device_limits.max_texture_dimension_2d,
            max_texture_array_layers: device_limits.max_texture_array_layers,
            max_buffer_size: device_limits.max_buffer_size,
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
        let lost = Arc::new(std::sync::OnceLock::new());
        let signal = Arc::clone(&lost);
        device.set_device_lost_callback(move |reason, message| {
            let _ = signal.set(format!("{reason:?}: {message}"));
        });
        Ok(Box::new(WgpuDevice {
            rt_profile: if rt { profile } else { ray_query::Profile::Off },
            lost,
            device,
            queue,
            adapter,
            info: adapter_info,
            caps,
            passthrough_shaders,
            pipeline_cache_supported,
            pipeline_cache: std::sync::Mutex::new(None),
            writes: Arc::new(Mutex::new(DeferredWrites::new())),
            next_buffer_id: AtomicU64::new(1),
        }))
    }
}
// ---------------------------------------------------------------------------
// Device
// ---------------------------------------------------------------------------

fn check_device(lost: &std::sync::OnceLock<String>) -> Result<(), RhiError> {
    match lost.get() {
        Some(reason) => Err(RhiError::Backend(format!("GPU device lost: {reason}"))),
        None => Ok(()),
    }
}

struct WgpuDevice {
    rt_profile: ray_query::Profile,
    lost: Arc<std::sync::OnceLock<String>>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::Adapter,
    info: AdapterInfo,
    caps: Capabilities,
    passthrough_shaders: bool,
    pipeline_cache_supported: bool,
    pipeline_cache: std::sync::Mutex<Option<wgpu::PipelineCache>>,
    /// `write_buffer` calls staged on the CPU until the next submit
    /// (`plan 88/S2`): nothing reaches the GPU queue before the frame was
    /// acquired and its command lists are submitted.
    writes: Arc<Mutex<DeferredWrites<wgpu::Buffer>>>,
    next_buffer_id: AtomicU64,
}

fn poll_device(device: &wgpu::Device, wait: bool) {
    let _z = if wait {
        gwe_profiler::tracy_zone!("rhi/poll_wait")
    } else {
        gwe_profiler::tracy_zone!("rhi/poll")
    };
    let poll_type = if wait {
        wgpu::PollType::wait_indefinitely()
    } else {
        wgpu::PollType::Poll
    };
    if let Err(e) = device.poll(poll_type) {
        log::warn!("wgpu poll failed: {e:?}");
    }
}

/// Validates a texture descriptor against the real device capabilities before
/// any backend resource is created: block-compressed formats without BC
/// support, zero / over-limit dimensions (`max_texture_dimension_2d`), layers
/// and the mip chain (`plan 94 D2`). A descriptor over the device limits is a
/// named error, never a backend validation panic in `create_texture`.
fn validate_texture_desc(caps: &Capabilities, desc: &TextureDesc) -> Result<(), RhiError> {
    caps.check_texture_desc(desc)
}

impl WgpuDevice {
    /// Backend/adapter-aware shader error (stage, file name, backend, adapter).
    fn shader_error(
        &self,
        stage: ShaderErrorStage,
        label: &str,
        detail: impl std::fmt::Display,
    ) -> RhiError {
        RhiError::shader(stage, label, &self.info, detail)
    }

    /// Creates a WGSL shader module under a validation error scope.
    fn create_wgsl_module(&self, label: &str, code: &str) -> Result<wgpu::ShaderModule, String> {
        guarded_validation(&self.device, || {
            self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(code)),
            })
        })
    }

    /// Creates a shader module from precompiled SPIR-V words (raw passthrough
    /// on Vulkan, naga's SPIR-V front-end elsewhere) under a validation error
    /// scope. Entry point names and compute workgroup sizes come from the
    /// shader metadata, never from hard-coded defaults.
    fn create_spirv_module(
        &self,
        label: &str,
        words: &[u32],
        entry_points: &[ShaderEntryPoint],
    ) -> Result<wgpu::ShaderModule, String> {
        if self.passthrough_shaders {
            let eps: Vec<wgpu::PassthroughShaderEntryPoint<'_>> = entry_points
                .iter()
                .map(|ep| wgpu::PassthroughShaderEntryPoint {
                    name: std::borrow::Cow::Borrowed(ep.name.as_str()),
                    workgroup_size: (
                        ep.workgroup_size[0],
                        ep.workgroup_size[1],
                        ep.workgroup_size[2],
                    ),
                })
                .collect();
            let descriptor = wgpu::ShaderModuleDescriptorPassthrough {
                label: Some(label),
                entry_points: std::borrow::Cow::Owned(eps),
                spirv: Some(std::borrow::Cow::Borrowed(words)),
                ..Default::default()
            };
            guarded_validation(&self.device, || unsafe {
                self.device.create_shader_module_passthrough(descriptor)
            })
        } else {
            // Backends without PASSTHROUGH_SHADERS: wgpu still accepts SPIR-V
            // input under the `spirv` feature (translated through naga).
            guarded_validation(&self.device, || {
                self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(label),
                    source: wgpu::ShaderSource::SpirV(std::borrow::Cow::Borrowed(words)),
                })
            })
        }
    }

    fn make_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
        let _z = gwe_profiler::zone!("rhi/create_texture");
        validate_texture_desc(&self.caps, desc)?;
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
        // `wgpu::TextureView` is a cheap refcounted handle: cloned into the
        // texture payload and the public view handle without an extra `Arc`.
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let handle = Texture::new(WgpuTexture {
            texture,
            view: view.clone(),
            format: desc.format,
            width: desc.width,
            height: desc.height,
        });
        let view_handle = TextureView::new(WgpuView(view));
        Ok(TextureResource::from_desc(handle, view_handle, desc))
    }
}

impl WgpuDevice {
    /// Publishes every `write_buffer` staged since the last submit to the GPU
    /// queue (`plan 88/S2`). Called right before each `queue.submit`, so no
    /// upload is staged for a frame whose acquire failed.
    fn flush_buffer_writes(&self) {
        let mut pending = self
            .writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending.pending_bytes() == 0 {
            return;
        }
        let queue = &self.queue;
        pending.flush_into(|buffer, offset, data| queue.write_buffer(&buffer, offset, data));
    }

    /// Recreates the swapchain surface from the original window (`Lost`).
    fn recreate_surface(&self, wsurf: &WgpuSurface) -> Result<(), RhiError> {
        let fresh = wsurf
            .instance
            .create_surface(wsurf.window.clone())
            .map_err(|e| RhiError::Backend(format!("create_surface (recreate): {e}")))?;
        *wsurf.surface.lock().unwrap() = fresh;
        Ok(())
    }

    /// Configures the swapchain and stores the new state.
    fn configure_swapchain(
        &self,
        wsurf: &WgpuSurface,
        width: u32,
        height: u32,
        vsync: bool,
    ) -> Result<rhi::Format, RhiError> {
        let width = width.max(1);
        let height = height.max(1);
        let surface = wsurf.surface.lock().unwrap();
        let caps = surface.get_capabilities(&self.adapter);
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
        let mut config = surface
            .get_default_config(&self.adapter, width, height)
            .ok_or_else(|| RhiError::Unsupported("surface not supported by adapter".into()))?;
        config.format = pick;
        // Explicit `Fifo`, never `AutoVsync`: the automatic vsync mode
        // resolves to the first supported fallback (FifoRelaxed on Vulkan),
        // which lets the driver present uncapped / tear instead of pacing to
        // the display refresh. `Fifo` is always supported and guarantees one
        // frame per vblank (also the default with `r_vsync 1` / `--vsync`).
        config.present_mode = if vsync {
            wgpu::PresentMode::Fifo
        } else {
            wgpu::PresentMode::AutoNoVsync
        };
        config.usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        config.desired_maximum_frame_latency = 2;
        surface.configure(&self.device, &config);
        *wsurf.slot.lock().unwrap() = SurfaceSlot {
            current: Some(SurfaceState {
                config,
                format,
                width,
                height,
                vsync,
            }),
            zero_sized: false,
        };
        Ok(format)
    }
}

impl Device for WgpuDevice {
    fn update_ray_actors(&self, scene: &rhi::BindGroup, models: &[[f32; 16]]) {
        self.update_ray_geometry(scene, models, (&[], &[]), (&[], &[]));
    }

    fn ray_triangle_limit(&self) -> usize {
        let limits = self.device.limits();
        if limits.max_tlas_instance_count < 4 { return 0; }
        65536.min(limits.max_blas_primitive_count as usize)
            .min((limits.max_buffer_size / 36) as usize)
    }

    fn update_ray_geometry(&self, scene: &rhi::BindGroup, models: &[[f32; 16]],
        npc: rhi::RayTriangles<'_>, objects: rhi::RayTriangles<'_>) {
        if let Some(state) = scene.backend::<WgpuBindGroup>().and_then(|bg| bg.1.as_ref()) {
            state.lock().unwrap().update(self, models, [npc, objects]);
        }
    }

    fn ray_scene(&self, positions: &[u8], indices: &[u8], energy: &[u8])
        -> Result<Option<(BindGroupLayout, rhi::BindGroup, u32)>, RhiError> {
        self.build_scene(positions, indices, energy)
    }

    fn adapter_info(&self) -> AdapterInfo {
        self.info.clone()
    }

    fn indirect_first_instance(&self) -> bool {
        self.device.features().contains(wgpu::Features::INDIRECT_FIRST_INSTANCE)
    }
    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }

    fn create_buffer(&self, desc: &BufferDesc) -> Result<Buffer, RhiError> {
        check_device(&self.lost)?;
        let _z = gwe_profiler::zone!("rhi/create_buffer");
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(desc.label.as_str()),
            size: desc.size,
            usage: to_wgpu_buffer_usage(desc.usage),
            mapped_at_creation: desc.mapped_at_creation,
        });
        let id = self.next_buffer_id.fetch_add(1, Ordering::Relaxed);
        Ok(Buffer::new(WgpuBuffer {
            buffer,
            id,
            writes: self.writes.clone(),
        }))
    }

    fn write_buffer(&self, buffer: &Buffer, offset: u64, data: &[u8]) {
        let b = buffer
            .backend::<WgpuBuffer>()
            .expect("buffer from another adapter");
        let mut writes = self
            .writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writes.stage(b.id, b.buffer.clone(), offset, data);
    }

    fn create_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
        check_device(&self.lost)?;
        self.make_texture(desc)
    }

    fn create_texture_with_data(
        &self,
        desc: &TextureDesc,
        data: &[u8],
    ) -> Result<TextureResource, RhiError> {
        check_device(&self.lost)?;
        let expected = desc.format.level_size(desc.width, desc.height) as usize;
        if data.len() < expected {
            return Err(RhiError::Backend(format!(
                "texture data too small: {} < {}",
                data.len(),
                expected
            )));
        }
        let mip = TextureMipData {
            level: 0,
            width: desc.width,
            height: desc.height,
            data: &data[..expected],
        };
        self.create_texture_with_mips(desc, &[mip])
    }

    fn create_texture_with_mips(
        &self,
        desc: &TextureDesc,
        mips: &[TextureMipData<'_>],
    ) -> Result<TextureResource, RhiError> {
        check_device(&self.lost)?;
        self.create_texture_with_mips_paced(desc, mips, usize::MAX, &mut |_| Ok(()))
    }

    fn create_texture_with_mips_paced(
        &self,
        desc: &TextureDesc,
        mips: &[TextureMipData<'_>],
        max_bytes: usize,
        charge: &mut dyn FnMut(usize) -> Result<(), RhiError>,
    ) -> Result<TextureResource, RhiError> {
        check_device(&self.lost)?;
        let handle = self.make_texture(desc)?;
        let wt = handle
            .texture()
            .backend::<WgpuTexture>()
            .expect("texture from another adapter");
        let compressed = desc.format.is_block_compressed();
        let block_bytes = desc.format.block_bytes().unwrap_or(0);
        for m in mips {
            if m.level >= u32::BITS {
                return Err(RhiError::Backend(format!("mip index {} out of range", m.level)));
            }
            let exp_w = (desc.width >> m.level).max(1);
            let exp_h = (desc.height >> m.level).max(1);
            if m.level >= desc.mip_levels.max(1) || m.width != exp_w || m.height != exp_h {
                return Err(RhiError::Backend(format!(
                    "mip {} of {}x{} has size {}x{} (expected {}x{} at level {})",
                    m.level,
                    desc.width,
                    desc.height,
                    m.width,
                    m.height,
                    exp_w,
                    exp_h,
                    m.level
                )));
            }
            let expected = desc.format.level_size(m.width, m.height) as usize;
            if m.data.len() < expected {
                return Err(RhiError::Backend(format!(
                    "mip {} data too small: {} < {}",
                    m.level,
                    m.data.len(),
                    expected
                )));
            }
            // BC formats are copied in whole 4x4 blocks: the copy box is the
            // physical (block-aligned) mip size and the row pitch is the
            // number of block columns times the block size.
            let (copy_w, bytes_per_row, rows) = if compressed {
                let bx = m.width.max(1).div_ceil(4);
                let by = m.height.max(1).div_ceil(4);
                (bx * 4, bx * block_bytes, by)
            } else {
                let bpp = desc.format.bytes_per_pixel();
                let row = m.width.checked_mul(bpp).ok_or_else(|| {
                    RhiError::Unsupported(format!(
                        "texture '{}': mip {} row pitch {} x {bpp} overflows u32",
                        desc.label, m.level, m.width
                    ))
                })?;
                (m.width, row, m.height)
            };
            // Keep the full row pitch. BC origins and extents use physical
            // texels, even when the last logical mip is smaller than a block.
            let pitch = bytes_per_row as usize;
            if rows == 0 || pitch == 0 || pitch.checked_mul(rows as usize) != Some(expected) {
                return Err(RhiError::Backend("invalid texture row layout".into()));
            }
            let rows_per_write = (max_bytes / pitch).clamp(1, rows as usize) as u32;
            let block_height = if compressed { 4 } else { 1 };
            for y in (0..rows).step_by(rows_per_write as usize) {
                let count = rows_per_write.min(rows - y);
                let start = y as usize * pitch;
                let data = &m.data[start..start + count as usize * pitch];
                charge(data.len())?;
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &wt.texture,
                        mip_level: m.level,
                        origin: wgpu::Origin3d { x: 0, y: y * block_height, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(count),
                    },
                    wgpu::Extent3d {
                        width: copy_w,
                        height: count * block_height,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        Ok(handle)
    }

    fn write_texture_rows(
        &self,
        texture: &rhi::TextureResource,
        first_row: u32,
        row_count: u32,
        data: &[u8],
    ) -> Result<(), RhiError> {
        check_device(&self.lost)?;
        let wt = texture.texture().backend::<WgpuTexture>()
            .ok_or_else(|| RhiError::Backend("texture from another adapter".into()))?;
        let width = texture.width();
        let pitch = texture.format().row_bytes(width);
        if texture.format().is_block_compressed()
            || matches!(texture.format(), rhi::Format::Depth16Unorm | rhi::Format::Depth24Plus | rhi::Format::Depth32Float)
            || !wt.texture.usage().contains(wgpu::TextureUsages::COPY_DST)
            || wt.texture.sample_count() != 1
            || row_count == 0
            || first_row.saturating_add(row_count) > texture.height()
            || pitch == 0 || pitch > u64::from(u32::MAX)
            || pitch.checked_mul(u64::from(row_count)) != Some(data.len() as u64)
        {
            return Err(RhiError::Backend("invalid texture row upload".into()));
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &wt.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y: first_row, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch as u32),
                rows_per_image: Some(row_count),
            },
            wgpu::Extent3d { width, height: row_count, depth_or_array_layers: 1 },
        );
        Ok(())
    }

    fn create_sampler(&self, desc: &SamplerDesc) -> Result<Sampler, RhiError> {
        check_device(&self.lost)?;
        // Anisotropy needs every filter linear; the backend clamps the
        // requested factor to what the hardware supports (1..=16 in wgpu).
        let requested = desc.anisotropy.unwrap_or(1).max(1);
        let all_linear = desc.mag_filter == rhi::FilterMode::Linear
            && desc.min_filter == rhi::FilterMode::Linear
            && desc.mipmap_filter == rhi::FilterMode::Linear;
        let anisotropy_clamp = if requested > 1 && all_linear {
            requested.min(16) as u16
        } else {
            1
        };
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some(desc.label.as_str()),
            address_mode_u: to_wgpu_address(desc.address_u),
            address_mode_v: to_wgpu_address(desc.address_v),
            address_mode_w: to_wgpu_address(desc.address_w),
            mag_filter: to_wgpu_filter(desc.mag_filter),
            min_filter: to_wgpu_filter(desc.min_filter),
            mipmap_filter: to_wgpu_mipmap_filter(desc.mipmap_filter),
            anisotropy_clamp,
            ..Default::default()
        });
        Ok(Sampler::new(WgpuSampler(sampler)))
    }

    fn create_shader(&self, desc: &ShaderDesc) -> Result<Shader, RhiError> {
        check_device(&self.lost)?;
        let label = desc.label.as_str();
        match &desc.source {
            ShaderSource::Wgsl(code) => {
                let module = self
                    .create_wgsl_module(label, code)
                    .map_err(|e| self.shader_error(ShaderErrorStage::Module, label, e))?;
                Ok(Shader::new(WgpuShader::new(module, None)))
            }
            ShaderSource::SpirV {
                words,
                entry_points,
                fallback_wgsl,
            } => {
                if entry_points.is_empty() {
                    return Err(self.shader_error(
                        ShaderErrorStage::Module,
                        label,
                        "precompiled SPIR-V source carries no entry point metadata",
                    ));
                }
                let outcome = try_with_wgsl_fallback(
                    fallback_wgsl.as_deref(),
                    || self.create_spirv_module(label, words, entry_points),
                    |wgsl| self.create_wgsl_module(label, wgsl),
                );
                match outcome {
                    FallbackOutcome::Primary(module) => Ok(Shader::new(WgpuShader::new(
                        module,
                        fallback_wgsl.clone(),
                    ))),
                    FallbackOutcome::RetriedOk {
                        value: module,
                        primary_error,
                    } => {
                        log::warn!(
                            "shaders: {label}: SPIR-V module rejected at module stage on backend {} (adapter `{}`): {primary_error}; WGSL retry succeeded",
                            self.info.backend,
                            self.info.name
                        );
                        // Already built from WGSL: no second retry is possible.
                        Ok(Shader::new(WgpuShader::new(module, None)))
                    }
                    FallbackOutcome::PrimaryFailed { primary_error } => Err(self.shader_error(
                        ShaderErrorStage::Module,
                        label,
                        format!("SPIR-V failed: {primary_error}; no WGSL fallback source"),
                    )),
                    FallbackOutcome::RetryFailed {
                        primary_error,
                        retry_error,
                    } => {
                        log::error!(
                            "shaders: {label}: SPIR-V module rejected at module stage on backend {} (adapter `{}`): {primary_error}; WGSL retry failed: {retry_error}",
                            self.info.backend,
                            self.info.name
                        );
                        Err(self.shader_error(
                            ShaderErrorStage::Module,
                            label,
                            format!(
                                "SPIR-V failed: {primary_error}; WGSL retry failed: {retry_error}"
                            ),
                        ))
                    }
                }
            }
        }
    }

    fn pipeline_cache_supported(&self) -> bool {
        self.pipeline_cache_supported
    }

    fn set_pipeline_cache(&self, blob: Option<&[u8]>) -> bool {
        if self.lost.get().is_some() { return false; }
        if !self.pipeline_cache_supported {
            log::debug!("pipeline cache: adapter has no PIPELINE_CACHE feature");
            return false;
        }
        let cache = unsafe {
            self.device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                label: Some("gwe-pipeline-cache"),
                data: blob,
                fallback: true,
            })
        };
        *self
            .pipeline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cache);
        true
    }

    fn pipeline_cache_data(&self) -> Option<Vec<u8>> {
        // Never replace a known-good disk cache from a lost device.
        self.lost.get().is_none().then_some(())?;
        self.pipeline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(|cache| cache.get_data())
            .filter(|_| self.lost.get().is_none())
    }

    fn create_bind_group_layout(
        &self,
        desc: &BindGroupLayoutDesc,
    ) -> Result<BindGroupLayout, RhiError> {
        check_device(&self.lost)?;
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
                    rhi::BindingType::StorageBufferReadWrite => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    rhi::BindingType::StorageR32FloatWrite => wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::R32Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    rhi::BindingType::Texture2D => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    rhi::BindingType::Texture2DUnfilterable => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    rhi::BindingType::Texture2DDepth => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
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
        check_device(&self.lost)?;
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
                        buffer: &b.buffer,
                        offset: *offset,
                        size: NonZeroU64::new(*size),
                    })
                }
                rhi::BindingResource::StorageBuffer {
                    buffer,
                    offset,
                    size,
                } => {
                    let b = buffer
                        .backend::<WgpuBuffer>()
                        .ok_or_else(|| RhiError::Backend("buffer from another adapter".into()))?;
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &b.buffer,
                        offset: *offset,
                        size: NonZeroU64::new(*size),
                    })
                }
                rhi::BindingResource::TextureView(view) => {
                    let v = view.backend::<WgpuView>()
                        .ok_or_else(|| RhiError::Backend("view from another adapter".into()))?;
                    wgpu::BindingResource::TextureView(&v.0)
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
        Ok(rhi::BindGroup::new(WgpuBindGroup(bg, None)))
    }

    fn mip_view(&self, texture: &TextureResource, level: u32) -> Result<TextureView, RhiError> {
        check_device(&self.lost)?;
        let t = texture.texture().backend::<WgpuTexture>()
            .ok_or_else(|| RhiError::Backend("texture from another adapter".into()))?;
        if level >= t.texture.mip_level_count() {
            return Err(RhiError::Unsupported(format!("invalid mip level {level}")));
        }
        let view = t.texture.create_view(&wgpu::TextureViewDescriptor {
            base_mip_level: level,
            mip_level_count: Some(1),
            aspect: if t.format == rhi::Format::Depth32Float {
                wgpu::TextureAspect::DepthOnly
            } else {
                wgpu::TextureAspect::All
            },
            ..Default::default()
        });
        Ok(TextureView::new(WgpuView(view)))
    }

    fn create_compute_pipeline(&self, shader: &Shader, entry: &str,
                               layouts: &[BindGroupLayout]) -> Result<rhi::ComputePipeline, RhiError> {
        check_device(&self.lost)?;
        let caps = self.capabilities();
        if !caps.compute_shaders || layouts.len() > caps.max_bind_groups as usize {
            return Err(RhiError::Unsupported("compute limits".into()));
        }
        let module = shader.backend::<WgpuShader>()
            .ok_or_else(|| RhiError::Backend("shader from another adapter".into()))?;
        let layouts = layouts.iter().map(|l| l.backend::<WgpuBindGroupLayout>()
            .map(|l| Some(&l.0))
            .ok_or_else(|| RhiError::Backend("layout from another adapter".into())))
            .collect::<Result<Vec<_>, _>>()?;
        let pipeline = guarded_validation(&self.device, || {
            let layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry), bind_group_layouts: &layouts, immediate_size: 0,
            });
            self.device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry), layout: Some(&layout), module: &module.module,
                entry_point: Some(entry), compilation_options: Default::default(), cache: None,
            })
        }).map_err(RhiError::Backend)?;
        Ok(rhi::ComputePipeline::new((pipeline, caps.max_dispatch)))
    }

    fn create_pipeline(&self, desc: &PipelineDesc) -> Result<RenderPipeline, RhiError> {
        check_device(&self.lost)?;
        let _z = gwe_profiler::zone!("rhi/create_pipeline");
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
                            rhi::BlendMode::Additive => Some(wgpu::BlendState {
                                color: wgpu::BlendComponent {
                                    src_factor: wgpu::BlendFactor::One,
                                    dst_factor: wgpu::BlendFactor::One,
                                    operation: wgpu::BlendOperation::Add,
                                },
                                alpha: wgpu::BlendComponent {
                                    src_factor: wgpu::BlendFactor::One,
                                    dst_factor: wgpu::BlendFactor::One,
                                    operation: wgpu::BlendOperation::Add,
                                },
                            }),
                        },
                        write_mask: wgpu::ColorWrites::ALL,
                    })
                })
                .collect(),
            None => Vec::new(),
        };

        // The backend pipeline cache (when installed via `set_pipeline_cache`)
        // lets the driver reuse compiled PSOs across runs.
        let pipeline_cache = self
            .pipeline_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let build_pipeline = |vs_module: &wgpu::ShaderModule,
                              fs_module: Option<&wgpu::ShaderModule>|
         -> wgpu::RenderPipeline {
            let vertex_state = wgpu::VertexState {
                module: vs_module,
                entry_point: Some(vs.entry_point.as_str()),
                compilation_options: Default::default(),
                buffers: &vertex_buffers,
            };
            let fragment_state = match (fs_shader.as_ref(), fs_module) {
                (Some((fs, _)), Some(module)) => Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs.entry_point.as_str()),
                    compilation_options: Default::default(),
                    targets: &targets,
                }),
                _ => None,
            };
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
            self.device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(desc.label.as_str()),
                    layout: Some(&pipeline_layout),
                    vertex: vertex_state,
                    primitive: wgpu::PrimitiveState {
                        topology: match desc.primitive.topology {
                            rhi::PrimitiveTopology::TriangleList => {
                                wgpu::PrimitiveTopology::TriangleList
                            }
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
                    cache: pipeline_cache.as_ref(),
                })
        };

        let first = guarded_validation(&self.device, || {
            build_pipeline(
                &vs_shader.module,
                fs_shader.as_ref().map(|(_, shader)| &shader.module),
            )
        });
        match first {
            Ok(pipeline) => Ok(RenderPipeline::new(WgpuPipeline(pipeline))),
            Err(first_error) => {
                let vs_has_fallback = vs_shader.fallback_wgsl.is_some();
                let fs_has_fallback = fs_shader
                    .as_ref()
                    .map(|(_, shader)| shader.fallback_wgsl.is_some())
                    .unwrap_or(false);
                if !vs_has_fallback && !fs_has_fallback {
                    return Err(self.shader_error(
                        ShaderErrorStage::Pipeline,
                        desc.label.as_str(),
                        first_error,
                    ));
                }
                // One-shot WGSL retry (never loops): rebuild the pipeline with
                // WGSL modules for every shader that came from SPIR-V.
                log::warn!(
                    "shaders: pipeline `{}` rejected at pipeline stage on backend {} (adapter `{}`): {first_error}; retrying once with WGSL",
                    desc.label,
                    self.info.backend,
                    self.info.name
                );
                let vs_module =
                    match vs_shader.wgsl_retry_module(&self.device, desc.label.as_str()) {
                        Some(Ok(module)) => module,
                        Some(Err(e)) => {
                            return Err(self.shader_error(
                                ShaderErrorStage::Module,
                                desc.label.as_str(),
                                format!("WGSL retry module failed: {e}"),
                            ))
                        }
                        None => &vs_shader.module,
                    };
                let fs_module = match fs_shader.as_ref() {
                    Some((_, shader)) => {
                        match shader.wgsl_retry_module(&self.device, desc.label.as_str()) {
                            Some(Ok(module)) => Some(module),
                            Some(Err(e)) => {
                                return Err(self.shader_error(
                                    ShaderErrorStage::Module,
                                    desc.label.as_str(),
                                    format!("WGSL retry module failed: {e}"),
                                ))
                            }
                            None => Some(&shader.module),
                        }
                    }
                    None => None,
                };
                match guarded_validation(&self.device, || build_pipeline(vs_module, fs_module)) {
                    Ok(pipeline) => {
                        log::info!(
                            "shaders: pipeline `{}` WGSL retry succeeded on backend {} (adapter `{}`)",
                            desc.label,
                            self.info.backend,
                            self.info.name
                        );
                        Ok(RenderPipeline::new(WgpuPipeline(pipeline)))
                    }
                    Err(retry_error) => Err(self.shader_error(
                        ShaderErrorStage::Pipeline,
                        desc.label.as_str(),
                        format!("{first_error}; WGSL retry failed: {retry_error}"),
                    )),
                }
            }
        }
    }

    fn begin_encoder(&self, label: &str) -> Result<Box<dyn CommandEncoder>, RhiError> {
        check_device(&self.lost)?;
        let encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
        Ok(Box::new(WgpuEncoder {
            encoder: Some(encoder),
            #[cfg(feature = "tracy")]
            bounds: tracy_gpu::Bounds::default(),
        }))
    }

    fn submit(&self, commands: Vec<FinishedCommands>) -> Result<(), RhiError> {
        check_device(&self.lost)?;
        let _z = gwe_profiler::zone!("rhi/submit");
        #[cfg(feature = "tracy")]
        let mut bounds = tracy_gpu::Bounds::default();
        let mut buffers = Vec::with_capacity(commands.len());
        for cmd in commands {
            let c = cmd
                .backend::<WgpuFinishedCommands>()
                .ok_or_else(|| RhiError::Backend("commands from another adapter".into()))?;
            #[cfg(feature = "tracy")]
            bounds.append(&c.bounds);
            let cb = c
                .buffer
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| RhiError::Backend("commands already submitted".into()))?;
            buffers.push(cb);
        }
        self.flush_buffer_writes();
        #[cfg(feature = "tracy")]
        bounds.submit(|| {
            self.queue.submit(buffers);
        });
        #[cfg(not(feature = "tracy"))]
        self.queue.submit(buffers);
        Ok(())
    }

    fn submitted_work_done(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        let marker = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = marker.clone();
        self.queue.on_submitted_work_done(move || {
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        Some(marker)
    }

    fn poll(&self, wait: bool) {
        // Pump callbacks on shutdown, but never await an already lost queue.
        poll_device(&self.device, wait && self.lost.get().is_none());
    }

    fn allocator_report(&self) -> Option<rhi::MemoryReport> {
        let report = self.device.generate_allocator_report()?;
        Some(rhi::MemoryReport {
            allocated_bytes: report.total_allocated_bytes,
            reserved_bytes: Some(report.total_reserved_bytes),
            allocation_count: report.allocations.len() as u32,
            block_count: report.blocks.len() as u32,
            // wgpu 31 has no device memory budget query (adapter limits only
            // cap buffer / texture sizes); keep `None`.
            budget_bytes: None,
        })
    }

    fn read_texture(&self, texture: &Texture) -> Result<TextureData, RhiError> {
        check_device(&self.lost)?;
        let _z = gwe_profiler::zone!("rhi/readback");
        let wt = texture
            .backend::<WgpuTexture>()
            .ok_or_else(|| RhiError::Backend("texture from another adapter".into()))?;
        let compressed = wt.format.is_block_compressed();
        let (copy_w, copy_h, row_bytes, rows) = if compressed {
            let bb = wt.format.block_bytes().unwrap_or(0);
            let bx = wt.width.max(1).div_ceil(4);
            let by = wt.height.max(1).div_ceil(4);
            let row = bx.checked_mul(bb).ok_or_else(|| {
                RhiError::Unsupported(format!(
                    "readback: compressed row pitch of {} px overflows u32",
                    wt.width
                ))
            })?;
            (bx * 4, by * 4, row, by)
        } else {
            let bpp = wt.format.bytes_per_pixel();
            let row = wt.width.checked_mul(bpp).ok_or_else(|| {
                RhiError::Unsupported(format!(
                    "readback: row pitch {} x {bpp} overflows u32",
                    wt.width
                ))
            })?;
            (wt.width, wt.height, row, wt.height)
        };
        // Plan 94 D2: the padded row pitch and the staging size are computed
        // with checked arithmetic and validated against the real device
        // `max_buffer_size` before the buffer is created.
        let padded_row = row_bytes
            .checked_add(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT - 1)
            .map(|v| v / wgpu::COPY_BYTES_PER_ROW_ALIGNMENT * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            .ok_or_else(|| {
                RhiError::Unsupported(format!(
                    "readback: row pitch {row_bytes} overflows the 256-byte alignment"
                ))
            })?;
        let staging_size = self
            .caps
            .checked_copy_staging("gwe-readback", row_bytes as u64, rows)?;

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
                    rows_per_image: Some(rows),
                },
            },
            wgpu::Extent3d {
                width: copy_w,
                height: copy_h,
                depth_or_array_layers: 1,
            },
        );
        self.flush_buffer_writes();
        self.queue.submit(Some(encoder.finish()));

        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        // A failed poll may never dispatch the map callback. Do not block
        // the render owner indefinitely when capturing a diagnostic image.
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(30)),
            })
            .map_err(|e| err("readback poll", e))?;
        check_device(&self.lost)?;
        let map_result = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|e| RhiError::Backend(format!("readback channel: {e}")))?;
        map_result.map_err(|e| err("map_async", e))?;

        let view = staging
            .slice(..)
            .get_mapped_range()
            .map_err(|e| err("get_mapped_range", e))?;
        let data_len = (row_bytes as usize)
            .checked_mul(rows as usize)
            .ok_or_else(|| RhiError::Unsupported("readback: staging size overflows usize".into()))?;
        let mut data = vec![0u8; data_len];
        for y in 0..rows as usize {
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
        // Surface recreation cannot revive a lost device.
        check_device(&self.lost)?;
        let wsurf = surface
            .backend::<WgpuSurface>()
            .ok_or_else(|| RhiError::Backend("surface from another adapter".into()))?;
        let plan = wsurf
            .recovery
            .lock()
            .unwrap()
            .on_configure_request(width, height);
        if plan == ConfigurePlan::SkipZero {
            // Real zero-sized client area (minimized / hidden): keep the
            // swapchain untouched and report the last known format.
            let slot = wsurf.slot.lock().unwrap();
            return match slot.current.as_ref() {
                Some(state) => Ok(state.format),
                None => Err(RhiError::SurfaceUnavailable),
            };
        }
        self.configure_swapchain(wsurf, width, height, vsync)
    }

    fn acquire_frame(&self, surface: &Surface) -> Result<SurfaceFrame, RhiError> {
        check_device(&self.lost)?;
        let _z = gwe_profiler::zone!("rhi/acquire");
        let wsurf = surface
            .backend::<WgpuSurface>()
            .ok_or_else(|| RhiError::Backend("surface from another adapter".into()))?;
        wsurf.recovery.lock().unwrap().begin_acquire();
        loop {
            // Admission: validation poison, occluded wait, configured state.
            {
                let mut rec = wsurf.recovery.lock().unwrap();
                if rec.is_poisoned() {
                    let stats = rec.stats();
                    return Err(RhiError::SurfaceValidation(format!(
                        "surface acquire validation failed repeatedly ({} consecutive, {} total) on backend {} (adapter `{}`); reconfigure the surface before reusing it",
                        stats.consecutive_validations,
                        stats.validation_failures,
                        self.info.backend,
                        self.info.name
                    )));
                }
                if rec.is_occluded() && rec.skip_backend_probe() {
                    return Err(RhiError::SurfaceOccluded);
                }
            }
            let zero_sized = wsurf.slot.lock().unwrap().zero_sized;
            if zero_sized {
                // Zero-sized window: wait for the wake event (resize /
                // configure), never touch the swapchain.
                wsurf.recovery.lock().unwrap().note_hidden();
                return Err(RhiError::SurfaceOccluded);
            }
            let state = wsurf.slot.lock().unwrap().current.clone();
            let Some(state) = state else {
                return Err(RhiError::SurfaceOutdated);
            };
            let outcome = {
                let surface = wsurf.surface.lock().unwrap();
                surface.get_current_texture()
            };
            let (texture, outcome) = match outcome {
                wgpu::CurrentSurfaceTexture::Success(st) => {
                    (Some(st), AcquireOutcome::Acquired)
                }
                wgpu::CurrentSurfaceTexture::Suboptimal(st) => {
                    (Some(st), AcquireOutcome::Suboptimal)
                }
                wgpu::CurrentSurfaceTexture::Timeout => (None, AcquireOutcome::Timeout),
                wgpu::CurrentSurfaceTexture::Occluded => (None, AcquireOutcome::Occluded),
                wgpu::CurrentSurfaceTexture::Outdated => (None, AcquireOutcome::Outdated),
                wgpu::CurrentSurfaceTexture::Lost => (None, AcquireOutcome::Lost),
                wgpu::CurrentSurfaceTexture::Validation => {
                    (None, AcquireOutcome::Validation)
                }
            };
            let action = wsurf.recovery.lock().unwrap().on_outcome(outcome);
            match action {
                Recovery::Accept => {
                    let Some(st) = texture else {
                        return Err(RhiError::Backend(
                            "acquire reported success without a texture".into(),
                        ));
                    };
                    // `wgpu::TextureView` is itself a refcounted handle: no
                    // extra `Arc` wrapper allocation per acquired frame.
                    let view = st
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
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
                Recovery::Reconfigure => {
                    log::debug!(
                        "surface outdated: reconfiguring {}x{} (vsync {})",
                        state.width,
                        state.height,
                        state.vsync
                    );
                    self.configure_swapchain(wsurf, state.width, state.height, state.vsync)?;
                    wsurf.recovery.lock().unwrap().note_recovered();
                }
                Recovery::Recreate => {
                    let stats = wsurf.recovery.lock().unwrap().stats();
                    log::warn!(
                        "surface lost: recreating presentation surface (recreate #{}, consecutive losses {}) on backend {} (adapter `{}`)",
                        stats.recreates,
                        stats.consecutive_lost,
                        self.info.backend,
                        self.info.name
                    );
                    self.recreate_surface(wsurf).map_err(|e| {
                        RhiError::SurfaceLost(format!(
                            "recreate #{} failed (consecutive losses {}): {e}",
                            stats.recreates, stats.consecutive_lost
                        ))
                    })?;
                    self.configure_swapchain(wsurf, state.width, state.height, state.vsync)
                        .map_err(|e| {
                            RhiError::SurfaceLost(format!(
                                "recreated surface configure #{} failed (consecutive losses {}): {e}",
                                stats.recreates, stats.consecutive_lost
                            ))
                        })?;
                    wsurf.recovery.lock().unwrap().note_recovered();
                }
                Recovery::Retry => {
                    log::warn!(
                        "surface acquire validation error: bounded retry on backend {} (adapter `{}`)",
                        self.info.backend,
                        self.info.name
                    );
                }
                Recovery::Defer(ms) => {
                    // Bounded transient timeout deferral (milliseconds).
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
                }
                Recovery::Fail(fault) => {
                    let stats = wsurf.recovery.lock().unwrap().stats();
                    return Err(match fault {
                        Fault::Timeout => RhiError::SurfaceTimeout,
                        Fault::Occluded => RhiError::SurfaceOccluded,
                        Fault::Outdated => RhiError::SurfaceOutdated,
                        Fault::Lost => RhiError::SurfaceLost(format!(
                            "surface lost: {} recreate(s), {} consecutive losses on backend {} (adapter `{}`)",
                            stats.recreates,
                            stats.consecutive_lost,
                            self.info.backend,
                            self.info.name
                        )),
                        Fault::Validation => RhiError::SurfaceValidation(format!(
                            "surface acquire validation error: {} consecutive, {} total on backend {} (adapter `{}`)",
                            stats.consecutive_validations,
                            stats.validation_failures,
                            self.info.backend,
                            self.info.name
                        )),
                    });
                }
            }
        }
    }


    fn present(&self, frame: SurfaceFrame) -> Result<(), RhiError> {
        // Loss can be reported asynchronously between submit and present.
        check_device(&self.lost)?;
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
        check_device(&self.lost)
    }

    // --- GPU timers ---------------------------------------------------------

    fn create_gpu_timers(&self, max_marks: u32) -> Result<Option<rhi::GpuTimers>, RhiError> {
        if !self.caps.gpu_timestamps || max_marks == 0 {
            return Ok(None);
        }
        let _z = gwe_profiler::zone!("rhi/create_gpu_timers");
        // `QUERY_SET_MAX_QUERIES` is 8192 in WebGPU; stay far below it.
        let max_marks = max_marks.min(4096);
        let query_set = self.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("gwe-gpu-timers"),
            ty: wgpu::QueryType::Timestamp,
            count: max_marks,
        });
        let bytes = max_marks as u64 * std::mem::size_of::<u64>() as u64;
        // `resolve_query_set` wants the destination range aligned to
        // `QUERY_RESOLVE_BUFFER_ALIGNMENT` (256 bytes).
        let resolve_size = bytes.div_ceil(256) * 256;
        let mut ring = Vec::with_capacity(TIMER_RING);
        for i in 0..TIMER_RING {
            let resolve_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("gwe-gpu-timers-resolve-{i}")),
                size: resolve_size,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let map_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("gwe-gpu-timers-map-{i}")),
                size: bytes,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ring.push(TimerSlot {
                resolve_buf,
                map_buf,
                state: SlotState::Free,
                map_state: Arc::new(Mutex::new(MapState::default())),
            });
        }
        let period_ns = self.queue.get_timestamp_period();
        log::info!(
            "gpu timers: {} marks, {} read-back slots, timestamp period {} ns",
            max_marks,
            TIMER_RING,
            period_ns
        );
        #[cfg(feature = "tracy")]
        let track = if gwe_profiler::mode().emits_tracy() {
            let track = tracy_gpu::Track::new(
                &self.device,
                &self.queue,
                self.adapter.get_info().backend,
                &query_set,
                &ring[0].resolve_buf,
            );
            if track.is_some() {
                log::info!("Tracy GPU track enabled ({})", self.info.backend);
            } else {
                log::warn!("Tracy GPU track unavailable, keeping GPU plots");
            }
            track
        } else {
            None
        };
        Ok(Some(rhi::GpuTimers::new(WgpuGpuTimers {
            #[cfg(feature = "tracy")]
            track,
            query_set,
            max_marks,
            period_ns,
            state: Mutex::new(TimersState {
                ring,
                next: 0,
                pending: Vec::new(),
            }),
        })))
    }

    fn resolve_gpu_timers(&self, timers: &rhi::GpuTimers) -> Result<(), RhiError> {
        let t = timers
            .backend::<WgpuGpuTimers>()
            .ok_or_else(|| RhiError::Backend("gpu timers from another adapter".into()))?;
        let mut st = t.state.lock().unwrap_or_else(|p| p.into_inner());
        let slot_idx = st.next;
        // Harvest the slot that is about to be reused (non-blocking): it holds
        // the marks of the frame resolved TIMER_RING frames ago.
        let harvested =
            self.harvest_timer_slot(&mut st.ring[slot_idx], t.max_marks, t.period_ns);
        if st.ring[slot_idx].state != SlotState::Free {
            // The mapping is still in flight: abort it and reuse the slot. The
            // frame is skipped instead of blocking the render thread.
            st.ring[slot_idx].map_buf.unmap();
            let mut g = st.ring[slot_idx]
                .map_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            g.done = false;
            g.ok = false;
            drop(g);
            st.ring[slot_idx].state = SlotState::Free;
            log::trace!("gpu timers: slot {slot_idx} mapping aborted (frame skipped)");
        }
        st.pending = harvested.unwrap_or_default();
        let bytes = t.max_marks as u64 * std::mem::size_of::<u64>() as u64;
        let slot = &mut st.ring[slot_idx];
        *slot.map_state.lock().unwrap_or_else(|p| p.into_inner()) = MapState::default();
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gwe-gpu-timers-resolve"),
        });
        encoder.resolve_query_set(&t.query_set, 0..t.max_marks, &slot.resolve_buf, 0);
        encoder.copy_buffer_to_buffer(&slot.resolve_buf, 0, &slot.map_buf, 0, bytes);
        self.flush_buffer_writes();
        self.queue.submit(Some(encoder.finish()));
        let flag = slot.map_state.clone();
        #[cfg(feature = "tracy")]
        let trace = t
            .track
            .as_ref()
            .and_then(|track| track.take())
            .map(|frame| (frame, slot.map_buf.clone()));
        slot.map_buf.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            #[cfg(feature = "tracy")]
            if let (Ok(()), Some((frame, buffer))) = (&res, trace) {
                frame.upload(&buffer);
            }
            if let Ok(mut g) = flag.lock() {
                g.done = true;
                g.ok = res.is_ok();
            }
        });
        slot.state = SlotState::Mapped;
        st.next = (slot_idx + 1) % st.ring.len();
        Ok(())
    }

    fn poll_gpu_timers(&self, timers: &rhi::GpuTimers) -> Vec<Option<f64>> {
        let Some(t) = timers.backend::<WgpuGpuTimers>() else {
            return Vec::new();
        };
        // Non-blocking device poll lets finished `map_async` callbacks run.
        poll_device(&self.device, false);
        let mut st = t.state.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut st.pending)
    }

    fn gpu_timer_lag(&self) -> u32 {
        TIMER_RING as u32
    }
}

impl WgpuDevice {
    /// Non-blockingly reads a finished mapping of `slot`. Returns `None` when
    /// the mapping is still in flight (or failed); the slot stays `Mapped`.
    fn harvest_timer_slot(
        &self,
        slot: &mut TimerSlot,
        max_marks: u32,
        period_ns: f32,
    ) -> Option<Vec<Option<f64>>> {
        if slot.state != SlotState::Mapped {
            return None;
        }
        let done = {
            let g = slot.map_state.lock().unwrap_or_else(|p| p.into_inner());
            if !g.done {
                return None;
            }
            g.ok
        };
        if !done {
            // Mapping failed: release the slot, no data this frame.
            slot.map_state.lock().unwrap_or_else(|p| p.into_inner()).done = false;
            slot.state = SlotState::Free;
            return None;
        }
        let mut marks: Vec<Option<f64>> = Vec::with_capacity(max_marks as usize);
        match slot.map_buf.slice(..).get_mapped_range() {
            Ok(view) => {
                let data: &[u8] = &view;
                for i in 0..max_marks as usize {
                    let off = i * 8;
                    if off + 8 > data.len() {
                        marks.push(None);
                        continue;
                    }
                    let ticks = u64::from_le_bytes(
                        data[off..off + 8].try_into().expect("8 bytes checked above"),
                    );
                    if ticks == 0 {
                        // Slot was never written by `write_timestamp`.
                        marks.push(None);
                    } else {
                        marks.push(Some(ticks as f64 * period_ns as f64 / 1e6));
                    }
                }
            }
            Err(e) => {
                log::warn!("gpu timers: mapped range unavailable: {e:?}");
                for _ in 0..max_marks {
                    marks.push(None);
                }
            }
        }
        slot.map_buf.unmap();
        slot.map_state.lock().unwrap_or_else(|p| p.into_inner()).done = false;
        slot.state = SlotState::Free;
        Some(marks)
    }
}
// ---------------------------------------------------------------------------
// Command encoder / render pass
// ---------------------------------------------------------------------------

struct WgpuEncoder {
    encoder: Option<wgpu::CommandEncoder>,
    #[cfg(feature = "tracy")]
    bounds: tracy_gpu::Bounds,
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
    fn dispatch(&mut self, pipeline: &rhi::ComputePipeline, groups: &[rhi::BindGroup],
                workgroups: [u32; 3]) -> Result<(), RhiError> {
        let (pipeline, limit) = pipeline.backend::<(wgpu::ComputePipeline, u32)>()
            .ok_or_else(|| RhiError::Backend("compute pipeline from another adapter".into()))?;
        if workgroups.iter().any(|n| n > limit) {
            return Err(RhiError::Unsupported("dispatch exceeds device limit".into()));
        }
        let mut pass = self.encoder.as_mut().unwrap().begin_compute_pass(&Default::default());
        pass.set_pipeline(pipeline);
        for (index, group) in groups.iter().enumerate() {
            let bg = group.backend::<WgpuBindGroup>()
                .ok_or_else(|| RhiError::Backend("group from another adapter".into()))?;
            pass.set_bind_group(index as u32, &bg.0, &[]);
        }
        let [x, y, z] = workgroups;
        pass.dispatch_workgroups(x, y, z);
        Ok(())
    }

    fn clear_buffer(&mut self, buffer: &Buffer) -> Result<(), RhiError> {
        let b = buffer.backend::<WgpuBuffer>()
            .ok_or_else(|| RhiError::Backend("buffer from another adapter".into()))?;
        if !b.buffer.usage().contains(wgpu::BufferUsages::COPY_DST) || b.buffer.size() % 4 != 0 {
            return Err(RhiError::Unsupported("clear needs aligned COPY_DST".into()));
        }
        self.encoder.as_mut().unwrap().clear_buffer(&b.buffer, 0, None);
        Ok(())
    }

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

    fn write_timestamp(&mut self, timers: &rhi::GpuTimers, index: u32) {
        let Some(t) = timers.backend::<WgpuGpuTimers>() else {
            return;
        };
        let Some(encoder) = self.encoder.as_mut() else {
            return;
        };
        if index < t.max_marks {
            encoder.write_timestamp(&t.query_set, index);
            #[cfg(feature = "tracy")]
            if let Some(track) = &t.track {
                self.bounds.mark(track, index);
            }
        }
    }

    fn finish(self: Box<Self>) -> Result<FinishedCommands, RhiError> {
        let mut me = *self;
        let encoder = me
            .encoder
            .take()
            .ok_or_else(|| RhiError::Backend("encoder already finished".into()))?;
        Ok(FinishedCommands::new(WgpuFinishedCommands {
            buffer: Mutex::new(Some(encoder.finish())),
            #[cfg(feature = "tracy")]
            bounds: me.bounds,
        }))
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
        self.pass.set_vertex_buffer(slot, b.buffer.slice(offset..));
    }

    fn set_index_buffer(&mut self, buffer: &Buffer, format: IndexFormat, offset: u64) {
        let b = buffer
            .backend::<WgpuBuffer>()
            .expect("buffer from another adapter");
        let fmt = match format {
            IndexFormat::Uint16 => wgpu::IndexFormat::Uint16,
            IndexFormat::Uint32 => wgpu::IndexFormat::Uint32,
        };
        self.pass.set_index_buffer(b.buffer.slice(offset..), fmt);
    }

    fn set_viewport(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.pass.set_viewport(x, y, width, height, 0.0, 1.0);
    }

    fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        // An empty rectangle is treated as "nothing visible": callers skip
        // degenerate clips before issuing draws, and keeping this a no-op
        // avoids an invalid wgpu scissor call.
        if width > 0 && height > 0 {
            self.pass.set_scissor_rect(x, y, width, height);
        }
    }

    fn draw(&mut self, vertices: std::ops::Range<u32>, instances: std::ops::Range<u32>) {
        self.pass.draw(vertices, instances);
    }

    fn draw_indexed_indirect(&mut self, args: &Buffer, offset: u64) -> Result<(), RhiError> {
        let b = args.backend::<WgpuBuffer>()
            .ok_or_else(|| RhiError::Backend("buffer from another adapter".into()))?;
        if !b.buffer.usage().contains(wgpu::BufferUsages::INDIRECT)
            || offset % 4 != 0 || offset.checked_add(20).is_none_or(|end| end > b.buffer.size())
        {
            return Err(RhiError::Unsupported("invalid indexed indirect arguments".into()));
        }
        self.pass.draw_indexed_indirect(&b.buffer, offset);
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_rhi as rhi;

    #[test]
    fn device_loss_is_sticky_and_local_to_the_device() {
        let signal = std::sync::OnceLock::new();
        check_device(&signal).unwrap();
        signal.set("removed".to_owned()).unwrap();
        assert!(signal.set("second".to_owned()).is_err());
        for _ in 0..2 {
            assert!(
                check_device(&signal)
                    .unwrap_err()
                    .to_string()
                    .contains("removed")
            );
        }
        check_device(&std::sync::OnceLock::new()).unwrap();
    }

    const SAMPLE_WGSL: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = p[i];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x * 0.5 + 0.5, 0.5 - xy.y * 0.5);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Left half: full base image at lod 0. Right half: mip 1 at the centre.
    let right = in.pos.x >= 4.0;
    let uv = select(
        vec2<f32>(fract(in.pos.x / 4.0), fract(in.pos.y / 4.0)),
        vec2<f32>(0.5, 0.5),
        right,
    );
    let lod = select(0.0, 1.0, right);
    return textureSampleLevel(tex, samp, uv, lod);
}
"#;

    fn test_device() -> Option<Arc<dyn rhi::Device>> {
        let instance = WgpuInstance::new().ok()?;
        let device: Arc<dyn rhi::Device> = Arc::from(instance.open_device(None, &rhi::DeviceDesc::default()).ok()?);
        if !device.capabilities().bc_textures {
            eprintln!("adapter does not support BC textures; skipping");
            return None;
        }
        Some(device)
    }

    fn bc1_solid(rgb: u16) -> [u8; 8] {
        let c = rgb.to_le_bytes();
        [c[0], c[1], c[0], c[1], 0, 0, 0, 0]
    }

    fn rgb565(r: u8, g: u8, b: u8) -> u16 {
        (((r as u16 >> 3) & 0x1f) << 11) | (((g as u16 >> 2) & 0x3f) << 5) | ((b as u16 >> 3) & 0x1f)
    }

    fn bc3_solid(rgb: u16, alpha: u8) -> [u8; 16] {
        let c = rgb.to_le_bytes();
        let mut out = [0u8; 16];
        out[0] = alpha;
        out[1] = alpha;
        out[8] = c[0];
        out[9] = c[1];
        out[10] = c[0];
        out[11] = c[1];
        out
    }

    /// Renders the sample shader sampling `texture` at lod 0 (left 4x4) and
    /// lod 1 (right 4x4) into an 8x8 RGBA8 target and returns its pixels.
    fn render_probe(
        device: &dyn rhi::Device,
        texture: &rhi::TextureResource,
    ) -> Result<Vec<u8>, rhi::RhiError> {
        let target = device.create_texture(&rhi::TextureDesc {
            label: "bc-test-target".into(),
            width: 8,
            height: 8,
            format: rhi::Format::Rgba8Unorm,
            usage: rhi::TextureUsage::RENDER_ATTACHMENT | rhi::TextureUsage::COPY_SRC,
            sample_count: 1,
            mip_levels: 1,
        })?;
        let shader = device.create_shader(&rhi::ShaderDesc {
            label: "bc-test".into(),
            source: rhi::ShaderSource::Wgsl(SAMPLE_WGSL.to_string()),
        })?;
        let layout = device.create_bind_group_layout(&rhi::BindGroupLayoutDesc {
            label: "bc-test-bgl".into(),
            entries: vec![
                rhi::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: rhi::ShaderStages::FRAGMENT,
                    ty: rhi::BindingType::Texture2D,
                },
                rhi::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: rhi::ShaderStages::FRAGMENT,
                    ty: rhi::BindingType::SamplerFiltering,
                },
            ],
        })?;
        let sampler = device.create_sampler(&rhi::SamplerDesc {
            label: "bc-test-sampler".into(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            mipmap_filter: rhi::FilterMode::Linear,
            anisotropy: None,
            address_u: rhi::AddressMode::ClampToEdge,
            address_v: rhi::AddressMode::ClampToEdge,
            address_w: rhi::AddressMode::ClampToEdge,
        })?;
        let bind_group = device.create_bind_group(&rhi::BindGroupDesc {
            label: "bc-test-bg".into(),
            layout: layout.clone(),
            entries: vec![
                rhi::BindGroupEntry {
                    binding: 0,
                    resource: rhi::BindingResource::Texture(texture.clone()),
                },
                rhi::BindGroupEntry {
                    binding: 1,
                    resource: rhi::BindingResource::Sampler(sampler),
                },
            ],
        })?;
        let pipeline = device.create_pipeline(&rhi::PipelineDesc {
            label: "bc-test-pipeline".into(),
            layout: vec![layout],
            vertex: rhi::VertexState {
                shader: shader.clone(),
                entry_point: "vs_main".into(),
                buffers: Vec::new(),
            },
            fragment: Some(rhi::FragmentState {
                shader,
                entry_point: "fs_main".into(),
                targets: vec![rhi::ColorTargetState {
                    format: rhi::Format::Rgba8Unorm,
                    blend: rhi::BlendMode::Replace,
                }],
            }),
            primitive: rhi::PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: rhi::CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: None,
        })?;
        let mut encoder = device.begin_encoder("bc-test")?;
        let pass_desc = rhi::RenderPassDesc {
            label: "bc-test-pass",
            colors: vec![rhi::ColorAttachment {
                view: target.view(),
                load: rhi::LoadOpColor::Clear(rhi::Color::rgb(0.0, 0.0, 0.0)),
                store: rhi::StoreOp::Store,
            }],
            depth: None,
        };
        encoder.begin_render_pass(&pass_desc, &mut |pass| {
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        });
        device.submit(vec![encoder.finish()?])?;
        device.poll(true);
        let data = device.read_texture(target.texture())?;
        Ok(data.data)
    }

    fn px(data: &[u8], x: usize, y: usize, width: usize) -> [u8; 4] {
        let o = (y * width + x) * 4;
        [data[o], data[o + 1], data[o + 2], data[o + 3]]
    }

    fn near(actual: [u8; 4], expected: [u8; 4]) -> bool {
        actual
            .iter()
            .zip(expected.iter())
            .all(|(a, e)| (*a as i32 - *e as i32).abs() <= 2)
    }

    #[test]
    fn paced_rgba_roundtrip_and_retry() {
        let Some(device) = test_device() else { return };
        let desc = rhi::TextureDesc {
            label: "paced".into(),
            width: 7,
            height: 5,
            format: rhi::Format::Rgba8Unorm,
            usage: rhi::TextureUsage::TEXTURE_BINDING
                | rhi::TextureUsage::COPY_DST
                | rhi::TextureUsage::COPY_SRC,
            sample_count: 1,
            mip_levels: 1,
        };
        let bytes: Vec<u8> = (0..140).collect();
        let mips = [rhi::TextureMipData { level: 0, width: 7, height: 5, data: &bytes }];
        let mut writes = 0;
        let cancelled = device.create_texture_with_mips_paced(&desc, &mips, 60, &mut |_| {
            writes += 1;
            if writes == 2 { Err(RhiError::Backend("stop".into())) } else { Ok(()) }
        });
        assert!(cancelled.is_err());
        assert_eq!(writes, 2);
        for (limit, expected) in [(60, vec![56, 56, 28]), (10, vec![28; 5])] {
            let mut chunks = Vec::new();
            let tex = device.create_texture_with_mips_paced(&desc, &mips, limit, &mut |n| {
                chunks.push(n);
                Ok(())
            }).unwrap();
            assert_eq!(chunks, expected);
            assert_eq!(device.read_texture(tex.texture()).unwrap().data, bytes);
        }
    }

    #[test]
    fn bc1_mip_chain_samples_on_gpu() {
        let Some(device) = test_device() else { return };
        let red = rgb565(255, 0, 0);
        let blue = rgb565(0, 0, 255);
        let green = rgb565(0, 255, 0);
        let white = rgb565(255, 255, 255);
        let magenta = rgb565(255, 0, 255);
        // 8x8 base: four 4x4 solid blocks (R B / G W), mip 1: solid magenta.
        let mut base = Vec::new();
        base.extend_from_slice(&bc1_solid(red));
        base.extend_from_slice(&bc1_solid(blue));
        base.extend_from_slice(&bc1_solid(green));
        base.extend_from_slice(&bc1_solid(white));
        let mip1 = bc1_solid(magenta);
        let desc = rhi::TextureDesc {
            label: "bc1".into(),
            width: 8,
            height: 8,
            format: rhi::Format::Bc1RgbaUnorm,
            usage: rhi::TextureUsage::TEXTURE_BINDING
                | rhi::TextureUsage::COPY_DST
                | rhi::TextureUsage::COPY_SRC,
            sample_count: 1,
            mip_levels: 2,
        };
        let mut chunks = Vec::new();
        let tex = device
            .create_texture_with_mips_paced(
                &desc,
                &[
                    rhi::TextureMipData {
                        level: 0,
                        width: 8,
                        height: 8,
                        data: &base,
                    },
                    rhi::TextureMipData {
                        level: 1,
                        width: 4,
                        height: 4,
                        data: &mip1,
                    },
                ],
                16,
                &mut |n| { chunks.push(n); Ok(()) },
            )
            .expect("create BC1 texture with mips");
        // Raw block readback (base level) equals the uploaded blocks.
        let raw = device.read_texture(tex.texture()).expect("read BC1");
        assert_eq!(raw.format, rhi::Format::Bc1RgbaUnorm);
        assert_eq!(raw.data.len(), 32);
        assert_eq!(chunks, [16, 16, 8]);
        assert_eq!(raw.data, base);

        let out = render_probe(&*device, &tex).expect("render probe");
        assert_eq!(out.len(), 8 * 8 * 4);
        assert!(near(px(&out, 0, 0, 8), [255, 0, 0, 255]), "base R: {:?}", px(&out, 0, 0, 8));
        assert!(near(px(&out, 3, 0, 8), [0, 0, 255, 255]), "base B: {:?}", px(&out, 3, 0, 8));
        assert!(near(px(&out, 0, 3, 8), [0, 255, 0, 255]), "base G: {:?}", px(&out, 0, 3, 8));
        assert!(near(px(&out, 3, 3, 8), [255, 255, 255, 255]), "base W: {:?}", px(&out, 3, 3, 8));
        for y in 0..4 {
            for x in 4..8 {
                assert!(
                    near(px(&out, x, y, 8), [255, 0, 255, 255]),
                    "mip1 at ({x},{y}): {:?}",
                    px(&out, x, y, 8)
                );
            }
        }
    }

    #[test]
    fn bc3_alpha_mip_chain_samples_on_gpu() {
        let Some(device) = test_device() else { return };
        let red = rgb565(255, 0, 0);
        let blue = rgb565(0, 0, 255);
        let base = bc3_solid(red, 128);
        let mip1 = bc3_solid(blue, 255);
        let desc = rhi::TextureDesc {
            label: "bc3".into(),
            width: 4,
            height: 4,
            format: rhi::Format::Bc3RgbaUnorm,
            usage: rhi::TextureUsage::TEXTURE_BINDING | rhi::TextureUsage::COPY_DST,
            sample_count: 1,
            mip_levels: 2,
        };
        let tex = device
            .create_texture_with_mips(
                &desc,
                &[
                    rhi::TextureMipData {
                        level: 0,
                        width: 4,
                        height: 4,
                        data: &base,
                    },
                    rhi::TextureMipData {
                        level: 1,
                        width: 2,
                        height: 2,
                        data: &mip1,
                    },
                ],
            )
            .expect("create BC3 texture with mips");
        let out = render_probe(&*device, &tex).expect("render probe");
        assert!(near(px(&out, 0, 0, 8), [255, 0, 0, 128]), "base: {:?}", px(&out, 0, 0, 8));
        assert!(near(px(&out, 3, 3, 8), [255, 0, 0, 128]), "base: {:?}", px(&out, 3, 3, 8));
        for y in 0..4 {
            for x in 4..8 {
                assert!(
                    near(px(&out, x, y, 8), [0, 0, 255, 255]),
                    "mip1 at ({x},{y}): {:?}",
                    px(&out, x, y, 8)
                );
            }
        }
    }

    #[test]
    fn bc_format_mapping_roundtrip() {
        for f in [
            rhi::Format::Bc1RgbaUnorm,
            rhi::Format::Bc1RgbaUnormSrgb,
            rhi::Format::Bc2RgbaUnorm,
            rhi::Format::Bc2RgbaUnormSrgb,
            rhi::Format::Bc3RgbaUnorm,
            rhi::Format::Bc3RgbaUnormSrgb,
            rhi::Format::Bc4Unorm,
            rhi::Format::Bc5Unorm,
        ] {
            assert_eq!(from_wgpu_format(to_wgpu_format(f)), Some(f), "{f:?}");
        }
    }

    /// Stub adapter without BC support: every BC1..BC5 descriptor is refused
    /// with a named error before the backend creates a texture; with BC
    /// support the same descriptors pass. Sizes 1x1 and 12x20 included.
    #[test]
    fn bc_texture_desc_rejected_without_bc_capability() {
        let no_bc = Capabilities {
            bc_textures: false,
            ..Default::default()
        };
        let with_bc = Capabilities {
            bc_textures: true,
            ..Default::default()
        };
        let bc_formats = [
            rhi::Format::Bc1RgbaUnorm,
            rhi::Format::Bc1RgbaUnormSrgb,
            rhi::Format::Bc2RgbaUnorm,
            rhi::Format::Bc2RgbaUnormSrgb,
            rhi::Format::Bc3RgbaUnorm,
            rhi::Format::Bc3RgbaUnormSrgb,
            rhi::Format::Bc4Unorm,
            rhi::Format::Bc5Unorm,
        ];
        for f in bc_formats {
            for (w, h) in [(1u32, 1u32), (12, 20), (8, 8)] {
                let desc = TextureDesc {
                    label: format!("bc-{w}x{h}"),
                    width: w,
                    height: h,
                    format: f,
                    usage: TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
                    sample_count: 1,
                    mip_levels: 1,
                };
                let err = validate_texture_desc(&no_bc, &desc).expect_err("BC must be refused");
                assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
                let msg = err.to_string();
                assert!(msg.contains("bc-"), "{msg}");
                assert!(msg.contains("BC1-BC5"), "{msg}");
                assert!(
                    validate_texture_desc(&with_bc, &desc).is_ok(),
                    "{f:?} must pass with BC support"
                );
            }
        }
        let rgba = TextureDesc {
            label: "rgba".into(),
            width: 1,
            height: 1,
            format: rhi::Format::Rgba8Unorm,
            usage: TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            sample_count: 1,
            mip_levels: 1,
        };
        assert!(validate_texture_desc(&no_bc, &rgba).is_ok());
    }

    /// Plan 94 D2: a descriptor over the real device limit is a named error
    /// before the backend creates the texture (8192 passes, 8193 fails).
    #[test]
    fn texture_desc_over_device_limit_is_rejected_by_name() {
        let caps = Capabilities {
            max_texture_dimension_2d: 8192,
            max_texture_array_layers: 4,
            max_buffer_size: 256 * 1024 * 1024,
            ..Default::default()
        };
        let desc = |w: u32, h: u32, mips: u32| TextureDesc {
            label: format!("t-{w}x{h}-m{mips}"),
            width: w,
            height: h,
            format: rhi::Format::Rgba8Unorm,
            usage: TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            sample_count: 1,
            mip_levels: mips,
        };
        assert!(validate_texture_desc(&caps, &desc(8192, 64, 1)).is_ok());
        let err = validate_texture_desc(&caps, &desc(8193, 64, 1))
            .expect_err("8193 must exceed the device limit");
        assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
        assert!(err.to_string().contains("8193x64"), "{err}");
        assert!(err.to_string().contains("max_texture_dimension_2d = 8192"), "{err}");
        assert!(validate_texture_desc(&caps, &desc(64, 8193, 1)).is_err());
        assert!(validate_texture_desc(&caps, &desc(64, 64, 7)).is_ok());
        assert!(validate_texture_desc(&caps, &desc(64, 64, 8)).is_err());
        assert!(validate_texture_desc(&caps, &desc(0, 64, 1)).is_err());
    }

    #[test]
    fn wgsl_fallback_runs_exactly_once_and_never_loops() {
        // Primary failure with a WGSL fallback: one retry with the WGSL text.
        let mut primary_calls = 0;
        let mut retry_calls = 0;
        let mut seen = String::new();
        let outcome = try_with_wgsl_fallback(
            Some("@fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(1.0); }"),
            || {
                primary_calls += 1;
                Err::<String, &str>("spirv rejected")
            },
            |wgsl| {
                retry_calls += 1;
                seen = wgsl.to_string();
                Ok("wgsl-module".to_string())
            },
        );
        assert_eq!(primary_calls, 1);
        assert_eq!(retry_calls, 1, "retry must run exactly once");
        assert!(seen.starts_with("@fragment"), "{seen}");
        assert_eq!(
            outcome,
            FallbackOutcome::RetriedOk {
                value: "wgsl-module".to_string(),
                primary_error: "spirv rejected",
            }
        );

        // Primary success: the WGSL retry never runs.
        let mut retry_calls = 0;
        let outcome = try_with_wgsl_fallback(
            Some("wgsl"),
            || Ok::<&str, &str>("spirv-module"),
            |_| {
                retry_calls += 1;
                Ok("wgsl-module")
            },
        );
        assert_eq!(retry_calls, 0);
        assert_eq!(outcome, FallbackOutcome::Primary("spirv-module"));

        // No WGSL fallback available: error returns without any retry.
        let mut retry_calls = 0;
        let outcome = try_with_wgsl_fallback(
            None,
            || Err::<&str, &str>("broken spv"),
            |_| {
                retry_calls += 1;
                Ok("never")
            },
        );
        assert_eq!(retry_calls, 0);
        assert_eq!(
            outcome,
            FallbackOutcome::PrimaryFailed {
                primary_error: "broken spv"
            }
        );

        // Failed retry: still exactly one retry, both errors are kept.
        let mut retry_calls = 0;
        let outcome = try_with_wgsl_fallback(
            Some("wgsl"),
            || Err::<&str, &str>("spirv rejected"),
            |_| {
                retry_calls += 1;
                Err("wgsl rejected")
            },
        );
        assert_eq!(retry_calls, 1, "a failed retry must not loop");
        assert_eq!(
            outcome,
            FallbackOutcome::RetryFailed {
                primary_error: "spirv rejected",
                retry_error: "wgsl rejected",
            }
        );
    }

    #[test]
    fn shader_errors_name_stage_file_backend_and_adapter() {
        let info = AdapterInfo {
            name: "Test Adapter".into(),
            backend: "Vulkan".into(),
            ..Default::default()
        };
        for (stage, token) in [
            (ShaderErrorStage::Parse, "parse"),
            (ShaderErrorStage::Module, "module"),
            (ShaderErrorStage::Pipeline, "pipeline"),
        ] {
            let err = RhiError::shader(stage, "scene.wgsl", &info, "detail");
            let msg = err.to_string();
            assert!(msg.contains(token), "{msg}");
            assert!(msg.contains("scene.wgsl"), "{msg}");
            assert!(msg.contains("Vulkan"), "{msg}");
            assert!(msg.contains("Test Adapter"), "{msg}");
            assert!(msg.contains("detail"), "{msg}");
        }
    }

    #[test]
    fn invalid_wgsl_and_missing_entry_points_report_module_stage_diagnostics() {
        let Some(device) = test_device() else { return };
        let info = device.adapter_info();
        // Invalid WGSL: the validation error is captured through the error
        // scope (no panic) and names stage, file, backend and adapter.
        let err = device
            .create_shader(&rhi::ShaderDesc {
                label: "broken.wgsl".into(),
                source: rhi::ShaderSource::Wgsl("not valid wgsl at all".to_string()),
            })
            .expect_err("invalid WGSL must fail");
        let msg = err.to_string();
        assert!(msg.contains("module"), "{msg}");
        assert!(msg.contains("broken.wgsl"), "{msg}");
        assert!(msg.contains(&info.backend), "{msg}");
        assert!(msg.contains(&info.name), "{msg}");

        // SPIR-V source without entry point metadata is refused up front.
        let err = device
            .create_shader(&rhi::ShaderDesc {
                label: "no-entry.wgsl".into(),
                source: rhi::ShaderSource::SpirV {
                    words: Vec::new(),
                    entry_points: Vec::new(),
                    fallback_wgsl: None,
                },
            })
            .expect_err("empty entry point metadata must fail");
        let msg = err.to_string();
        assert!(msg.contains("module"), "{msg}");
        assert!(msg.contains("no-entry.wgsl"), "{msg}");
        assert!(msg.contains(&info.backend), "{msg}");
        assert!(msg.contains(&info.name), "{msg}");
    }
}
