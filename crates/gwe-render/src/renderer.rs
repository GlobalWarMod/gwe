//! Multi-view renderer: builds a `FrameGraph` per view, encodes views in
//! parallel (rayon) into separate `CommandEncoder`s and submits them together.

mod cloud_history;
mod submission;
mod water_mesh;
mod snow_mesh;
mod breath;
pub use submission::{PassGeometry, ResidentGeometry, SubmittedGeometry};

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_rhi as rhi;
use gwe_rhi::{
    BindGroup, BindGroupDesc, BindGroupEntry, BindGroupLayout, BindGroupLayoutDesc,
    BindGroupLayoutEntry, BindingResource, BindingType, BlendMode, Buffer, BufferDesc, BufferUsage,
    ColorAttachment, ColorTargetState, CommandEncoder, CompareFunction, CullMode, DepthAttachment,
    DepthStencilDesc, Device, Format, FragmentState, GpuTimers, IndexFormat,
    LoadOpColor, LoadOpDepth, PipelineDesc, PrimitiveDesc, RenderPassDesc, RenderPassEncoder,
    RenderPipeline as Pipeline, RhiError, Sampler, SamplerDesc, Shader, ShaderDesc,
    ShaderStages, StoreOp, SurfaceFrame, TextureDesc, TextureMipData, TextureResource,
    TextureUsage, TextureView,
    VertexAttribute, VertexBufferLayout, VertexFormat, VertexState, VertexStepMode,
};

use crate::frame_bits::ActiveMask;
use crate::gpu_marks::{GpuMarkAccounting, GpuMarksReport, MarkSlot};
use crate::framegraph::{
    AttachmentLoad, FrameGraph, PassAttachment, PassNode, PassStore, ResourceKind, TransientPool,
};
use crate::scene::{
    checker_texture_rgba8, cube_mesh, ground_transform, scene_objects, DEPTH_FORMAT,
    OFFSCREEN_COLOR_FORMAT, VERTEX_STRIDE,
};
use crate::environment::Environment;
use crate::cutaway::{CutawaySettings, CutPoint, CUTAWAY_UNIFORM_BYTES};
use crate::clouds::{
    CloudMode, CloudProfile, CloudSettings, CloudWeather, CLOUD_UNIFORM_BYTES,
};
use crate::shadow::{
    compute_shadow_cascades, pack_shadow_uniform, ShadowSettings, TonemapSettings,
    MAX_SHADOW_CASCADES, SHADOW_BATCH_UNIFORM_BYTES, SHADOW_PASS_UNIFORM_BYTES,
    SHADOW_UNIFORM_BYTES,
};
use crate::shader_files::{shader_source, VARS_NONE, VARS_SHADOW_1, VARS_SHADOW_2, VARS_SKY};
use crate::shaders::{LIGHT_UNIFORM_BYTES, WATER_UNIFORM_BYTES};

// Three thermal bands, surface controls and at most 16 local fractures.
const ICE_MARKS: usize = 16;
const ICE_FLOATS: usize = 8 + 4 * ICE_MARKS;
const ICE_BYTES: u64 = (ICE_FLOATS * 4) as u64;
use crate::sky::{
    pack_sky_uniform_ex, SkySettings, WeatherDay, SKY_UNIFORM_BYTES, SKY_UNIFORM_FLOATS,
};
use crate::hud_skinned::{HudLayer, HudSkinnedGpu, HudSkinnedStats, HudUploadContext, WeaponAttachment};
use crate::skinned::{
    check_skin_palette, grow_skinned_capacity, skin_batch_bytes, SkinnedInstance, SkinnedMaterial,
    SkinnedMesh, SkinnedStats, SKIN_MATRIX_BYTES, SKIN_VERTEX_STRIDE,
};
use crate::ui::{UiDrawCmd, UiFrame, UI_VERTEX_STRIDE};
use crate::view::{default_views, RenderView, ViewId};
use crate::bullet_fx::{
    BulletFx, BulletFxSettings, ImpactFx, MuzzleFlash, Tracer, BULLET_FX_MAX_QUADS,
    BULLET_FX_UNIFORM_BYTES, BULLET_FX_VERTEX_STRIDE,
};
use crate::laser_dot::{build_laser_dot_vertices, LaserDot, LASER_DOT_VERTEX_BYTES};
use crate::weather_fx::{
    apply_weather_fx_keys, build_fx_vertices, flash_at, FxCamera, FlashState, WeatherFxSettings,
    BOLT_COLOR, FX_MAX_QUADS, FX_UNIFORM_BYTES, FX_VERTEX_STRIDE,
};
use crate::weather_visual::{
    build_rain_vertices_visual, pack_env_uniform, rain_layer_quads, WeatherVisualSettings,
    ENV_UNIFORM_BYTES,
};
use crate::water::{
    publish_water_status, water_wave_params, WaterMode, WaterStatus, WATER_DEPTH_UNIFORM_BYTES,
    WATER_UNIFORM_FLOATS,
};
use crate::world::{
    MaterialBatch, WorldBlendMode, WorldBumpEncoding, WorldDrawRange, WorldMesh, WorldStats,
    WorldTexture, WORLD_NO_TEXTURE, WORLD_VERTEX_FLOATS, WORLD_VERTEX_STRIDE,
};
use crate::details_render::{DetailDraw, DetailInstanceGpu, DetailMesh, DetailsStats};
use crate::world_ranges::{
    legacy_to_batch_ranges, material_flags as range_material_flags, BatchEntry, RangeResolver,
    ResolvedList, WorldBatchRange,
};

#[cfg(feature = "visibility-tests")]
#[path = "visibility_probe.rs"]
pub mod visibility_probe;

#[path = "floor_probes.rs"]
mod floor_probes;
#[path = "rt_objects.rs"]
mod rt_objects;
#[path = "scope_material.rs"]
mod scope_material;
use floor_probes::FloorProbes;

fn skin_tint(
    world: Option<&WorldGpu>,
    env: &Environment,
    inst: &SkinnedInstance<'_>,
    underground: bool,
) -> [f32; 4] {
    if let Some(probes) = world.and_then(|w| w.floor_probes.as_ref()) {
        return probes.tint(inst.model.w_axis.truncate(), inst.tint, env, underground);
    }
    let mut tint = inst.tint;
    tint[3] = tint[3].max(0.0);
    tint
}

/// Maximum number of rain streak quads per frame (`dxRainRender.cpp`
/// `max_desired_items`).
pub const RAIN_MAX_QUADS: usize = 2500;
/// Rain streak spawn disc radius around the camera in metres (`source_radius`).
pub const RAIN_SOURCE_RADIUS: f32 = 12.5;
/// Height of the rain source plane above the camera (`source_offset`).
pub const RAIN_SOURCE_OFFSET: f32 = 40.0;
/// Rain streak length at full density (`drop_length`).
pub const RAIN_DROP_LENGTH: f32 = 5.0;
/// Rain streak width in metres (`drop_width`).
pub const RAIN_DROP_WIDTH: f32 = 0.30;
/// Floats per rain vertex: `pos.xyz` (3) + `uv` (2) + `color.rgba` (4).
pub(crate) const RAIN_VERTEX_FLOATS: usize = 9;
/// Stride of one rain vertex in bytes.
const RAIN_VERTEX_STRIDE: u32 = (RAIN_VERTEX_FLOATS * 4) as u32;
/// Size of the per-view rain uniform (`RainUniform`: view_proj + params).
const RAIN_UNIFORM_BYTES: u64 = 80;
/// Capacity (quads) of the reusable per-view rain buffers: the single-layer
/// maximum plus room for the second (far veil) layer.
const AUTUMN_LEAF_QUADS: usize = 180;
const RAIN_BUFFER_QUADS: usize = crate::weather_visual::RAIN_TWO_LAYER_MAX_QUADS + AUTUMN_LEAF_QUADS;
/// Sky / cloud textures set by the app (wave 20B): the weather `sky_texture`
/// cube map packed as a 3x2 face atlas ([`gwe_assets_xray`] `dds_cube_atlas`)
/// and the `clouds_texture` 2D layer (`sky\sky_oblaka`). `None` keeps the
/// procedural gradient / no cloud layer.
#[derive(Clone, Debug, Default)]
pub struct SkyTextures {
    pub sky: Option<WorldTexture>,
    pub clouds: Option<WorldTexture>,
}

/// Rain layer parameters of the weather (`--no-rain` / `rain_density` /
/// `rain_color` / wind). `density <= 0` or `enabled == false` draws no rain
/// (0 vertices), leaving the frame identical to a weather without rain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RainSettings {
    pub enabled: bool,
    /// `rain_density`, clamped to `0..=1`.
    pub density: f32,
    /// Linear RGB tint (`rain_color`).
    pub color: [f32; 3],
    /// `wind_velocity` in m/s (tilts the streaks, `drop_max_wind_vel` = 20).
    pub wind_velocity: f32,
    /// `wind_direction` in degrees as written in the weather file.
    pub wind_direction: f32,
}

impl Default for RainSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            density: 0.0,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 0.0,
            wind_direction: 0.0,
        }
    }
}

/// Number of rain streak quads for a `rain_density`
/// (`dxRainRender.cpp`: `floor(0.5 * (1 + factor) * max_desired_items)`,
/// `0` below the epsilon or at density `0`).
pub fn rain_quad_count(density: f32) -> u32 {
    if !density.is_finite() || density <= 1e-4 {
        return 0;
    }
    let d = density.clamp(0.0, 1.0);
    ((0.5 * (1.0 + d) * RAIN_MAX_QUADS as f32).floor() as u32).min(RAIN_MAX_QUADS as u32)
}

/// Deterministic hash of a rain item index (`0..=1`), so the streaks are a
/// pure function of the animation time (no per-frame state, `--fixed-time`
/// reproduces a frame exactly).
fn rain_hash(i: u32, k: u32) -> f32 {
    let mut x = (i as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ ((k as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    ((x >> 11) as f64 / (1u64 << 53) as f64) as f32
}

/// Builds one frame of rain streak quads on the CPU (`dxRainRender.cpp` /
/// `Rain.cpp`): up to [`RAIN_MAX_QUADS`] camera-facing quads spawned in a
/// [`RAIN_SOURCE_RADIUS`] disc [`RAIN_SOURCE_OFFSET`] above the camera,
/// falling at 40..80 m/s along `-Y` tilted up to 10 degrees by the wind,
/// [`RAIN_DROP_LENGTH`] long (scaled by `density/2 + 0.5`) and
/// [`RAIN_DROP_WIDTH`] wide, tinted by `rain_color` with alpha
/// `density/2 + 0.5`.
///
/// `out` receives `quads * 4` vertices of [`RAIN_VERTEX_FLOATS`] floats
/// (`pos.xyz`, `uv`, `color.rgba`); it is cleared first so a staging buffer
/// can be reused across frames without allocating.
pub fn build_rain_vertices(out: &mut Vec<f32>, quads: u32, cam: [f32; 3], time: f32, s: &RainSettings) {
    out.clear();
    if quads == 0 || !s.density.is_finite() || s.density <= 1e-4 || !time.is_finite() {
        return;
    }
    let density = s.density.clamp(0.0, 1.0);
    let factor_visual = density / 2.0 + 0.5;
    let streak = RAIN_DROP_LENGTH * factor_visual;
    let fall_distance = RAIN_SOURCE_OFFSET * 1.25;
    let wind_heading = s.wind_direction.to_radians();
    let k = (s.wind_velocity.max(0.0) / 20.0).clamp(0.0, 1.0);
    let base_pitch = 10f32.to_radians() * k - std::f32::consts::FRAC_PI_2;
    let cone = 3f32.to_radians();
    let color = [
        if s.color[0].is_finite() { s.color[0].max(0.0) } else { 1.0 },
        if s.color[1].is_finite() { s.color[1].max(0.0) } else { 1.0 },
        if s.color[2].is_finite() { s.color[2].max(0.0) } else { 1.0 },
        factor_visual,
    ];
    out.reserve(quads as usize * 4 * RAIN_VERTEX_FLOATS);
    const UV: [[f32; 8]; 2] = [
        [0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0],
        [1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0],
    ];
    for i in 0..quads {
        // Spawn point in the disc around the camera.
        let angle = rain_hash(i, 1) * std::f32::consts::TAU;
        let dist = rain_hash(i, 2).sqrt() * RAIN_SOURCE_RADIUS;
        let x = dist * angle.cos();
        let z = dist * angle.sin();
        // Fall direction: down, tilted to the wind heading + 3 degree cone.
        let heading = wind_heading + (rain_hash(i, 3) * 2.0 - 1.0) * cone;
        let pitch = base_pitch + (rain_hash(i, 4) * 2.0 - 1.0) * cone;
        let cp = pitch.cos();
        let d = [cp * heading.cos(), pitch.sin(), cp * heading.sin()];
        let speed = 40.0 + 40.0 * rain_hash(i, 5);
        // Birth point (`Rain.cpp` `Born`): `x, source_offset, z` shifted back
        // along the fall direction so drops drift into the camera disc.
        let birth = [
            cam[0] + x - d[0] * RAIN_SOURCE_OFFSET,
            cam[1] + RAIN_SOURCE_OFFSET,
            cam[2] + z - d[2] * RAIN_SOURCE_OFFSET,
        ];
        // Travel along D: cycle of `fall_distance` metres (`speed * life`).
        let phase = rain_hash(i, 6);
        let travel = ((time * speed / fall_distance + phase).rem_euclid(1.0)) * fall_distance;
        let head = [
            birth[0] + d[0] * travel,
            birth[1] + d[1] * travel,
            birth[2] + d[2] * travel,
        ];
        let trail = [
            head[0] - d[0] * streak,
            head[1] - d[1] * streak,
            head[2] - d[2] * streak,
        ];
        // Camera-facing side vector: cross(view direction, drop direction).
        let mid = [
            (head[0] + trail[0]) * 0.5 - cam[0],
            (head[1] + trail[1]) * 0.5 - cam[1],
            (head[2] + trail[2]) * 0.5 - cam[2],
        ];
        let ml = (mid[0] * mid[0] + mid[1] * mid[1] + mid[2] * mid[2]).sqrt();
        let cam_dir = if ml > 1e-6 {
            [mid[0] / ml, mid[1] / ml, mid[2] / ml]
        } else {
            [0.0, 0.0, 1.0]
        };
        let side = [
            cam_dir[1] * d[2] - cam_dir[2] * d[1],
            cam_dir[2] * d[0] - cam_dir[0] * d[2],
            cam_dir[0] * d[1] - cam_dir[1] * d[0],
        ];
        let sl = (side[0] * side[0] + side[1] * side[1] + side[2] * side[2]).sqrt().max(1e-6);
        let w = RAIN_DROP_WIDTH / sl;
        let side = [side[0] * w, side[1] * w, side[2] * w];
        let uv = &UV[if rain_hash(i, 7) > 0.5 { 1 } else { 0 }];
        let corners = [
            [trail[0] - side[0], trail[1] - side[1], trail[2] - side[2]],
            [trail[0] + side[0], trail[1] + side[1], trail[2] + side[2]],
            [head[0] - side[0], head[1] - side[1], head[2] - side[2]],
            [head[0] + side[0], head[1] + side[1], head[2] + side[2]],
        ];
        for (c, p) in corners.iter().enumerate() {
            out.extend_from_slice(&[
                p[0], p[1], p[2], uv[c * 2], uv[c * 2 + 1], color[0], color[1], color[2], color[3],
            ]);
        }
    }
}
#[derive(Clone, Copy, Default)]
struct Snowfall {
    fraction: f32,
    particles: f32,
}

impl Snowfall {
    fn liquid_fraction(self) -> f32 {
        1.0 - self.fraction
    }

    fn quad_counts(self, base_quads: u32, layers: u8) -> (u32, u32, u32) {
        let (full_near, full_far) = rain_layer_quads(base_quads, layers);
        let budget = full_near + full_far;
        if self.fraction == 0.0 {
            return (base_quads, budget, 0);
        }
        let liquid_base = (base_quads as f32 * self.liquid_fraction()).round() as u32;
        let (near, far) = rain_layer_quads(liquid_base, layers);
        let rain = near + far;
        let snow = ((budget - rain) as f32 * self.particles).round() as u32;
        (liquid_base, rain, snow)
    }
}

fn pack_tree_wind(weather: RainSettings, time: f32, strength: f32) -> [f32; 4] {
    if strength <= 0.0 || weather.wind_velocity <= 0.0
        || !weather.wind_velocity.is_finite() || !weather.wind_direction.is_finite()
    {
        return [0.; 4];
    }
    let (z, x) = weather.wind_direction.to_radians().sin_cos();
    let amplitude = 0.48 * strength * (weather.wind_velocity / 20.0).min(1.0);
    [x, z, amplitude, time]
}

fn append_snow_vertices(out: &mut Vec<f32>, quads: u32, eye: Vec3, time: f32, weather: &RainSettings) {
    // Tile a world-space volume around each eye. Fading the tile edges keeps
    // flakes stationary in world space when walking and hides the recycled copies.
    let volume = Vec3::new(30.0, 18.0, 30.0);
    let half = volume * 0.5;
    let wind = if weather.wind_direction.is_finite() && weather.wind_velocity.is_finite() {
        let (z, x) = weather.wind_direction.to_radians().sin_cos();
        Vec3::new(x, 0.0, z) * (weather.wind_velocity.clamp(0.0, 20.0) * 0.07)
    } else {
        Vec3::ZERO
    };
    out.reserve(quads as usize * 4 * RAIN_VERTEX_FLOATS);
    for i in 0..quads {
        let speed = 0.55 + 0.85 * rain_hash(i, 22);
        let life = volume.y / speed;
        let age = (time + life * rain_hash(i, 23)).rem_euclid(life);
        let phase = age / life;
        let sway = time * (0.75 + 0.45 * rain_hash(i, 24)) + rain_hash(i, 25) * std::f32::consts::TAU;
        let (sin, cos) = sway.sin_cos();
        let world = Vec3::new(rain_hash(i, 26) * volume.x, -age * speed, rain_hash(i, 27) * volume.z)
            + wind * age + Vec3::new(sin * 0.21, 0.04 * sin, cos * 0.17);
        let offset = world - eye + half;
        let local = Vec3::new(
            offset.x.rem_euclid(volume.x),
            offset.y.rem_euclid(volume.y),
            offset.z.rem_euclid(volume.z),
        ) - half;
        let edge = (1.0 - (local.abs() / half).max_element()) * 4.0;
        let birth = phase.min(1.0 - phase) * 22.0;
        let near = (local.length() - 0.30) * 1.5;
        let alpha = (0.60 + 0.35 * rain_hash(i, 28))
            * edge.clamp(0.0, 1.0) * birth.clamp(0.0, 1.0) * near.clamp(0.0, 1.0);
        let center = eye + local;
        let normal = local.normalize_or_zero();
        let normal = if normal == Vec3::ZERO { Vec3::Z } else { normal };
        let axis = if normal.y.abs() > 0.99 { Vec3::Z } else { Vec3::Y };
        let right = axis.cross(normal).normalize_or_zero();
        let size = rain_hash(i, 29);
        let radius = 0.020 + 0.047 * size * size;
        let up = normal.cross(right) * radius;
        let right = right * radius;
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let pos = center + right * (2.0 * u - 1.0) + up * (2.0 * v - 1.0);
            out.extend_from_slice(&[pos.x, pos.y, pos.z, u - 2.0, v, 0.94, 0.97, 1.0, alpha]);
        }
    }
}

fn append_autumn_leaf_vertices(
    out: &mut Vec<f32>,
    quads: u32,
    eye: Vec3,
    time: f32,
    weather: &RainSettings,
) {
    let volume = Vec3::new(21.0, 12.0, 21.0);
    let half = volume * 0.5;
    let wind = if weather.wind_direction.is_finite() && weather.wind_velocity.is_finite() {
        let (z, x) = weather.wind_direction.to_radians().sin_cos();
        Vec3::new(x, 0.0, z) * (0.28 + weather.wind_velocity.clamp(0.0, 20.0) * 0.12)
    } else {
        Vec3::ZERO
    };
    out.reserve(quads as usize * 4 * RAIN_VERTEX_FLOATS);
    for i in 0..quads {
        let sample = |salt| rain_hash(i, salt);
        let speed = 0.45 + 0.75 * sample(30);
        let lifetime = volume.y / speed;
        let age = (time + lifetime * sample(31)).rem_euclid(lifetime);
        let phase = age / lifetime;
        let (sway, crosswind) =
            (time * (1.3 + sample(32)) + std::f32::consts::TAU * sample(33)).sin_cos();
        let world = Vec3::new(sample(34) * volume.x, -age * speed, sample(35) * volume.z)
            + wind * age
            + Vec3::new(0.42 * sway, 0.12 * crosswind, 0.32 * crosswind);
        let offset = world - eye + half;
        let local = Vec3::new(
            offset.x.rem_euclid(volume.x),
            offset.y.rem_euclid(volume.y),
            offset.z.rem_euclid(volume.z),
        ) - half;
        let edge = (1.0 - (local.abs() / half).max_element()) * 4.0;
        let lifetime_fade = phase.min(1.0 - phase) * 16.0;
        let near = (local.length() - 0.35) * 1.7;
        let alpha = edge.clamp(0.0, 1.0) * lifetime_fade.clamp(0.0, 1.0) * near.clamp(0.0, 1.0);
        let center = eye + local;
        let size = 0.045 + 0.073 * sample(36);
        let tumble = glam::Quat::from_euler(
            glam::EulerRot::YXZ,
            time * (0.75 + sample(37)) + std::f32::consts::TAU * sample(38),
            time * (1.0 + sample(39)) + std::f32::consts::TAU * sample(40),
            sway * 0.75,
        );
        let side = tumble * Vec3::X * size;
        let up = tumble * Vec3::Y * size;
        let color = match i % 3 {
            0 => [0.98, 0.62, 0.24],
            1 => [0.88, 0.40, 0.17],
            _ => [1.0, 0.77, 0.31],
        };
        let atlas_tile = (i % 4) as f32 * 2.0;
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let pos = center + side * (2.0 * u - 1.0) + up * (2.0 * v - 1.0);
            out.extend_from_slice(&[
                pos.x, pos.y, pos.z, u - 4.0, v + atlas_tile, color[0], color[1], color[2], alpha,
            ]);
        }
    }
}

/// Size of the per-instance skinned uniform (`model: mat4` + `tint: vec4`).
const SKIN_INSTANCE_UNIFORM_BYTES: u64 = 80;
/// Stride of one per-instance record in the batched skinned instance storage
/// buffer (`model: mat4` + `tint: vec4` = 80 bytes, matches WGSL
/// `BatchInstance`).
const SKIN_INSTANCE_STRIDE: usize = 80;
/// Floats per batched instance record (`model` 16 + `tint` 4).
const SKIN_INSTANCE_FLOATS: usize = SKIN_INSTANCE_STRIDE / 4;
/// Floats per bone matrix in the palette (`mat4` = 16 floats = 64 bytes).
const SKIN_MATRIX_FLOATS: usize = SKIN_MATRIX_BYTES / 4;
/// Column-major floats of `Mat4::IDENTITY`, used to pad short palettes.
const SKIN_IDENTITY_COLS: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0, //
];
/// Size of the shared environment uniform (`EnvironmentUniform`, 144 bytes:
/// historical 64-byte layout + weather visual v2 tail; see
/// [`crate::weather_visual::ENV_UNIFORM_BYTES`]).
/// Size of the tone mapping quad uniform (`TonemapQuadUniform`: rect + tonemap).
const TONEMAP_QUAD_UNIFORM_BYTES: u64 = 32;
/// Size of the per-view batch skinned uniform (`view_proj` + `bones` vec4).
const SKIN_BATCH_UNIFORM_BYTES: u64 = 96;
/// Clear colour of every view (near-black blue).
const CLEAR_BG: [f64; 4] = [0.045, 0.06, 0.09, 1.0];
/// Index of the Primary view in `Renderer::views` (its Composite pass
/// samples the colour targets of the secondary views).
const PRIMARY_VIEW_INDEX: usize = 0;
/// Minimum interval between periodic pipeline cache snapshots (`frame` only
/// copies the blob; the file write runs on the background writer thread).
const PIPELINE_CACHE_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Uploads one [`WorldTexture`] (RGBA8 or block-compressed, with its whole
/// mip chain) to the device in its native format — no CPU decode/copy.
///
/// Block-compressed formats are gated by the device capabilities: an adapter
/// without BC texture support (`Capabilities::bc_textures == false`) gets a
/// named [`RhiError::Unsupported`] error before any GPU resource is created.
pub(crate) fn upload_world_texture(
    device: &dyn Device,
    label: &str,
    t: &WorldTexture,
) -> Result<TextureResource, RhiError> {
    upload_texture_paced(device, label, t, usize::MAX, |_| Ok(()))
}

fn upload_texture_paced(
    device: &dyn Device,
    label: &str,
    t: &WorldTexture,
    chunk: usize,
    mut charge: impl FnMut(usize) -> Result<(), RhiError>,
) -> Result<TextureResource, RhiError> {
    device
        .capabilities()
        .check_texture_format(label, t.format.rhi_format())?;
    let mips_count = t.mips.max(1);
    let desc = TextureDesc {
        label: label.to_string(),
        width: t.width,
        height: t.height,
        format: t.format.rhi_format(),
        usage: TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
        sample_count: 1,
        mip_levels: mips_count,
    };
    let mut mips: Vec<TextureMipData<'_>> = Vec::with_capacity(mips_count as usize);
    for level in 0..mips_count {
        let (w, h, range) = t.mip(level).ok_or_else(|| {
            RhiError::Backend(format!(
                "texture '{label}' has no mip {level} ({} stored)",
                t.mips
            ))
        })?;
        mips.push(TextureMipData {
            level,
            width: w,
            height: h,
            data: &t.data[range],
        });
    }
    if t.data.len() <= chunk {
        charge(t.data.len())?;
        device.create_texture_with_mips(&desc, &mips)
    } else {
        device.create_texture_with_mips_paced(&desc, &mips, chunk, &mut charge)
    }
}

/// Validates a world draw-range list against the uploaded index buffer
/// (`index_count` indices, `texture_count` textures): every range must lie
/// inside the index buffer, be triangle aligned and reference an existing
/// texture. Shared by `set_world_view_ranges` / `set_world_shadow_ranges`.
fn validate_world_ranges(
    ranges: &[WorldDrawRange],
    index_count: usize,
    texture_count: usize,
) -> Result<(), String> {
    for (ri, r) in ranges.iter().enumerate() {
        if !r.is_valid_for(index_count, texture_count) {
            return Err(format!(
                "world draw range {ri} is out of range: indices {} + {} of {index_count}, texture {} of {texture_count}",
                r.index_start, r.index_count, r.texture
            ));
        }
        if r.index_count % 3 != 0 || r.index_start % 3 != 0 {
            return Err(format!(
                "world draw range {ri} {}..{} is not triangle aligned",
                r.index_start,
                r.index_start + r.index_count
            ));
        }
    }
    Ok(())
}

/// GPU timestamp marks reserved per view: start mark, up to
/// `MAX_SHADOW_CASCADES` (4) shadow pass marks, then either the forward
/// Scene / Composite / Ui marks or the deferred GBuffer / Lighting / Sky /
/// Transparent / Composite / Ui marks. A separate start mark after
/// shared cascades keeps optical rendering out of Primary's scene timing.
const GPU_SLOTS_PER_VIEW: u32 = 1 + MAX_SHADOW_CASCADES + 1 + 5 + 2;
/// GBuffer albedo + packed gloss target (`Rgba8UnormSrgb`: colour channels
/// are sRGB encoded so the albedo keeps 8 significant bits; alpha is linear
/// gloss / 256).
const GBUFFER_G0_FORMAT: Format = Format::Rgba8UnormSrgb;
/// GBuffer world-space normal + sun factor target.
const GBUFFER_G1_FORMAT: Format = Format::Rgba16Float;
/// GBuffer static light term + specular factor target.
const GBUFFER_G2_FORMAT: Format = Format::Rgba16Float;
/// Bytes per pixel of the three deferred G-buffer colour targets
/// (`G0` 4 + `G1` 8 + `G2` 8 = 20).
const GBUFFER_COLOR_BYTES_PER_PIXEL: u64 = 20;
/// Bytes added by the persistent deferred depth target (`Depth32Float`).
const GBUFFER_DEPTH_BYTES_PER_PIXEL: u64 = 4;

/// GPU timestamp slots reserved for the present blit pass.
const GPU_PRESENT_SLOTS: u32 = 4;

/// Payload of a FrameGraph pass (interpreted by [`Renderer`]).
#[derive(Clone, Debug)]
pub enum ViewPass {
    /// Depth-only shadow pass of one cascade of one view (before Scene).
    Shadow { view_index: usize, cascade: u32 },
    Scene { view_index: usize },
    /// Deferred-lite G-buffer write (`deffer`): opaque + alpha-test world
    /// batches, test-scene objects and skinned instances write G0/G1/G2 and
    /// the depth buffer (MRT). Transparent materials stay forward.
    GBuffer { view_index: usize },
    /// Deferred-lite full-screen lighting (`accum`): reads the G-buffer, the
    /// depth buffer and the shadow maps and writes the HDR colour target.
    Lighting { view_index: usize },
    /// Deferred-lite procedural sky: drawn after lighting into the loaded
    /// HDR target (`Load`, far-plane depth test).
    Sky { view_index: usize },
    /// Deferred-lite transparent forward world pass (alpha blend / additive)
    /// over the lit HDR target, depth read-only against the G-buffer depth.
    Transparent { view_index: usize },
    /// `high` water: full-screen linear scene-depth copy (`R32Float`, view
    /// depth in metres). Depth cannot be sampled while it is an attachment,
    /// so this tiny pass runs after the opaque/forward scene pass and before
    /// the water surface reads it.
    WaterDepth { view_index: usize },
    /// `high` water forward pass: only the `effects\water` ranges, over the
    /// loaded HDR scene target, depth-tested against the scene depth (no
    /// depth write). Deferred mode draws water inside `Transparent` instead.
    Water { view_index: usize },
    Composite { format: Format },
    Present { format: Format },
    /// UI overlay pass of the Primary view (after Composite, no depth).
    Ui { format: Format },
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
    /// Time spent inside `Device::present` for this frame (ms; `0.0` when the
    /// frame was rendered without a swapchain present or metrics are off).
    pub present_ms: f64,
    pub views: Vec<ViewFrameStat>,
    /// Sum of the GPU pass durations of the last completed timestamped frame
    /// (`0.0` when GPU timings are off).
    pub gpu_frame_ms: f64,
    /// Draw calls issued by this frame (all active views, compositing and the
    /// present blit included).
    pub draw_calls: u32,
    /// Draw calls issued by the UI pass of this frame (subset of `draw_calls`).
    pub ui_draw_calls: u32,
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
    /// Average number of draw calls per frame (all views + compositing).
    pub avg_draw_calls: f64,
    pub views: Vec<ViewStats>,
}

/// GPU pass duration statistics (`avg`/`p95`/`max` in ms) accumulated since
/// [`Renderer::new`]. Empty unless GPU timestamps are active.
#[derive(Clone, Debug)]
pub struct GpuPassStat {
    /// View name (`"Primary"`, `"ScopeLens"`, ..., or `"Present"`).
    pub view: String,
    /// Pass name (`"Scene"`, `"Composite"`, `"PresentBlit"`).
    pub pass: &'static str,
    pub count: u64,
    /// Samples retained for the percentiles (`<= GPU_MAX_SAMPLES`).
    pub samples: usize,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub min_ms: f64,
}

/// Per-frame shadow counters (exposed via [`Renderer::shadow_frame_stat`], the
/// public [`FrameReport`] keeps its existing fields).
#[derive(Clone, Copy, Debug, Default)]
pub struct ShadowFrameStat {
    /// Shadows were enabled and allocated while encoding this frame.
    pub enabled: bool,
    /// Number of cascades per view (`0` when disabled).
    pub cascades: u32,
    /// Shadow map resolution per cascade.
    pub resolution: u32,
    /// Shadow depth passes encoded this frame, counting shared cascades once.
    pub passes: u32,
    /// Draw calls issued by the shadow depth passes.
    pub draw_calls: u32,
    /// Triangles rasterized into the shadow maps.
    pub triangles: u64,
}

/// Selection of the procedural test scene (cube mesh + object ring + ground,
/// `scene.rs`) relative to the loaded world geometry (plan 52 §4.2, §4.5).
///
/// The test geometry used to be drawn (and its uniforms uploaded) in every
/// pass together with a loaded level — up to ~105 extra draw calls per frame
/// with two shadow cascades. It is now explicitly either the level scene or
/// the fallback test scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TestSceneMode {
    /// Draw the test scene only while no world geometry is loaded (default:
    /// `--test-scene` demo, failed level load and headless screenshots keep
    /// it; a loaded level replaces it completely).
    #[default]
    Auto,
    /// Always draw the test scene, also on top of a loaded world (explicit
    /// force; tests and A/B comparisons).
    On,
    /// Never draw the test scene, not even without a world.
    Off,
}

/// Per-frame CPU counters of the procedural test scene (plan 52 §4.2,
/// diagnostics / tests): draws recorded and per-object uniform writes issued
/// in the last encoded frame. A frame with a loaded level reports zeros in
/// `Auto` mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TestSceneFrameStat {
    /// Test scene selected for drawing in the last frame
    /// (`Renderer::test_scene_active`).
    pub active: bool,
    /// Scene-pass per-object uniform writes (`view_proj + model`).
    pub scene_uniform_writes: u32,
    /// Shadow-pass per-object uniform writes (`light view_proj + model`).
    pub shadow_uniform_writes: u32,
    /// Scene / G-buffer test-scene draw calls recorded (all views).
    pub scene_draws: u32,
    /// Shadow-pass test-scene draw calls recorded (all views × cascades).
    pub shadow_draws: u32,
}

/// Accumulator of one GPU pass slot lives in [`crate::gpu_marks`].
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
    draw_calls_sum: u64,
    views: Vec<ViewAcc>,
}

#[allow(dead_code)]
struct QuadGpu {
    rect: [f32; 4],
    uniform: Buffer,
    bind_group: BindGroup,
}

/// Some sights (e.g. ACOG) have transparent padding outside their opaque
/// housing. Find the enclosed window crossing the optical axis. Keep the
/// regular bounded-mask path for reticles that split the lens in two.
fn enclosed_aperture(
    pixels: &[u8],
    w: usize,
    h: usize,
    sx: usize,
    sy: usize,
) -> Option<[usize; 4]> {
    let (cols, rows) = ((w - sx / 2).div_ceil(sx), (h - sy / 2).div_ceil(sy));
    // One opaque sentinel on each side simplifies the four-neighbour walk.
    let stride = cols + 2;
    let mut clear = vec![false; stride * (rows + 2)];
    for (j, y) in (sy / 2..h).step_by(sy).enumerate() {
        for (i, x) in (sx / 2..w).step_by(sx).enumerate() {
            clear[(j + 1) * stride + i + 1] = pixels[4 * (y * w + x) + 3] < 128;
        }
    }
    let mut stack = Vec::new();
    let mut best = None;
    let mut largest = 15;
    for start in stride..clear.len() - stride {
        if !std::mem::take(&mut clear[start]) {
            continue;
        }
        let (mut x0, mut x1, mut y0, mut y1) = (cols, 0, rows, 0);
        let mut count = 0;
        stack.push(start);
        while let Some(k) = stack.pop() {
            let (x, y) = (k % stride - 1, k / stride - 1);
            x0 = x0.min(x);
            x1 = x1.max(x);
            y0 = y0.min(y);
            y1 = y1.max(y);
            count += 1;
            for n in [k - 1, k + 1, k - stride, k + stride] {
                if std::mem::take(&mut clear[n]) {
                    stack.push(n);
                }
            }
        }
        if count <= largest || x0 == 0 || y0 == 0 || x1 + 1 == cols || y1 + 1 == rows {
            continue;
        }
        if x0 > cols / 2 || x1 < cols / 2 || y0 > rows / 2 || y1 < rows / 2 {
            continue;
        }
        // Reject lettering, ornaments and narrow transparent outlines.
        if 2 * count >= (x1 + 1 - x0) * (y1 + 1 - y0) {
            best = Some([x0 * sx + sx / 2, x1 * sx + sx / 2, y0 * sy + sy / 2, y1 * sy + sy / 2]);
            largest = count;
        }
    }
    best
}

/// Standalone scope textures have the same square resolution but different
/// anamorphic apertures. Measure the transparent window once, independently
/// of the dark cross and opaque marks inside it. Sample at most 256² texels.
fn optic_scale(mask: &WorldTexture) -> Option<[f32; 4]> {
    let (w, h) = (mask.width as usize, mask.height as usize);
    if mask.format != crate::world::WorldTextureFormat::Rgba8 || w < 16 || h < 16 {
        return None;
    }
    let pixels = mask.data.get(..w.checked_mul(h)?.checked_mul(4)?)?;
    let (sx, sy) = (w.div_ceil(256), h.div_ceil(256));
    let (mut xmin, mut xmax, mut ymin, mut ymax) = (w, 0usize, h, 0usize);
    let mut count = 0;
    for y in (sy / 2..h).step_by(sy) {
        for x in (sx / 2..w).step_by(sx) {
            if pixels[(y * w + x) * 4 + 3] < 128 {
                xmin = xmin.min(x);
                xmax = xmax.max(x);
                ymin = ymin.min(y);
                ymax = ymax.max(y);
                count += 1;
            }
        }
    }
    if count < 16 {
        return None;
    }
    if xmin < sx || ymin < sy || xmax + sx >= w || ymax + sy >= h {
        [xmin, xmax, ymin, ymax] = enclosed_aperture(pixels, w, h, sx, sy)?;
    }
    let dx = (xmax + sx - xmin) as f32 / w as f32;
    let dy = (ymax + sy - ymin) as f32 / h as f32;
    // A standalone lens must surround the sight axis, not occupy an atlas corner.
    if dx.min(dy) < 0.1 || xmin > w / 2 || xmax < w / 2 || ymin > h / 2 || ymax < h / 2 {
        return None;
    }
    const DIAMETER: f32 = 0.82;
    Some([dx / DIAMETER, dy / DIAMETER, 0.0, 0.0])
}

struct OpticGpu {
    pipeline: Pipeline,
    quad: QuadGpu,
    texture_bytes: u64,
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

/// Keep both allocation identities reserved while the shared handle is live.
/// Arc::make_mut detaches from weak observers before editing CPU pixels.
struct WorldTextureGpu {
    texture: TextureResource,
    _device: std::sync::Weak<dyn Device>,
    _pixels: std::sync::Weak<Vec<u8>>,
}

#[derive(Hash, Eq, PartialEq, Copy, Clone)]
struct WorldTextureKey {
    device: usize,
    pixels: usize,
    width: u32,
    height: u32,
    format: crate::world::WorldTextureFormat,
    mips: u32,
}

impl WorldTextureKey {
    fn new(device: &Arc<dyn Device>, t: &WorldTexture) -> Self {
        Self {
            device: Arc::as_ptr(device) as *const () as usize,
            pixels: Arc::as_ptr(&t.data) as usize,
            width: t.width,
            height: t.height,
            format: t.format,
            mips: t.mips,
        }
    }
}

type SharedTextures = std::collections::HashMap<WorldTextureKey, std::sync::Weak<WorldTextureGpu>>;

fn shared_textures() -> std::sync::MutexGuard<'static, SharedTextures> {
    static INDEX: std::sync::OnceLock<std::sync::Mutex<SharedTextures>> = std::sync::OnceLock::new();
    INDEX.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// One uploaded world material: group 1 bind group (base + lightmap +
/// detail textures and the material uniform) plus the blend mode of its
/// pipeline pass.
struct WorldMaterialGpu {
    /// 16-byte `MaterialUniform` (`{ lmap_mode, detail_scale, blend_code, 0 }`).
    #[allow(dead_code)]
    uniform: Buffer,
    bind_group: BindGroup,
    blend: WorldBlendMode,
    /// `true` = X-Ray water material (`effects\water`, wave 20B): drawn with
    /// the water pipeline while the renderer water branch is enabled.
    water: bool,
}
/// One drawable material range of the world mesh (full material batch).
struct WorldBatchGpu {
    vertex_span: [u32; 2],
    bounds: [f32; 4],
    index_start: u32,
    index_count: u32,
    /// Index into [`WorldGpu::materials`].
    material: u32,
    /// Batch number in the `set_world_batches` slice (source of the direct
    /// `batch -> material` table of [`RangeResolver`]).
    source_batch: u32,
}

#[path = "local_casters.rs"]
mod local_casters;
#[path = "local_maps.rs"]
mod local_maps;
#[path = "local_projection.rs"]
mod local_projection;
#[path = "local_skin.rs"]
mod local_skin;
#[path = "ray_options.rs"]
mod ray_options;
pub use ray_options::RayOptions;
#[path = "ray_budget.rs"]
mod ray_budget;
#[path = "ray_history.rs"]
mod ray_history;

const VISUAL_RT_SOFT: u32 = 1 << 1;
const VISUAL_SSGI: u32 = 1 << 2;
const VISUAL_RT_GI: u32 = 1 << 3;
const VISUAL_RT_REFLECTIONS: u32 = 1 << 4;
const VISUAL_RT_NPC: u32 = 1 << 6;
const VISUAL_RT_TEMPORAL: u32 = 1 << 7;
const VISUAL_RT_TEMPORAL_REACTIVE: u32 = 1 << 9;
const VISUAL_TERRAIN_DETAIL: u32 = 1 << 8;
const VISUAL_TERRAIN_VARIATION: u32 = 1 << 10;
const VISUAL_SKY_HORIZON: u32 = 1 << 11;
const VISUAL_CLOUD_RELIEF: u32 = 1 << 12;
const VISUAL_CLOUD_VOLUME: u32 = 1 << 13;
const VISUAL_SKY_CLEAR: u32 = 1 << 14;
const VISUAL_WATER_CLOUDS: u32 = 1 << 15;
const VISUAL_ENCODE_PRIMARY: u32 = 1 << 16;
const VISUAL_PROBE_CACHE: u32 = 1 << 17;
const VISUAL_RAIN_SHARE: u32 = 1 << 18;
const VISUAL_SHADOW_SHARE: u32 = 1 << 19;
const DEFAULT_VISUAL_FLAGS: u32 = 1
    | VISUAL_RT_NPC
    | VISUAL_TERRAIN_DETAIL
    | VISUAL_SKY_HORIZON
    | VISUAL_CLOUD_RELIEF
    | VISUAL_SKY_CLEAR
    | VISUAL_WATER_CLOUDS
    | VISUAL_PROBE_CACHE
    | VISUAL_RAIN_SHARE
    | VISUAL_SHADOW_SHARE;

// Only world shaders consume these values. Keep primary views above the
// cutaway threshold (0.5) and terrain detail within [0, 1]. Quarter steps
// distinguish the optional variation without changing existing encodings.
fn world_camera_mode(primary: bool, flags: u32) -> f32 {
    let magnitude = if flags & VISUAL_TERRAIN_DETAIL == 0 {
        1.5
    } else if flags & VISUAL_TERRAIN_VARIATION != 0 {
        0.25
    } else {
        0.5
    };
    if primary { 0.5 + magnitude } else { 0.5 - magnitude }
}


#[path = "lamp_blockers.rs"]
mod lamp_blockers;

/// GPU side of the world mesh (static level geometry) uploaded via
/// [`Renderer::set_world`] / [`Renderer::set_world_batches`].
struct WorldGpu {
    snow_field: Option<Arc<crate::snow_field::SnowField>>,
    dynamic: rt_objects::Objects,
    rays: Option<(BindGroupLayout, BindGroup, u32)>,
    blockers: lamp_blockers::Blockers,
    floor_probes: Option<FloorProbes>,
    probe_cache: floor_probes::ProbeCache,
    vb: Buffer,
    ib: Buffer,
    // Keep the RHI buffer alive so its staged initialization reaches the GPU.
    _rain_cover_grid: Buffer,
    // Keep queued uniform writes alive until the first submitted frame.
    _shore: Option<(gwe_rhi::TextureResource, Buffer)>,
    rain_cover_group: BindGroup,
    dynamic_cover: crate::rain_cover::DynamicCover,
    vertex_count: u32,
    index_count: u32,
    /// Size of the largest uploaded material texture (the "primary" one).
    texture_width: u32,
    texture_height: u32,
    /// Total uploaded texture bytes (all mips) and compressed texture count.
    texture_bytes: u64,
    texture_mips: u32,
    compressed_textures: u32,
    /// All uploaded textures (base + lightmap + detail), indexed by the
    /// texture ids of [`MaterialBatch`].
    textures: Vec<Arc<WorldTextureGpu>>,
    /// Per-material group 1 bind groups (base/lightmap/detail + material
    /// uniform), indexed by [`WorldBatchGpu::material`].
    materials: Vec<WorldMaterialGpu>,
    /// Unculled fallback for the water SSR visibility check.
    has_water: bool,
    has_tree_wind: bool,
    water_mesh: water_mesh::Surface,
    /// Material batches in draw order (grouped by base texture).
    batches: Vec<WorldBatchGpu>,
    draw_by_source: Vec<u32>,
    /// Indices of `batches` sorted by `index_start` (legacy range -> batch
    /// lookup; batches cover the index buffer with disjoint ranges).
    batches_by_start: Vec<u32>,
    /// Direct `batch number -> material` table of the published world, stamped
    /// with the world generation (plan 92 R2).
    resolver: RangeResolver,
    /// Reused scratch of the legacy texture-addressed setters
    /// ([`Renderer::set_world_view_ranges`] / [`Renderer::set_world_shadow_ranges`]).
    legacy_scratch: Vec<WorldBatchRange>,
    /// Per-view culled visible ranges (`set_world_view_ranges` /
    /// `set_world_view_batches`): `None` = the view draws all `batches`
    /// (unculled), `Some(list)` = only the ranges of `list` (possibly empty).
    view_ranges: Vec<Option<ResolvedList>>,
    /// An explicit replacement on a normally skipped frame invalidates
    /// that view's published image (e.g. pickup or save restoration).
    refresh_views: Vec<bool>,
    /// Per-view, per-cascade shadow-caster ranges (`set_world_shadow_ranges` /
    /// `set_world_shadow_cascades`): `None` = the cascade's shadow pass draws
    /// the conservative caster set (all opaque world batches), `Some(list)` =
    /// only `list`.
    shadow_ranges: Vec<Vec<Option<ResolvedList>>>,
    /// Per-view `view_proj + identity model` uniform buffers (group 0).
    uniforms: Vec<Buffer>,
    /// Per-view group 0 bind groups.
    view_bind_groups: Vec<BindGroup>,
}

/// Resolves a legacy texture-addressed index range to the batch number of the
/// published batch that contains it. `None` when no batch covers
/// `[start, start + count)` or the batch base texture differs from `texture`
/// (the material is never substituted by the texture id).
fn source_batch_of_range(
    batches: &[WorldBatchGpu],
    batches_by_start: &[u32],
    resolver: &RangeResolver,
    start: u32,
    count: u32,
    texture: u32,
) -> Option<u32> {
    let end = start.checked_add(count)?;
    let pos = batches_by_start.partition_point(|&bi| batches[bi as usize].index_start <= start);
    let bi = *batches_by_start.get(pos.checked_sub(1)?)? as usize;
    let b = &batches[bi];
    if start >= b.index_start && end <= b.index_start.saturating_add(b.index_count) {
        let entry = resolver.batch(b.source_batch)?;
        if entry.texture == texture {
            return Some(b.source_batch);
        }
    }
    None
}

/// GPU side of the skinned mesh and its instances (see
/// [`Renderer::set_skinned_mesh`] / [`Renderer::set_skinned_instances`]).
struct SkinnedGpu {
    geometry: crate::crowd::Geometry,
    /// Shared draw-to-pose indices for all populated views, parts and passes.
    visibility: Option<Buffer>,
    visibility_cap: u64,
    vb: Buffer,
    ib: Buffer,
    vertex_count: u32,
    index_count: u32,
    bones: u32,
    texture_width: u32,
    texture_height: u32,
    /// Per-view `view_proj + identity model` uniform buffers (group 0).
    view_uniforms: Vec<Buffer>,
    /// Per-view group 0 bind groups (view uniform + albedo texture + sampler).
    view_bind_groups: Vec<BindGroup>,
    /// Per-instance `model + tint` uniform buffers (group 1, 80 bytes).
    instance_uniforms: Vec<Buffer>,
    /// Per-instance skinning palette storage buffers (group 1,
    /// `bones * SKIN_MATRIX_BYTES` bytes).
    palettes: Vec<Buffer>,
    /// Per-instance group 1 bind groups (uniform + palette).
    instance_bind_groups: Vec<BindGroup>,

    // --- batched (per LOD and pass) skinned instances ----------------------
    /// Per-view group 0 uniforms (`view_proj` + palette stride, 80 bytes).
    batch_uniforms: Vec<Buffer>,
    /// Per-view group 0 bind groups of the batch pipeline.
    batch_view_bind_groups: Vec<BindGroup>,
    /// Single storage buffer of per-instance `model + tint` (80 bytes each).
    batch_instances: Option<Buffer>,
    /// Single storage buffer of all bone palettes (contiguous per instance).
    batch_palettes: Option<Buffer>,
    /// Group 1 of the batch pipeline (instances, palettes and draw-to-pose indices).
    batch_bind_group: Option<BindGroup>,
    /// Allocated capacities in bytes of the two batch storage buffers.
    batch_instances_cap: u64,
    batch_palettes_cap: u64,
    /// Number of instances currently in the batch (0 = batch disabled).
    batch_instances_count: u32,
    /// Reused CPU staging buffers (no per-frame allocations after warm-up):
    /// one flat `f32` staging buffer per byte-level GPU buffer.
    batch_instances_staging: Vec<f32>,
    batch_palettes_staging: Vec<f32>,
    /// Reused staging bytes of one per-instance palette
    /// (`set_skinned_instances`): cleared and refilled per instance, so the
    /// per-instance upload path does not allocate a palette buffer per call.
    palette_scratch: Vec<u8>,
    /// Material flags (`set_skinned_material`): default `alpha_test = false`
    /// keeps the depth-only shadow casters. Reset to the default when a new
    /// mesh/texture is uploaded, so stale flags never leak across meshes.
    material: SkinnedMaterial,
    /// Group 2 bind group of the alpha-tested shadow pipelines: the skinned
    /// mesh's albedo texture + repeat sampler (`skin_alpha_layout`), created
    /// once per `set_skinned_mesh`. Only bound by the cutout shadow
    /// pipelines; opaque skinned draws never touch it.
    alpha_bind_group: BindGroup,
}

/// One uploaded UI texture kept alive alongside its group 0 bind group.
struct UiTextureGpu {
    #[allow(dead_code)]
    texture: TextureResource,
}

/// GPU side of the UI pass: uploaded textures, per-texture bind groups,
/// persistent vertex/index buffers (grown only when needed) and the resolved
/// draw list of the current frame.
struct UiGpu {
    texture_revision: u64,
    textures: Vec<UiTextureGpu>,
    texture_bind_groups: Vec<BindGroup>,
    vb: Option<Buffer>,
    vb_cap: u64,
    ib: Option<Buffer>,
    ib_cap: u64,
    /// CPU staging reused across updates (never reallocated for equal sizes).
    vb_staging: Vec<u8>,
    ib_staging: Vec<u8>,
    /// Resolved draw commands of the current frame.
    frame: Option<UiGpuFrame>,
}

struct UiGpuFrame {
    #[allow(dead_code)]
    vertex_count: u32,
    #[allow(dead_code)]
    index_count: u32,
    /// Vertices drawn through the SDF rounded-rectangle branch (`mode = 3`).
    #[allow(dead_code)]
    sdf_vertices: u32,
    cmds: Vec<UiDrawCmd>,
}

impl UiGpu {
    fn new() -> Self {
        Self {
            textures: Vec::new(),
            texture_revision: 0,
            texture_bind_groups: Vec::new(),
            vb: None,
            vb_cap: 0,
            ib: None,
            ib_cap: 0,
            vb_staging: Vec::new(),
            ib_staging: Vec::new(),
            frame: None,
        }
    }
}

/// GPU side of the sky pass: per-view uniform buffer (`SkyUniform`, 208
/// bytes) and group 0 bind group (sky uniform + environment + sky atlas /
/// clouds texture + samplers, wave 20B).
struct SkyGpu {
    uniforms: Vec<Buffer>,
    bind_groups: Vec<BindGroup>,
    /// 1x1 white texture bound for the sky atlas / clouds layer while the
    /// weather supplies none (`sky_params.y/z` then keep the gradient).
    fallback: TextureResource,
    /// Weather `sky_texture` cube atlas (3x2 faces) and `clouds_texture`.
    sky_texture: Option<TextureResource>,
    clouds_texture: Option<TextureResource>,
    event: EventSky,
}

#[derive(Default)]
struct EventSky {
    names: [String; 2],
    next: Option<TextureResource>,
    blend: f32,
    phase: f32,
}

impl SkyGpu {
    // When one DDS is missing, keep the other for the whole interval.
    fn atlas(&self) -> Option<&TextureResource> {
        self.sky_texture.as_ref().or(self.event.next.as_ref())
    }
}

/// GPU side of the cloud layer system (wave 21, `clouds.rs`): the 256x256
/// procedural noise tile (256 KB, uploaded once) and one `CloudUniform`
/// (256 bytes) per view, shared by the sky pass (group 0 binding 6) and the
/// per-view shadow group (bindings 5/6/7 = uniform, noise, repeat sampler).
struct CloudsGpu {
    /// Tileable `R` domes / `G` smooth FBM / `B` fine / `A` ridged noise.
    noise: TextureResource,
    /// Per-view `CloudUniform` (written in `encode_view`).
    uniforms: Vec<Buffer>,
}

/// GPU side of the rain layer (wave 20B): one reusable vertex buffer of
/// [`RAIN_MAX_QUADS`] quads per view (each view's streak cloud is built
/// around that view's own camera), one index buffer, the streak texture plus
/// the built-in procedural fallback, and the per-view uniforms
/// (`RainUniform`: view_proj + params).
struct RainGpu {
    /// Frame-local index of the actual vertex buffer for each view.
    sources: Vec<usize>,
    /// Per-view vertex buffers (`views[vi]` owns `vbs[vi]`).
    vbs: Vec<Buffer>,
    ib: Buffer,
    /// Streak texture currently bound in `bind_groups`.
    texture: TextureResource,
    /// Built-in procedural streak texture restored by
    /// `set_rain_texture(None)`.
    fallback: TextureResource,
    leaf_texture: TextureResource,
    /// `true` while `texture` is an app-supplied texture (not `fallback`).
    custom_texture: bool,
    uniforms: Vec<Buffer>,
    bind_groups: Vec<BindGroup>,
    /// CPU staging reused every frame (no per-frame allocation).
    staging: Vec<f32>,
    /// Little-endian byte form of `staging` (reused upload buffer).
    staging_bytes: Vec<u8>,
    /// Quads written for the current frame (`0` = no rain draw).
    quads: u32,
}

/// GPU side of the weather effects v2 (plan 38 §2): one additive vertex
/// buffer per view (bolt + flare quads built on the CPU in
/// `prepare_weather_fx`), one `FxUniform` (`view_proj` + reserved params)
/// per view and its bind group; the index buffer is the rain one.
struct FxGpu {
    /// Per-view vertex buffers (`views[vi]` owns `vbs[vi]`).
    vbs: Vec<Buffer>,
    /// Shared quad index buffer (`0,1,2, 2,1,3` per quad).
    ib: Buffer,
    /// Per-view `FxUniform` (80 bytes).
    uniforms: Vec<Buffer>,
    /// Per-view group 0 bind groups.
    bind_groups: Vec<BindGroup>,
    /// CPU staging reused every frame (no per-frame allocation).
    staging: Vec<f32>,
    /// Little-endian byte form of `staging` (reused upload buffer).
    staging_bytes: Vec<u8>,
    /// Quads built for the current frame, per view (`0` = no FX draw).
    view_quads: Vec<u32>,
}

/// GPU side of the bullet visual FX layer (`bullet_fx.wgsl`): one shared
/// vertex buffer of [`BULLET_FX_MAX_QUADS`] quads per view (camera-facing
/// tracer ribbons + muzzle flash / impact billboards built on the CPU for
/// that view), one per-view uniform (80 bytes, shared `fx_layout`) and its
/// bind group; the index buffer is the shared quad one.
struct BulletFxGpu {
    /// Per-view vertex buffers (`views[vi]` owns `vbs[vi]`).
    vbs: Vec<Buffer>,
    /// Shared quad index buffer (`0,1,2, 2,1,3` per quad).
    ib: Buffer,
    /// Per-view `BulletFxUniform` (80 bytes).
    uniforms: Vec<Buffer>,
    /// Per-view group 0 bind groups.
    bind_groups: Vec<BindGroup>,
    /// CPU staging reused every frame (no per-frame allocation).
    staging: Vec<f32>,
    /// Little-endian byte form of `staging` (reused upload buffer).
    staging_bytes: Vec<u8>,
    /// Quads built for the current frame, per view (`0` = no draw call).
    view_quads: Vec<u32>,
    /// Alpha-blended tail of each view's vertex buffer.
    dust_quads: Vec<u32>,
}
/// GPU side of the laser dot glow layer (`laser_dot.rs`): one single-quad
/// vertex buffer (4 vertices, 176 B), one `BulletFxUniform` (80 B) for the
/// Primary view and its bind group (shared `fx_layout`). Drawn through the
/// existing `bullet_fx_pipeline` in the Primary view only.
struct LaserDotGpu {
    /// Single-quad vertex buffer (`LASER_DOT_VERTEX_BYTES`).
    vb: Buffer,
    /// `BulletFxUniform` of the Primary view.
    uniform: Buffer,
    /// Group 0 bind group of `uniform` (shared `fx_layout`).
    bind_group: BindGroup,
    /// CPU staging reused every frame (no per-frame allocation).
    staging: Vec<f32>,
    /// Little-endian byte form of `staging` (reused upload buffer).
    staging_bytes: Vec<u8>,
    /// Quads built for the current frame (`0` = no draw call).
    quads: u32,
}

/// Hourly weather cycle state (`--weather-cycle`): the 24-hour weather file
/// resampled at the animation clock (`Renderer::set_time`).
struct WeatherCycleGpu {
    /// Per-hour samples (`crate::sky::WeatherDay`).
    day: WeatherDay,
    /// Seconds of animation time per full game day (`> 0`).
    seconds_per_day: f32,
    /// Environment before the weather drove the fog (the cycle re-applies the
    /// fog colour / density on top of this base every frame).
    base_env: Environment,
    /// Sky pass enabled (flag `--sky`), preserved across hours.
    sky_enabled: bool,
    /// Cloud layer enabled (flag `--clouds` / `--no-clouds`).
    clouds_enabled: bool,
    /// Rain layer enabled (flag `--rain` / `--no-rain`).
    rain_enabled: bool,
    /// Raw `flares.ltx` text used to re-resolve the hourly `flares` section
    /// name when the cycle crosses to another hour (`None` = keep the startup
    /// flare section).
    flares_ltx: Option<String>,
}

/// GPU side of the cascaded shadow maps (CSM): per-view sampling uniforms and
/// bind groups, cached cascade depth textures (reallocated only when the
/// resolution / cascade count changes) and the per-(view, cascade) depth-pass
/// uniform buffers + bind groups.
struct ShadowGpu {
    /// 1x1 depth texture bound while no cascade maps are allocated yet.
    #[allow(dead_code)]
    dummy_depth: TextureResource,
    /// Per-view sampling uniform (`ShadowUniform`, 320 bytes).
    sample_uniforms: Vec<Buffer>,
    /// Per-view shadow sampling bind group (uniform + 4 cascade depth maps).
    sample_bind_groups: Vec<BindGroup>,
    /// Per-view cascade depth maps `[view][cascade]`; empty while never enabled.
    cascade_textures: Vec<Vec<TextureResource>>,
    /// Allocation key `(resolution, cascades)` of `cascade_textures`.
    alloc: Option<(u32, u32)>,
    /// Per-(view, cascade) uniform + bind group for the static shadow pass
    /// (`light view_proj`, identity model).
    world_pass_uniforms: Vec<Vec<Buffer>>,
    world_pass_bgs: Vec<Vec<BindGroup>>,
    /// Per-(view, cascade, object) uniform + bind group for the test-scene
    /// cubes in the shadow pass (`light view_proj`, object model).
    object_pass_uniforms: Vec<Vec<Vec<Buffer>>>,
    object_pass_bgs: Vec<Vec<Vec<BindGroup>>>,
    /// Per-(view, cascade) group 0 of the per-instance skinned shadow pass.
    skin_pass_uniforms: Vec<Vec<Buffer>>,
    skin_pass_bgs: Vec<Vec<BindGroup>>,
    /// Per-(view, cascade) group 0 of the batched skinned shadow pass.
    batch_pass_uniforms: Vec<Vec<Buffer>>,
    batch_pass_bgs: Vec<Vec<BindGroup>>,
}

struct ViewEncoded {
    submitted: Vec<PassGeometry>,
    /// Index of the view in `Renderer::views` (the frame report reads the
    /// view name from there; no per-frame `String` clone here).
    view_index: usize,
    id: ViewId,
    commands: gwe_rhi::FinishedCommands,
    shadow_prefix: Option<gwe_rhi::FinishedCommands>,
    build_ms: f64,
    encode_ms: f64,
    /// Draw calls recorded for this view (scene + compositing + shadow).
    draw_calls: u32,
    /// Shadow depth-pass draw calls of this view (subset of `draw_calls`).
    shadow_draw_calls: u32,
    /// Shadow depth-pass triangles (rasterized twice) of this view.
    shadow_triangles: u64,
}

/// Single-pass draw statistics of one view (plan 92 R3).
#[derive(Clone, Copy, Debug, Default)]
struct ViewDrawCounts {
    /// Total draw calls of the view (scene + compositing + shadow).
    total: u32,
    /// Shadow depth-pass draw calls (subset of `total`).
    shadow_draw_calls: u32,
    /// Shadow depth-pass triangles (rasterized twice).
    shadow_triangles: u64,
}

/// Deferred-lite GBuffer pipelines (`deffer` shader variants + the full-screen
/// `accum` lighting pass). Created lazily by [`Renderer::set_deferred`].
struct GbPipelines {
    /// World opaque / alpha-test batches -> G0/G1/G2.
    world: Pipeline,
    /// Test-scene objects -> G0/G1/G2.
    scene: Pipeline,
    /// Skinned instances (per-instance bind groups) -> G0/G1/G2.
    skin: Pipeline,
    /// Batched skinned instances (one draw call) -> G0/G1/G2.
    skin_batch: Pipeline,
    light_layout: BindGroupLayout,
    ordinary: LightingPipelines,
    gtao: Option<LightingPipelines>,
}

struct LightingPipelines {
    /// Full-screen lighting pass (G-buffer + depth + CSM -> HDR colour).
    lighting: Pipeline,
    /// Optional for older loose shaders that only export fs_main.
    lighting_bounce: Option<Pipeline>,
    gather: Option<ray_options::Gather>,
}

/// Per-view G-buffer targets + the lighting pass group 0 resources. Allocated
/// once (view size is fixed at renderer construction), reused every frame:
/// no per-frame allocation.
struct GbTargetGpu {
    width: u32,
    height: u32,
    /// `G0`: albedo (sRGB) + gloss / 256.
    g0: TextureResource,
    /// `G1`: world-space normal + sun factor.
    g1: TextureResource,
    /// `G2`: static light term + specular factor.
    g2: TextureResource,
    /// Persistent `Depth32Float` depth buffer (render attachment in the
    /// GBuffer pass, sampled in the lighting pass, read-only depth test in the
    /// sky / transparent passes).
    depth: TextureResource,
    /// Per-view `LightUniform` (inverse view-projection, view matrix, camera
    /// position, clear colour, target size).
    local: local_maps::Maps,
    light_uniform: Buffer,
    /// Lighting pass group 0: uniform + environment + G0/G1/G2 + depth.
    light_bind_group: BindGroup,
    light_desc: BindGroupDesc,
}

impl GbTargetGpu {
    /// GPU bytes of the three colour targets + depth of this view.
    fn bytes(&self) -> u64 {
        let px = self.width as u64 * self.height as u64;
        px * (GBUFFER_COLOR_BYTES_PER_PIXEL + GBUFFER_DEPTH_BYTES_PER_PIXEL)
    }
}

/// Inputs a complete `high` water set is built for: the per-view target
/// sizes, the scene depth source (`deferred` G-buffer depth vs. the persistent
/// forward depth) and a counter bumped whenever the shared sky atlas /
/// `water_normal` binding changes. A built set records its generation; a
/// mismatch with the current one triggers a rebuild at the next frame
/// boundary (plan 68 §7 W1).
#[derive(Clone, Debug, PartialEq, Eq)]
struct WaterGeneration {
    /// `(width, height)` of every view target the set has resources for.
    sizes: Vec<(u32, u32)>,
    /// `true` = deferred-lite scene depth (G-buffer depth), `false` = forward
    /// persistent scene depth target.
    deferred: bool,
    /// Optional primary-view HDR snapshot and SSR pipeline pair.
    ssr: bool,
    water_rt: bool,
    water_rt_debug: bool,
    /// Shared binding counter (sky, water normal and G-buffer depth).
    bindings: u64,
}

struct WaterPipelines {
    pipeline: Pipeline,
    depth_copy_pipeline: Pipeline,
    layout: BindGroupLayout,
    depth_copy_layout: BindGroupLayout,
}

struct WaterRayGpu {
    pipeline: Pipeline,
    group: BindGroup,
}

struct WaterSsrGpu {
    ray: Option<WaterRayGpu>,
    clouds: BindGroup,
    opaque: TextureResource,
    pipelines: WaterPipelines,
    depth_group: BindGroup,
    water_group: BindGroup,
}

/// GPU side of the `high` ("GWE water v2") water branch: one complete set of
/// shaders / pipelines / per-view depth copies / forward depths / bind groups
/// for one [`WaterGeneration`]. Built in a temporary object and installed at
/// the frame boundary by [`Renderer::prepare_water_high`]; a failed build
/// leaves the working configuration active. Replaced sets are retired until
/// the frame boundary after next so in-flight GPU work never references freed
/// objects.
struct WaterHighGpu {
    /// A set replaced before its first submission has no in-flight readers.
    submitted_once: bool,
    ssr: Option<WaterSsrGpu>,
    /// Water surface pipeline (`fs_main` of `water_high_wgsl`): group 0 =
    /// world view + environment, 1 = level material, 2 = shadow group
    /// (unused, bound by the pass), 3 = `water_high_layout`.
    pipeline: Pipeline,
    /// Full-screen linear-depth copy pipeline (`R32Float` output).
    depth_copy_pipeline: Pipeline,
    /// Per-view `DepthCopyUniform` (`view_proj` + `inv_view_proj`, 128 B).
    depth_copy_uniforms: Vec<Buffer>,
    /// Per-view group 0 of the depth-copy pass.
    depth_copy_bind_groups: Vec<BindGroup>,
    /// Per-view group 3 of the water surface pipeline.
    water_bind_groups: Vec<BindGroup>,
    /// Per-view linear depth copies (`R32Float`, scene view depth in metres).
    depth_copies: Vec<TextureResource>,
    /// Persistent forward-mode scene depth (`Depth32Float`, sampled by the
    /// depth-copy pass); `None` in deferred mode (the G-buffer depth is used).
    forward_depths: Vec<Option<TextureResource>>,
    /// Generation this set was built for (view sizes, deferred flag, shared
    /// binding counter).
    generation: WaterGeneration,
}
impl WaterHighGpu {
    /// GPU bytes of the persistent water targets of all views.
    fn bytes(&self) -> u64 {
        let copies = self
            .depth_copies
            .iter()
            .map(|t| t.width() as u64 * t.height() as u64 * 4)
            .sum::<u64>();
        let forward = self
            .forward_depths
            .iter()
            .flatten()
            .map(|t| t.width() as u64 * t.height() as u64 * 4)
            .sum::<u64>();
        let hdr = self.ssr.as_ref().map_or(0, |s| {
            u64::from(s.opaque.width()) * u64::from(s.opaque.height()) * 8
        });
        copies + forward + hdr
    }
}

/// Renderer configuration (primary output size, optional swapchain format and
/// the HDR pipeline switch).
#[derive(Clone, Debug)]
pub struct RendererConfig {
    pub width: u32,
    pub height: u32,
    /// Surface format when rendering to a window; `None` in headless mode.
    pub surface_format: Option<Format>,
    /// HDR pipeline (default `true`): scene views render linear colour into
    /// `Rgba16Float` targets, exposure + tone mapping happen once in the
    /// Primary Composite pass into the `Rgba8` output (UI stays LDR on top).
    /// `false` = legacy path with tone mapping inside the scene shaders.
    pub hdr: bool,
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            surface_format: None,
            hdr: true,
        }
    }
}

// Only active during initial attachment. Keep the unpaced path (notably
// the per-frame UI upload) as one direct write with no locks or allocations.
type ChargeUpload = dyn Fn(&dyn Device, usize) -> Result<(), RhiError> + Send + Sync;

#[derive(Default)]
pub(crate) struct StartupWrites {
    chunk: usize,
    charge: Option<Box<ChargeUpload>>,
}

impl StartupWrites {
    /// Both HUD and crowd meshes have passed SkinnedMesh::validate. Crowd
    /// geometry may append LOD indices to the original triangle list.
    pub(crate) fn skinned_buffers(
        &self,
        device: &dyn Device,
        label: &str,
        mesh: &SkinnedMesh,
        indices: &[u32],
    ) -> Result<(Buffer, Buffer), RhiError> {
        let vb = device.create_buffer(&BufferDesc::new(
            &format!("{label}-vb"),
            mesh.vertices.len() as u64 * u64::from(SKIN_VERTEX_STRIDE),
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        // Keep runtime replacements bounded too, without installing a pacer.
        let chunk = if self.charge.is_some() {
            self.chunk
        } else {
            16 << 20
        };
        mesh.write_packed_vertices(
            chunk,
            |bytes| {
                self.charge
                    .as_ref()
                    .map_or(Ok(()), |charge| charge(device, bytes))
            },
            |offset, bytes| device.write_buffer(&vb, offset, bytes),
        )?;
        let bytes = bytemuck::cast_slice(indices);
        let ib = device.create_buffer(&BufferDesc::new(
            &format!("{label}-ib"),
            bytes.len() as u64,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        self.buffer(device, &ib, bytes)?;
        Ok((vb, ib))
    }

    pub(crate) fn buffer(&self, device: &dyn Device, dst: &Buffer, bytes: &[u8]) -> Result<(), RhiError> {
        if let Some(charge) = &self.charge {
            for (i, part) in bytes.chunks(self.chunk).enumerate() {
                charge(device, part.len())?;
                device.write_buffer(dst, (i * self.chunk) as u64, part);
            }
        } else {
            device.write_buffer(dst, 0, bytes);
        }
        Ok(())
    }

    pub(crate) fn texture(
        &self,
        device: &dyn Device,
        label: &str,
        texture: &WorldTexture,
    ) -> Result<TextureResource, RhiError> {
        match &self.charge {
            Some(charge) => upload_texture_paced(device, label, texture, self.chunk, |n| charge(device, n)),
            None => upload_world_texture(device, label, texture),
        }
    }
}

/// Multi-view renderer. Owns all GPU resources and the view list.
#[allow(dead_code)]
pub struct Renderer {
    crowd_hiz_enabled: bool,
    crowd_hiz_forced: bool,
    crowd_hiz: std::sync::Mutex<HashMap<usize, crowd_hiz::Cache>>,
    startup_writes: StartupWrites,
    contact_shadows: bool,
    contact_ao: bool,
    gtao: bool,
    local_bounce: bool,
    indirect_quality: [u32; 2],
    ray_strength: [u32; 2],
    history_weight: f32,
    visual_flags: u32,
    floor_probes: bool,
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
    /// Group 0 of the world pipeline: per-view `view_proj + model` uniform.
    world_layout: BindGroupLayout,
    /// Group 1 of the world pipeline: per-material textures (base, lightmap,
    /// detail), samplers and the material uniform.
    world_texture_layout: BindGroupLayout,
    seasonal_leaves_uniform: Buffer,
    unseasonal_leaves_uniform: Buffer,
    seasonal_leaves: [f32; 4],
    tree_wind_uniform: Buffer,
    still_canopy_uniform: Buffer,
    tree_wind_strength: f32,
    uploaded_tree_wind: [f32; 4],
    /// World geometry pipeline (opaque + alpha-test): same lighting as
    /// `scene_pipeline`, double sided (X-Ray level geometry is D3D9-compiled
    /// and its winding is not re-validated), per-material bind group in
    /// group 1 so one shared VB/IB is drawn as many material batches.
    world_pipeline: Pipeline,
    /// Transparent world pipeline (`AlphaBlend`, depth write off).
    world_blend_pipeline: Pipeline,
    /// Additive world pipeline (`One/One`, depth write off): glows/light planes.
    world_additive_pipeline: Pipeline,
    /// Layout of the per-instance skinned bind group (instance uniform +
    /// skinning palette storage buffer).
    skin_layout: BindGroupLayout,
    /// Pipeline of skinned meshes (GPU vertex skinning, 4 influences).
    skin_pipeline: Pipeline,
    /// Layout group 0 of the batched skinned pipeline (per-view uniform +
    /// texture + sampler + environment).
    skin_batch_layout: BindGroupLayout,
    /// Storage for transforms, palettes and pass-specific instance indices.
    skin_batch_storage_layout: BindGroupLayout,
    /// Layout group 2 of the alpha-tested skinned shadow pipelines: the
    /// skinned mesh's material base texture (binding 0) + repeat sampler
    /// (binding 1). Only used by `shadow_skin_alpha_pipeline` /
    /// `shadow_skin_batch_alpha_pipeline`.
    skin_alpha_layout: BindGroupLayout,
    /// Batched skinned pipeline (one draw per mesh, LOD and pass).
    skin_batch_pipeline: Pipeline,
    world_sampler: Sampler,
    /// Clamp-to-edge sampler for the static lightmaps (no atlas bleeding).
    world_lmap_sampler: Sampler,
    quad_pipelines: HashMap<Format, Pipeline>,
    /// Shared environment uniform buffer (see [`Renderer::set_environment`]).
    env_buffer: Buffer,
    underground: bool,
    flashlight: bool,
    indoor_lamps: Vec<[f32; 8]>,
    local_casters: Vec<[f32; 4]>,
    /// Cutaway occlusion (plan 39, `cutaway.rs`): CPU settings (default
    /// disabled), the cut spheres and the shared 544-byte `CutawayUniform`
    /// buffer bound as group 1 binding 8 of every world material.
    cutaway: CutawaySettings,
    cutaway_points: Vec<CutPoint>,
    cutaway_contacts: bool,
    cutaway_uniform: Buffer,
    cutaway_uploaded: [f32; crate::cutaway::CUTAWAY_UNIFORM_FLOATS],
    environment: Environment,
    /// Base environment (level / default) the weather fog is layered on; kept
    /// separately so re-applying the weather never inherits its previous fog.
    weather_base_env: Option<Environment>,
    /// UI overlay pipeline (pixel-space quads, alpha blended, no depth).
    ui_pipeline: Pipeline,
    /// 16-byte UI viewport uniform holding the primary target size.
    ui_uniform: Buffer,
    /// GPU state of the UI pass.
    ui: UiGpu,

    /// Optional static world geometry (real level) drawn in every view.
    next_dynamic: Vec<std::ops::Range<usize>>,
    ray_lighting: Option<LightingPipelines>,
    ray_history: Option<ray_history::History>,
    ray_budget: f32,
    ray_options: RayOptions,
    ray_controller: ray_budget::Controller,
    world: Option<WorldGpu>,
    /// Optional skinned mesh + instances drawn in the scene pass of every view.
    skinned: Option<SkinnedGpu>,
    skin_parts: Vec<SkinnedGpu>,
    crowd_options: crate::CrowdOptions,
    crowd_stats: crate::CrowdStats,
    ray_actors: local_skin::RayActors,
    ray_npc_detail: u32,
    crowd_actors: Vec<crate::crowd::Actor>,
    crowd_color_distance: f32,
    crowd_indices: Vec<u32>,
    /// HUD-skinned layers (weapon viewmodel / player body, `hud_skinned.rs`):
    /// two independent slots drawn only in the Primary view. Empty slots cost
    /// nothing (no draw call, no uniform write, frame unchanged).
    hud_skinned: HudSkinnedGpu,
    hud_fov: Option<f32>,
    /// Instanced detail objects (X-Ray `level.details`: grass / clutter):
    /// pipeline, atlas bind group and per-view instance buffers.
    details: crate::details_render::DetailsRender,
    view_targets: Vec<ViewTargetGpu>,
    view_objects: Vec<Vec<ObjectGpu>>,
    object_models: Vec<Mat4>,
    /// Test-scene selection relative to the loaded world (plan 52 §4.2):
    /// `Auto` draws the procedural cubes only while `world` is `None`.
    test_scene: TestSceneMode,
    /// Test-scene selection of the last encoded frame.
    last_test_scene_active: bool,
    /// Per-frame CPU counters of the test scene (reset at `frame` start;
    /// atomics because the views encode in parallel).
    test_scene_uniform_writes: AtomicU32,
    test_scene_shadow_uniform_writes: AtomicU32,
    test_scene_scene_draws: AtomicU32,
    test_scene_shadow_draws: AtomicU32,
    insert_quads: Vec<QuadGpu>,
    // Optional fixed scope. The weapon and hands stay animated for muzzle
    // queries but never occlude the reticle in the magnified Primary view.
    optic: Option<OpticGpu>,
    scope_materials: Option<scope_material::Materials>,
    optic_visible: bool,
    present_quad: Option<QuadGpu>,
    /// HDR pipeline: scene targets are `Rgba16Float` and tone mapping happens
    /// in the Primary Composite pass into `ldr_target`. `false` keeps the
    /// legacy path (scene shaders tone map into `Rgba8` themselves).
    hdr: bool,
    /// LDR (`Rgba8`) output target: final Primary image (HDR composite /
    /// tone map destination, UI target, present source, screenshot readback).
    ldr_target: ViewTargetGpu,
    /// HDR Composite tone mapping pipeline (`None` in legacy mode).
    tonemap_pipeline: Option<Pipeline>,
    /// Tone mapping quads of the HDR Composite pass: `[0]` = full-screen
    /// Primary scene target, `[1..]` = secondary view insets.
    tonemap_quads: Vec<QuadGpu>,

    // --- shadows (CSM) + tone mapping --------------------------------------
    shadow_settings: ShadowSettings,
    tonemap: TonemapSettings,
    /// Bind group layout of the per-view shadow sampling group.
    shadow_sample_layout: BindGroupLayout,
    /// Bind group layout of the shadow pass uniforms.
    shadow_pass_layout: BindGroupLayout,
    /// Depth-only pipeline for world batches (world vertex stride).
    shadow_world_pipeline: Pipeline,
    /// Alpha-tested world shadow pipeline (`flora\leaf_wave`, `def_aref[_v]`):
    /// same light transform, fragment samples the material base texture
    /// (group 1 = `world_texture_layout`) and discards cut-out texels.
    shadow_world_alpha_pipeline: Pipeline,
    /// Depth-only pipeline for test-scene objects (scene vertex stride).
    shadow_pipeline: Pipeline,
    /// Depth-only pipeline for per-instance skinned meshes.
    shadow_skin_pipeline: Pipeline,
    /// Depth-only pipeline for batched skinned meshes.
    shadow_skin_batch_pipeline: Pipeline,
    /// Alpha-tested shadow pipeline for per-instance skinned meshes
    /// (`SkinnedMaterial::alpha_test`): same skinning VS as
    /// `shadow_skin_pipeline`, fragment samples the skinned albedo texture
    /// (group 2 = `skin_alpha_layout`) and discards below alpha 0.5.
    shadow_skin_alpha_pipeline: Pipeline,
    /// Alpha-tested shadow pipeline for batched skinned meshes (cutout
    /// counterparts of the depth-only batched skinned shadow pipeline).
    shadow_skin_batch_alpha_pipeline: Pipeline,
    shadow_gpu: ShadowGpu,
    shadow_last: ShadowFrameStat,
    /// Procedural sky pass: bind group layout (sky uniform + environment),
    /// pipeline, per-view uniforms / bind groups and the current settings.
    sky_layout: BindGroupLayout,
    sky_pipeline: Pipeline,
    sky_desc: PipelineDesc,
    cloud_history: Option<cloud_history::History>,
    sky_gpu: SkyGpu,
    sky: SkySettings,
    /// `true` while a weather sky cube atlas is bound (`sky_params.y`); the
    /// sky shader then samples the cube instead of the procedural gradient.
    sky_cube_bound: bool,
    authored_sky: bool,
    sky_clock: crate::celestial::SkyClock,
    original_sky_day: Option<f32>,
    leaf_litter: f32,
    snow_cover: [f32; 2],
    snow_mesh: snow_mesh::Layer,
    snow_tracks: crate::snow_tracks::SnowTracks,
    snow_track_buffer: Buffer,
    snow_visible: bool,
    sky_lut: crate::atmosphere::SkyLut,
    /// `true` while a weather clouds texture is bound (`sky_params.z`).
    clouds_bound: bool,
    /// Last time a pipeline cache snapshot was taken (`pipeline_cache.bin`
    /// is written asynchronously by `pipeline_cache_writer`).
    last_pipeline_cache_save: std::time::Instant,
    /// Background writer of `pipeline_cache.bin`; `None` when the PSO cache
    /// is disabled (`--shader-cache off` / `--pipeline-cache off`), no cache
    /// directory is known or the adapter has no backend pipeline cache. The
    /// writer owns the snapshot state: the confirmed hash is recorded only
    /// after a successful write, so the renderer keeps no optimistic hash.
    pipeline_cache_writer: Option<crate::shader_cache::PipelineCacheWriter>,

    // --- clouds (wave 21, `clouds.rs`) --------------------------------------
    /// Cloud noise tile + per-view `CloudUniform` buffers.
    clouds_gpu: CloudsGpu,
    /// Engine cloud settings (`set_clouds`, plan §1.9).
    clouds: CloudSettings,
    /// Effective cloud profile uploaded per frame (empty = no clouds).
    cloud_profile: CloudProfile,
    cloud_brightness: f32,
    cloud_convection: crate::clouds_profile::CloudConvection,
    /// `true` while the weather `clouds_texture` (`sky_oblaka`) is the bound
    /// cloud texture (`clouds.mode == Legacy`); otherwise the procedural noise
    /// tile is bound instead.
    clouds_legacy: bool,

    // --- water (wave 20B) ---------------------------------------------------
    /// Water pipeline (transparent pass, `effects\water` materials): group 0
    /// = view + environment, group 1 = level material, group 2 = shadow
    /// (unused, bound by the pass), group 3 = `WaterUniform` + sky + normal.
    water_pipeline: Pipeline,
    /// Bind group layout of the water group (group 3 of the water pipeline).
    water_layout: BindGroupLayout,
    /// Water group bind group (uniform + sky atlas + `water_normal`).
    water_bind_group: BindGroup,
    /// Per-frame `WaterUniform` (`WATER_UNIFORM_BYTES`).
    water_uniform: Buffer,
    ice_uniform: Buffer,
    water_ice: [f32; 4],
    uploaded_ice: [f32; 4],
    ice_surface: [f32; ICE_FLOATS - 4],
    uploaded_surface: [f32; ICE_FLOATS - 4],
    /// `true` = draw water materials with the water shader (`--no-water`
    /// switches it off: water falls back to the plain alpha-blend pipeline).
    water_enabled: bool,
    water_ssr: bool,
    water_contacts: [[f32; 4]; 4],
    /// Bound sky atlas / normal map of the water group (replaced by
    /// [`Renderer::set_sky_textures`] / [`Renderer::set_water_normal`]).
    water_sky_tex: Option<TextureResource>,
    water_normal_tex: Option<TextureResource>,
    /// 1x1 white fallback texture of the water group (no sky / no normal).
    water_fallback: TextureResource,
    /// 1x1 neutral-normal (`128,128,255`) fallback of the `water_normal` slot.
    water_normal_fallback: TextureResource,
    /// Water mode requested by CLI / cvars / console (`--water xray|high`,
    /// `r_water_mode`). May differ from the effective mode while a `high`
    /// set is being prepared or after a failed preparation.
    water_mode_requested: WaterMode,
    /// Effective water mode the render path actually uses (`High` only while
    /// a complete [`WaterHighGpu`] set is installed; `Xray` otherwise).
    water_mode: WaterMode,
    /// Mode whose preparation is in progress (plan 68 §7 W1); `Some(High)`
    /// only while a build / rebuild is pending for the frame boundary.
    water_preparing: Option<WaterMode>,
    /// `high` water GPU set (`Some` only while `water_mode == High`).
    water_high: Option<WaterHighGpu>,
    /// Keep submitted sets until queue completion. Backends without a
    /// completion signal fall back to a two-frame grace period.
    water_high_retired: Vec<(WaterRetirement, WaterHighGpu)>,
    /// Reason of the last failed `high` preparation (`None` after success /
    /// `xray`); the effective mode is the working fallback meanwhile.
    water_high_error: Option<String>,
    /// Generation of the failed preparation: a changed generation (size,
    /// deferred switch, binding change) retries it at the next boundary.
    water_high_failed_gen: Option<WaterGeneration>,
    /// Counter bumped whenever the shared sky atlas / `water_normal` binding
    /// of the water groups changes (`set_sky_textures`, `set_water_normal`).
    water_bindings_gen: u64,
    /// Weather `water_intensity` (absorption scale of the `high` water).
    water_intensity: f32,

    // --- rain (wave 20B) ----------------------------------------------------
    /// Rain pipeline: alpha-blended camera-facing streaks (`effects\rain`),
    /// depth test on / depth write off, no culling.
    rain_pipeline: Pipeline,
    /// Bind group layout of the rain group (group 0: uniform + texture + env).
    rain_layout: BindGroupLayout,
    rain_cover_layout: BindGroupLayout,
    rain_cover_fallback: BindGroup,
    /// Current rain parameters (`set_rain`).
    rain: RainSettings,
    snowfall: Snowfall,
    autumn_leaves: f32,
    /// Weather visual v2 settings (`set_weather_visual`): height fog, wet
    /// surfaces, second rain layer + gusts. Default = all off.
    weather_visual: WeatherVisualSettings,
    puddle_level: Option<f32>,
    /// `true` when the extended environment uniform must be rewritten on the
    /// next frame (`set_weather_visual` changed the settings).
    env_visual_dirty: bool,
    rain_gpu: RainGpu,
    /// Animation clock in seconds (`set_time`): cloud scroll, water scroll
    /// and the rain fall phase. `0` (default) keeps every frame static.
    anim_time: f32,
    // --- weather effects v2 (plan 38 §2: lightning, flares, hour cycle) -----
    /// Additive FX pipeline (`lightning.wgsl`): bolt ribbons + flare glows.
    fx_pipeline: Pipeline,
    /// Bind group layout of the FX group (per-view `FxUniform`).
    fx_layout: BindGroupLayout,
    /// Per-view FX vertex buffers / uniforms / bind groups.
    fx_gpu: FxGpu,
    /// Effective weather-effects settings (`set_weather_fx`).
    fx: WeatherFxSettings,
    /// Lightning flash state of the frame being prepared (`None` = no flash).
    fx_flash: Option<FlashState>,
    /// Flash envelope of the frame (`0..=1`), drives the sky / fog flash.
    fx_flash_intensity: f32,
    /// `true` while the environment uniform carries a flash tint (restored
    /// to the plain environment once the flash fades).
    fx_env_flashed: bool,
    // --- bullet visual FX (tracers, muzzle flashes, impacts) ----------------
    /// CPU pools + settings of the bullet visual FX layer (`bullet_fx.rs`).
    /// Default = empty pools: nothing built, no draw call, frame unchanged.
    breath: breath::Breath,
    bullet_fx: BulletFx,
    /// Additive bullet FX pipeline (`bullet_fx.wgsl`): tracer ribbons,
    /// muzzle flares, impact sparks (depth-tested, no depth write).
    bullet_fx_pipeline: Pipeline,
    /// Straight alpha for impact dust, sharing the bullet vertex layout.
    bullet_dust_pipeline: Pipeline,
    dust_depth_layout: BindGroupLayout,
    /// Per-view bullet FX vertex buffers / uniforms / bind groups.
    bullet_fx_gpu: BulletFxGpu,
    /// Active laser dot glow (sanitized); `None` (default) = off: nothing is
    /// built, written or drawn.
    laser_dot: Option<LaserDot>,
    /// Primary additive laser dot billboard GPU state (`bullet_fx_pipeline`).
    laser_dot_gpu: LaserDotGpu,
    lens_dot_gpu: Option<LaserDotGpu>,
    /// Hourly weather cycle (`--weather-cycle`); `None` = frozen hour.
    weather_cycle: Option<WeatherCycleGpu>,

    // --- deferred-lite (wave 20A2) -----------------------------------------
    /// Deferred-lite pipeline (`set_deferred`): `false` (default) keeps the
    /// forward Scene pass; `true` runs GBuffer -> Lighting -> Sky ->
    /// Transparent.
    deferred: bool,
    /// Deferred-lite pipelines (`None` while the forward path is active).
    gbuffer_pipelines: Option<GbPipelines>,
    /// Deferred-lite per-view G-buffer targets + lighting group 0
    /// (empty while the forward path is active).
    gbuffer: Vec<GbTargetGpu>,

    pool: TransientPool,
    optic_views: Option<[bool; 3]>,
    // This also selects the GPU query layout. Do not change it on ADS
    // transitions when the lens and camera remain coaxial.
    shared_scope_csm: bool,
    frame_index: u64,
    // Window telemetry. Set only after submit succeeds, even if present fails.
    submit_stamp: Option<(u64, Instant, Option<u64>)>,
    acc: Acc,
    /// Whether multiple active views are encoded in parallel (default true
    /// when the device reports `parallel_encoding`).
    parallel_encode: bool,
    /// Rayon pool sized to the view count (never spawns one thread per core).
    encode_pool: Option<rayon::ThreadPool>,

    // --- profiling (GPU timestamps + zone names) ---------------------------
    /// GPU timestamps for profiling or adaptive RT, when supported.
    gpu_timers: Option<GpuTimers>,
    /// Deferred mark accounting: slot layout, lag queue (originating frame
    /// index + active-view mask per pending frame), per-pass samples and
    /// coverage counters (`crate::gpu_marks`).
    gpu_marks: GpuMarkAccounting,
    /// Leaked `'static` zone names: `render/view/<Name>/build|encode`.
    view_build_zones: Vec<&'static str>,
    view_encode_zones: Vec<&'static str>,
    /// Mark base of the present blit pass.
    present_mark_base: u32,
    /// Draw calls recorded in the previous frame; used by the adaptive
    /// parallel-encoding heuristic (parallel pays off only for heavy scenes).
    submitted: Vec<PassGeometry>,
    last_draw_hint: u32,
    /// World publication generation: bumped on every `set_world_batches`,
    /// stamped into the direct batch -> material resolver and the stored range
    /// lists so lists of an older world generation are never drawn (plan 92 R2).
    world_generation: u64,
    /// Per-pass GPU durations (ms) of the last harvested timestamped frame
    /// (`Renderer::last_gpu_passes`), empty while GPU timings are off.
    last_gpu_passes: Vec<(&'static str, f32)>,
    /// Reused per-frame scratch: indices of the views due this frame
    /// (`Renderer::frame` takes it out and puts it back, keeping the
    /// capacity, so a steady frame does not allocate).
    scratch_active: Vec<usize>,
    /// Reused per-frame scratch: encode results of the due views.
    scratch_results: Vec<Result<ViewEncoded, RhiError>>,
    /// Cached present-blit graph (`primary -> swapchain`), built once and
    /// re-pointed at the acquired swapchain view every frame; rebuilt only
    /// when the surface format changes.
    present_fg: Option<FrameGraph<ViewPass>>,
    /// Imported resource id of the cached present graph.
    present_dst: crate::framegraph::ResourceId,
    /// Surface format the cached present graph was built for.
    present_format: Option<Format>,
}

/// Order in which the command buffers of the views rendered on one frame
/// are submitted (`active` is the list of active view indices in view-list
/// order).
///
/// The Primary view's Composite pass samples the colour targets of the
/// secondary views (`ScopeLens`, `RearView`), and a view that was updated on
/// this frame must be read by this frame's composite rather than on the next
/// one. The command buffers therefore execute the secondary views first and
/// Primary last inside the single frame submit. View indices, per-view
/// uniforms, transient lifetimes and GPU timestamp slots are untouched; the
/// present blit is appended after every view.
fn view_submit_order(active: &[usize]) -> Vec<usize> {
    let mut order = Vec::with_capacity(active.len());
    order.extend(active.iter().copied().filter(|&vi| vi != PRIMARY_VIEW_INDEX));
    order.extend(active.iter().copied().filter(|&vi| vi == PRIMARY_VIEW_INDEX));
    order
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

fn bind_rain_cover(
    device: &dyn Device,
    layout: &BindGroupLayout,
    texture: &TextureResource,
    grid: &Buffer,
) -> Result<BindGroup, RhiError> {
    device.create_bind_group(&BindGroupDesc {
        label: "precipitation-cover".to_string(),
        layout: layout.clone(),
        entries: vec![
            BindGroupEntry { binding: 9, resource: BindingResource::Texture(texture.clone()) },
            BindGroupEntry {
                binding: 10,
                resource: BindingResource::UniformBuffer { buffer: grid.clone(), offset: 0, size: 16 },
            },
        ],
    })
}

/// Writes `values` (little-endian f32) into `buffer` at offset 0 without
/// allocating: caller-owned stack scratch (`scratch` must be `values.len()*4`).
fn write_uniform_f32(device: &dyn Device, buffer: &Buffer, values: &[f32], scratch: &mut [u8]) {
    for (i, v) in values.iter().enumerate() {
        let off = i * 4;
        if off + 4 <= scratch.len() {
            scratch[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    let len = values.len() * 4;
    device.write_buffer(buffer, 0, &scratch[..len.min(scratch.len())]);
}


/// Writes a `{ view_proj, model }` 128-byte pass uniform from the stack.
fn write_mat_pair(device: &dyn Device, buffer: &Buffer, view_proj: &Mat4, model: &Mat4) {
    let mut data = [0u8; 128];
    let vp = view_proj.to_cols_array();
    let m = model.to_cols_array();
    for i in 0..16 {
        data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
        data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&m[i].to_le_bytes());
    }
    device.write_buffer(buffer, 0, &data);
}

/// Builds the `{ view_proj, bones }` 80-byte batched-skinned shadow pass
/// uniform (`vec4<u32>` for the palette stride).
fn batch_pass_uniform_bytes(view_proj: &Mat4, bones: u32) -> [u8; 80] {
    let mut data = [0u8; 80];
    let vp = view_proj.to_cols_array();
    for i in 0..16 {
        data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
    }
    data[64..68].copy_from_slice(&bones.to_le_bytes());
    data
}

/// Grows a persistent GPU buffer capacity: doubles the current capacity and
/// never returns less than `needed`, rounded up to a 16-byte multiple.
fn grow_capacity(needed: u64, current: u64) -> u64 {
    let next = current.saturating_mul(2).max(needed).max(16);
    next.next_multiple_of(16)
}

/// Procedural fallback rain streak texture (8x32 RGBA8): a soft vertical
/// streak, used until the app supplies `fx\fx_rain`.
fn rain_streak_texture_rgba8() -> Vec<u8> {
    let (w, h) = (8u32, 32u32);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let v = y as f32 / (h - 1) as f32;
        let along = (1.0 - v).powf(0.6);
        for x in 0..w {
            let u = (x as f32 + 0.5) / w as f32 * 2.0 - 1.0;
            let across = (1.0 - u.abs()).clamp(0.0, 1.0).powf(1.6);
            let a = (along * across * 255.0).round().clamp(0.0, 255.0) as u8;
            out.extend_from_slice(&[255, 255, 255, a]);
        }
    }
    out
}

/// Builds the sky pass group 0 bind group (sky uniform, environment uniform,
/// sky atlas + clamp sampler, clouds layer + repeat sampler).
#[allow(clippy::too_many_arguments)]
fn make_sky_bind_group(
    device: &dyn Device,
    layout: &BindGroupLayout,
    uniform: &Buffer,
    env: &Buffer,
    sampler_clamp: &Sampler,
    sampler_repeat: &Sampler,
    sky_tex: &TextureResource,
    clouds_tex: &TextureResource,
    cloud_uniform: &Buffer,
) -> Result<BindGroup, RhiError> {
    device.create_bind_group(&BindGroupDesc {
        label: "sky-bg".to_string(),
        layout: layout.clone(),
        entries: vec![
            BindGroupEntry {
                binding: 0,
                resource: BindingResource::UniformBuffer {
                    buffer: uniform.clone(),
                    offset: 0,
                    size: SKY_UNIFORM_BYTES,
                },
            },
            BindGroupEntry {
                binding: 1,
                resource: BindingResource::UniformBuffer {
                    buffer: env.clone(),
                    offset: 0,
                    size: ENV_UNIFORM_BYTES,
                },
            },
            BindGroupEntry {
                binding: 2,
                resource: BindingResource::Texture(sky_tex.clone()),
            },
            BindGroupEntry {
                binding: 3,
                resource: BindingResource::Sampler(sampler_clamp.clone()),
            },
            BindGroupEntry {
                binding: 4,
                resource: BindingResource::Texture(clouds_tex.clone()),
            },
            BindGroupEntry {
                binding: 5,
                resource: BindingResource::Sampler(sampler_repeat.clone()),
            },
            BindGroupEntry {
                binding: 6,
                resource: BindingResource::UniformBuffer {
                    buffer: cloud_uniform.clone(),
                    offset: 0,
                    size: CLOUD_UNIFORM_BYTES,
                },
            },
        ],
    })
}

/// Builds the water group bind group (group 3 of the water pipeline):
/// `WaterUniform` + sky atlas + clamp sampler + normal map + repeat sampler.
fn make_water_bind_group(
    device: &dyn Device,
    layout: &BindGroupLayout,
    uniform: &Buffer,
    ice_uniform: &Buffer,
    sampler_clamp: &Sampler,
    sampler_repeat: &Sampler,
    sky_tex: &TextureResource,
    normal_tex: &TextureResource,
    next_sky: &TextureResource,
) -> Result<BindGroup, RhiError> {
    device.create_bind_group(&BindGroupDesc {
        label: "water-bg".to_string(),
        layout: layout.clone(),
        entries: vec![
            BindGroupEntry {
                binding: 12,
                resource: BindingResource::UniformBuffer {
                    buffer: ice_uniform.clone(),
                    offset: 0,
                    size: ICE_BYTES,
                },
            },
            BindGroupEntry {
                binding: 0,
                resource: BindingResource::UniformBuffer {
                    buffer: uniform.clone(),
                    offset: 0,
                    size: WATER_UNIFORM_BYTES,
                },
            },
            BindGroupEntry {
                binding: 1,
                resource: BindingResource::Texture(sky_tex.clone()),
            },
            BindGroupEntry {
                binding: 2,
                resource: BindingResource::Sampler(sampler_clamp.clone()),
            },
            BindGroupEntry {
                binding: 3,
                resource: BindingResource::Texture(normal_tex.clone()),
            },
            BindGroupEntry {
                binding: 4,
                resource: BindingResource::Sampler(sampler_repeat.clone()),
            },
            BindGroupEntry {
                binding: 8,
                resource: BindingResource::Texture(next_sky.clone()),
            },
        ],
    })
}

/// Reserve at least one worker for the world. One view or a single encode
/// worker cannot benefit from dispatch to an auxiliary Rayon pool.
pub fn view_worker_budget(available: usize, views: usize) -> usize {
    let count = views.min(available.saturating_sub(1));
    if count < 2 { 0 } else { count }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recording {
    Full,
    OpaquePrefix,
    AfterOpaque,
}

impl Renderer {
    /// Internal startup bridge for the application. Scope the pacing policy
    /// to this renderer and drop it before any gameplay frame or on unwind.
    #[doc(hidden)]
    pub fn with_startup_uploads<T>(
        &mut self,
        quota: usize,
        charge: impl Fn(&dyn Device, usize) -> Result<(), RhiError> + Send + Sync + 'static,
        attach: impl FnOnce(&mut Renderer) -> T,
    ) -> T {
        struct Reset<'a>(&'a mut Renderer, StartupWrites);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.startup_writes = std::mem::take(&mut self.1);
            }
        }
        let writes = StartupWrites {
            chunk: quota.clamp(4, 16 << 20) / 4 * 4,
            charge: Some(Box::new(charge)),
        };
        let prior = std::mem::replace(&mut self.startup_writes, writes);
        let reset = Reset(self, prior);
        attach(reset.0)
    }

    /// Enable short-range sun shadows only for primary deferred lighting.
    pub fn set_contact_shadows(&mut self, enabled: bool) {
        self.contact_shadows = enabled;
    }

    /// Enable short-range occlusion only for primary deferred lighting.
    pub fn set_contact_ao(&mut self, enabled: bool) {
        self.contact_ao = enabled;
    }

    /// Prefer horizon AO over contact AO. Keep both settings independent so
    /// switching this off restores the previous quality without a rebuild.
    pub fn set_gtao(&mut self, enabled: bool) {
        if self.gtao != enabled { self.gtao = enabled; self.refresh_ray_lighting(); }
        if let Some(pipes) = &self.gbuffer_pipelines {
            if enabled && pipes.gtao.is_none() {
                match self.build_lighting(&pipes.light_layout, true) {
                    Ok(variants) => self.gbuffer_pipelines.as_mut().unwrap().gtao = Some(variants),
                    Err(e) => {
                        self.gtao = false;
                        log::warn!("GTAO setup failed, keeping ordinary lighting: {e}");
                    }
                }
            }
        }
    }

    /// Choose the near distance for articulated NPC ray geometry.
    pub fn set_ray_npc_detail(&mut self, detail: u32) {
        let detail = detail.min(2);
        if self.ray_npc_detail != detail {
            self.ray_npc_detail = detail;
            self.ray_controller.reset_guard(self.frame_index);
            if let Some(history) = &mut self.ray_history {
                history.reset();
            }
        }
    }

    /// Strength in twentieths, packed with the visual flags for live updates.
    pub fn set_ray_strength(&mut self, values: [u32; 2]) {
        let values = [values[0].min(80), values[1].min(40)];
        if values != self.ray_strength {
            self.ray_strength = values;
            self.ray_controller.reset_guard(self.frame_index);
            if let Some(history) = &mut self.ray_history {
                history.reset();
            }
        }
    }

    pub fn set_indirect_options(&mut self, quality: [u32; 2], weight: f32) {
        let quality = quality.map(|x| x.min(2));
        let weight = weight.clamp(0.0, 0.9);
        if self.indirect_quality != quality || self.history_weight != weight {
            self.indirect_quality = quality;
            self.history_weight = weight;
            self.ray_controller.reset_guard(self.frame_index);
            if let Some(history) = &mut self.ray_history {
                history.reset();
            }
        }
    }

    /// Apply live visual cvars. Bits 0..8 select PCSS, soft RT, SSGI, RT GI,
    /// reflections, extra lamps, NPC proxies, temporal filtering and terrain.
    /// Bit 9 specializes temporal reprojection on the CPU only. The packed
    /// lighting uniform still uses bits 9 and 10 for GI quality.
    /// Bit 10 controls terrain variation in the world uniform only.
    /// Bit 11 selects the legacy half-box projection for sky and water.
    /// Bits 12 and 13 select cloud relief and optional volume sampling.
    /// Bit 14 removes painted clouds from the weather sky and water reflections.
    /// Bit 15 reflects the procedural cloud layers on water.
    /// Bit 16 records the primary view on the caller alongside secondary workers.
    /// Bit 17 reuses exact floor probe hits in the skinned batch.
    /// Bit 18 shares rain buffers between views with identical eye positions.
    pub fn set_visual_options(&mut self, flags: u32, target_fps: u32) {
        self.ray_controller.set_target(target_fps, self.frame_index);
        let previous = self.visual_flags;
        let changed = previous ^ flags;
        if changed == 0 {
            return;
        }
        self.visual_flags = flags;
        if changed & !(VISUAL_ENCODE_PRIMARY | VISUAL_PROBE_CACHE | VISUAL_RAIN_SHARE | VISUAL_SHADOW_SHARE) == 0 {
            // Scheduling changes preserve temporal samples and RT budgets.
            return;
        }
        self.ray_controller.reset_guard(self.frame_index);
        if changed & VISUAL_RT_NPC != 0 && flags & VISUAL_RT_NPC == 0 {
            if let Some((_, scene, _)) = self.world.as_ref().and_then(|w| w.rays.as_ref()) {
                let objects = if self.ray_options.dynamic_objects {
                    self.rt_object_triangles()
                } else { (&[][..], &[][..]) };
                self.device.update_ray_geometry(scene, &[], (&[], &[]), objects);
            }
        }
        if self.ray_options.variant(flags) != self.ray_options.variant(previous) {
            self.refresh_ray_lighting();
        } else if let Some(history) = &mut self.ray_history {
            history.reset();
        }
    }

    /// Gather a short-range diffuse bounce from visible world surfaces onto
    /// skinned models in the primary deferred view. Off by default.
    pub fn set_local_bounce(&mut self, enabled: bool) {
        self.local_bounce = enabled;
    }

    /// Build floor probes on the next world upload for deferred skin lighting.
    pub fn set_floor_probes(&mut self, enabled: bool) {
        self.floor_probes = enabled;
    }

    /// Creates all shared resources, pipelines, per-view targets and per-view
    /// object uniform buffers.
    pub fn new(device: Arc<dyn Device>, config: RendererConfig) -> Result<Self, RhiError> {
        Self::new_with_views(device, config, true, false)
    }

    /// Creates a gameplay renderer with just the main camera.
    pub fn new_primary(device: Arc<dyn Device>, config: RendererConfig) -> Result<Self, RhiError> {
        Self::new_with_views(device, config, false, false)
    }

    /// Gameplay renderer with two initially idle, texture-only optical cameras.
    pub fn new_optics(device: Arc<dyn Device>, config: RendererConfig) -> Result<Self, RhiError> {
        Self::new_with_views(device, config, false, true)
    }

    pub fn has_optic_views(&self) -> bool {
        self.optic_views.is_some()
    }

    /// Set before culling. Refresh on activation, and every frame during ADS.
    pub fn set_optic_views(&mut self, forward: bool, rear: bool) {
        if let Some(mask) = &mut self.optic_views {
            *mask = [true, forward, rear];
            if !rear {
                if let Some(m) = self.scope_materials.as_mut() {
                    m.reflection = None;
                }
            }
        }
    }

    /// Reuse only current-frame cascades covering the entire lens frustum.
    /// The primary writes first, even though its composite reads the lens.
    pub fn uses_primary_shadows(&self, index: usize) -> bool {
        if index != 1 || (self.optic_views.is_none() && self.visual_flags & VISUAL_SHADOW_SHARE == 0) {
            return false;
        }
        let Some(lens) = self.views.get(index) else { return false };
        let main = &self.views[PRIMARY_VIEW_INDEX];
        if lens.id != ViewId::SCOPE_LENS || main.layer_mask != lens.layer_mask
            || !self.view_active(PRIMARY_VIEW_INDEX)
        {
            return false;
        }
        let eye = main.camera;
        let scope = lens.camera;
        let [primary, inset] = [PRIMARY_VIEW_INDEX, index].map(|i| {
            let t = &self.view_targets[i];
            t.width as f32 / t.height.max(1) as f32
        });
        let half_y = (0.5 * eye.fov_y_deg.to_radians()).tan();
        let lens_y = (0.5 * scope.fov_y_deg.to_radians()).tan();
        eye.position == scope.position && eye.target == scope.target && eye.up == scope.up
            && eye.near == scope.near && eye.far == scope.far
            && lens_y > 0.0 && lens_y <= half_y && lens_y * inset <= half_y * primary
    }

    fn shadow_source(&self, index: usize) -> usize {
        if self.shared_scope_csm && index == 1 { PRIMARY_VIEW_INDEX } else { index }
    }

    fn new_with_views(
        device: Arc<dyn Device>,
        config: RendererConfig,
        demo_views: bool,
        optic_views: bool,
    ) -> Result<Self, RhiError> {
        let _z = gwe_profiler::zone!("render/init");
        crate::shader_cache::reset_stats();
        // Backend pipeline cache: feed the persisted blob (if any) before any
        // pipeline is created so the driver can reuse compiled PSOs. The PSO
        // cache is gated by the shader cache options: `--shader-cache off`
        // (or an explicit `--pipeline-cache off`) means no read, no backend
        // cache creation and no write. The adapter support check comes before
        // the disk read, so a backend without `PIPELINE_CACHE` never touches
        // the persisted blob; the read itself is bounded by
        // `shader_cache::read_pipeline_cache_file`.
        let pipeline_cache_writer = if !crate::shader_files::pipeline_cache_enabled() {
            log::info!("renderer: pipeline cache disabled by shader cache options (no read, no write)");
            None
        } else if !device.pipeline_cache_supported() {
            log::debug!(
                "renderer: adapter has no backend pipeline cache (persisted blob not read)"
            );
            None
        } else {
            let path = crate::shader_files::pipeline_cache_path();
            let blob = path
                .as_ref()
                .and_then(|p| crate::shader_cache::read_pipeline_cache_file(p));
            if device.set_pipeline_cache(blob.as_deref()) {
                log::debug!(
                    "renderer: pipeline cache installed ({} bytes)",
                    blob.as_ref().map(|b| b.len()).unwrap_or(0)
                );
                path.map(crate::shader_cache::PipelineCacheWriter::new)
            } else {
                log::debug!("renderer: adapter has no backend pipeline cache");
                None
            }
        };
        let primary_size = (config.width.max(1), config.height.max(1));
        let hdr = config.hdr;
        let scene_color_format = if hdr {
            Format::Rgba16Float
        } else {
            OFFSCREEN_COLOR_FORMAT
        };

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
        // Scene group 0: per-object uniform, albedo texture + sampler, and the
        // shared environment uniform (binding 3).
        let scene_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "scene-layout".to_string(),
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
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        let quad_layout = make_layout("quad-layout")?;

        // World geometry: group 0 = per-view `view_proj + model` uniform,
        // group 1 = per-material texture + repeat sampler. Splitting the
        // texture out of the per-view group lets one shared VB/IB be drawn as
        // many material batches that only swap group 1.
        let world_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "world-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        // World material group (group 1): base texture, repeat sampler,
        // static lightmap texture, detail texture, material uniform
        // (`{ lmap_mode, detail_scale, blend_code, 0 }`) and a clamp sampler
        // for the lightmap atlas.
        let world_texture_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "world-texture-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 5,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                // Lightmap page 2 (`lmap#<sector>_2`): hemi occlusion (alpha)
                // + static sun mask (green).
                // Lightmap page 2 (`lmap#<sector>_2`): hemi occlusion (alpha)
                // + static sun mask (green).
                BindGroupLayoutEntry {
                    binding: 6,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                // Bump / normal map (THM `bump_name`, PBR-lite).
                BindGroupLayoutEntry {
                    binding: 7,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                // Cutaway occlusion uniform (plan 39): shared by every world
                // material (`cutaway.wgsl`, group 1 binding 8) so the cut
                // needs no per-draw bind group; the depth-only shadow shaders
                // never declare it.
                BindGroupLayoutEntry {
                    binding: 8,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 9,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::Texture2DUnfilterable,
                },
                BindGroupLayoutEntry {
                    binding: 10,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 11,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 12,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 13,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        // Skinned instances: binding 0 = instance uniform (model + tint),
        // binding 1 = read-only storage buffer holding the bone palette.
        let skin_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "skin-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    // Used in the vertex shader (model matrix) and the fragment
                    // shader (tint).
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::StorageBufferReadOnly,
                },
            ],
        })?;
        // Batched skinning: group 0 = per-view uniform (view_proj + bones) +
        // albedo texture + sampler + environment; group 1 = three read-only
        // storage buffers (instances, palettes and draw-to-pose indices).
        let skin_batch_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "skin-batch-layout".to_string(),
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
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        let skin_batch_storage_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "skin-batch-storage-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::StorageBufferReadOnly,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::StorageBufferReadOnly,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::VERTEX,
                    ty: BindingType::StorageBufferReadOnly,
                },
            ],
        })?;
        // Group 2 of the alpha-tested skinned shadow pipelines: the skinned
        // mesh's material base texture (binding 0) + repeat sampler
        // (binding 1). Group 1 stays the existing skin instance / batch
        // storage bind group, so opaque and cutout casters share it.
        let skin_alpha_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "skin-alpha-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
            ],
        })?;
        // Shadow sampling group (per view): the `ShadowUniform` (cascade
        // matrices/splits/params), up to 4 cascade depth maps sampled as
        // `texture_depth_2d` via `textureLoad` (no sampler needed) and the
        // cloud shadow inputs of `clouds.rs` (binding 5 = `CloudUniform`,
        // 6 = cloud noise tile, 7 = repeat sampler: the shared shadow block
        // of the world / lighting shaders calls `cloud_shadow_factor`).
        let shadow_sample_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "shadow-sample-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
                BindGroupLayoutEntry {
                    binding: 5,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 6,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 7,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
            ],
        })?;
        // Shadow pass group 0: `{ view_proj (light matrix), model }` uniform
        // (128 bytes); the batched-skinned shadow pass reuses the same layout
        // with its 80-byte `{ view_proj, bones }` uniform.
        let shadow_pass_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "shadow-pass-layout".to_string(),
            entries: vec![BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::VERTEX,
                ty: BindingType::UniformBuffer,
            }],
        })?;

        // Sky pass group 0: `SkyUniform` (binding 0, 208 bytes), the shared
        // environment uniform (binding 1), the weather sky cube atlas
        // (binding 2 + clamp sampler 3) and the clouds layer (binding 4 +
        // repeat sampler 5) — wave 20B.
        let sky_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "sky-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 5,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                // Cloud `CloudUniform` (wave 21, `clouds.rs`): the procedural
                // cloud deck of the sky pass.
                BindGroupLayoutEntry {
                    binding: 6,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        // Water group (group 3 of the water pipeline): per-frame
        // `WaterUniform`, the sky cube atlas + clamp sampler and the
        // `water_normal` map + repeat sampler (wave 20B).
        let water_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "water-layout".to_string(),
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
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                BindGroupLayoutEntry {
                    binding: 8,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 12,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        // Rain group (group 0 of the rain pipeline): per-view `RainUniform`
        // (view_proj + params), the streak texture + sampler and the
        // environment uniform (fog) — wave 20B.
        let rain_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "rain-layout".to_string(),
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
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
            ],
        })?;
        let snow_track_buffer = device.create_buffer(&BufferDesc::new(
            "snow-contacts", crate::snow_tracks::GPU_BYTES as u64,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let rain_cover_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "precipitation-cover-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 9,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DUnfilterable,
                },
                BindGroupLayoutEntry {
                    binding: 10,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        })?;
        let (rain_fallback_texture, rain_fallback_grid) =
            crate::rain_cover::RainCover::upload(None, &*device)?;
        let rain_cover_fallback = bind_rain_cover(
            &*device, &rain_cover_layout, &rain_fallback_texture, &rain_fallback_grid,
        )?;
        // Weather effects v2 group (group 0 of the `lightning.wgsl` pipeline):
        // per-view `FxUniform` (`view_proj` + reserved params).
        let fx_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "fx-layout".to_string(),
            entries: vec![BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::VERTEX_FRAGMENT,
                ty: BindingType::UniformBuffer,
            }],
        })?;

        // Shared environment uniform (Lambert sun + ambient + fog), written
        // once with the default look and updated via `set_environment`.
        let env_buffer = device.create_buffer(&BufferDesc::new(
            "environment",
            ENV_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(
            &env_buffer,
            0,
            &f32_bytes(&pack_env_uniform(
                &Environment::default(),
                &TonemapSettings::default(),
                &WeatherVisualSettings::default(),
                0.0,
            )),
        );
        // Cutaway occlusion uniform (plan 39, `cutaway.rs`): 544 bytes,
        // zeroed = disabled (count 0); updated on change in `prepare_cutaway`.
        let cutaway_uniform = device.create_buffer(&BufferDesc::new(
            "cutaway-uniform",
            CUTAWAY_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&cutaway_uniform, 0, &[0u8; CUTAWAY_UNIFORM_BYTES as usize]);
        let leaf_uniform = |label| {
            let buffer = device.create_buffer(&BufferDesc::new(
                label,
                16,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&buffer, 0, &[0; 16]);
            Ok::<_, RhiError>(buffer)
        };
        let seasonal_leaves_uniform = leaf_uniform("seasonal-leaves")?;
        let unseasonal_leaves_uniform = leaf_uniform("unseasonal-leaves")?;
        let tree_wind_uniform = leaf_uniform("tree-wind")?;
        let still_canopy_uniform = leaf_uniform("still-canopy")?;
        // UI viewport uniform: physical pixel size of the Primary target.
        let ui_uniform = device.create_buffer(&BufferDesc::new(
            "ui-viewport",
            16,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(
            &ui_uniform,
            0,
            &f32_bytes(&[primary_size.0 as f32, primary_size.1 as f32, 0.0, 0.0]),
        );

        // --- shaders --------------------------------------------------------
        let scene_shader: Shader = device.create_shader(&ShaderDesc {
            label: "scene.wgsl".to_string(),
            source: shader_source(device.as_ref(), "scene.wgsl", hdr, VARS_SHADOW_1)?,
        })?;
        let quad_shader = device.create_shader(&ShaderDesc {
            label: "quad.wgsl".to_string(),
            source: shader_source(device.as_ref(), "quad.wgsl", false, VARS_NONE)?,
        })?;
        let skin_shader = device.create_shader(&ShaderDesc {
            label: "skinned.wgsl".to_string(),
            source: shader_source(device.as_ref(), "skinned.wgsl", hdr, VARS_SHADOW_2)?,
        })?;
        let world_shader = device.create_shader(&ShaderDesc {
            label: "world.wgsl".to_string(),
            source: shader_source(device.as_ref(), "world.wgsl", hdr, VARS_SHADOW_2)?,
        })?;
        let skin_batch_shader = device.create_shader(&ShaderDesc {
            label: "skinned_batch.wgsl".to_string(),
            source: shader_source(device.as_ref(), "skinned_batch.wgsl", hdr, VARS_SHADOW_2)?,
        })?;
        let ui_shader = device.create_shader(&ShaderDesc {
            label: "ui.wgsl".to_string(),
            source: shader_source(device.as_ref(), "ui.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_shader = device.create_shader(&ShaderDesc {
            label: "shadow.wgsl".to_string(),
            source: shader_source(device.as_ref(), "shadow.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_alpha_shader = device.create_shader(&ShaderDesc {
            label: "shadow_alpha.wgsl".to_string(),
            source: shader_source(device.as_ref(), "shadow_alpha.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_skin_shader = device.create_shader(&ShaderDesc {
            label: "shadow_skinned.wgsl".to_string(),
            source: shader_source(device.as_ref(), "shadow_skinned.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_skin_batch_shader = device.create_shader(&ShaderDesc {
            label: "shadow_skinned_batch.wgsl".to_string(),
            source: shader_source(device.as_ref(), "shadow_skinned_batch.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_skin_alpha_shader = device.create_shader(&ShaderDesc {
            label: "shadow_alpha_skinned.wgsl".to_string(),
            source: shader_source(device.as_ref(), "shadow_alpha_skinned.wgsl", false, VARS_NONE)?,
        })?;
        let shadow_skin_batch_alpha_shader = device.create_shader(&ShaderDesc {
            label: "shadow_alpha_skinned_batch.wgsl".to_string(),
            source: shader_source(
                device.as_ref(),
                "shadow_alpha_skinned_batch.wgsl",
                false,
                VARS_NONE,
            )?,
        })?;
        let sky_shader = device.create_shader(&ShaderDesc {
            label: "sky.wgsl".to_string(),
            source: shader_source(device.as_ref(), "sky.wgsl", hdr, VARS_SKY)?,
        })?;
        let water_shader = device.create_shader(&ShaderDesc {
            label: "water_xray.wgsl".to_string(),
            source: shader_source(device.as_ref(), "water_xray.wgsl", hdr, VARS_NONE)?,
        })?;
        let rain_shader = device.create_shader(&ShaderDesc {
            label: "rain.wgsl".to_string(),
            source: shader_source(device.as_ref(), "rain.wgsl", false, VARS_NONE)?,
        })?;
        let lightning_shader = device.create_shader(&ShaderDesc {
            label: "lightning.wgsl".to_string(),
            source: shader_source(device.as_ref(), "lightning.wgsl", false, VARS_NONE)?,
        })?;
        let bullet_fx_shader = device.create_shader(&ShaderDesc {
            label: "bullet_fx.wgsl".to_string(),
            source: shader_source(device.as_ref(), "bullet_fx.wgsl", false, VARS_NONE)?,
        })?;
        let tonemap_quad_shader = device.create_shader(&ShaderDesc {
            label: "tonemap_quad.wgsl".to_string(),
            source: shader_source(device.as_ref(), "tonemap_quad.wgsl", false, VARS_NONE)?,
        })?;

        // --- scene pipeline -------------------------------------------------
        let scene_pipeline = device.create_pipeline(&PipelineDesc {
            label: "scene-pipeline".to_string(),
            layout: vec![scene_layout.clone(), shadow_sample_layout.clone()],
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
                    format: scene_color_format,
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
        let make_quad_pipeline = |format: Format, label: &str| {
            Self::make_quad_pipeline(
                device.as_ref(), &quad_layout, &quad_shader, format, label, "fs_main", BlendMode::Replace,
            )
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

        // --- HDR Composite tone mapping pipeline (into the Rgba8 LDR target)
        let tonemap_pipeline = if hdr {
            Some(device.create_pipeline(&PipelineDesc {
                label: "tonemap-quad-pipeline".to_string(),
                layout: vec![quad_layout.clone()],
                vertex: VertexState {
                    shader: tonemap_quad_shader.clone(),
                    entry_point: "vs_main".to_string(),
                    buffers: Vec::new(),
                },
                fragment: Some(FragmentState {
                    shader: tonemap_quad_shader.clone(),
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
                depth: None,
            })?)
        } else {
            None
        };

        // --- world pipelines (level geometry, double-sided, material batches)
        // Opaque + alpha-test share `world_pipeline` (alpha test = discard in
        // the shader); transparent materials draw after them without depth
        // writes: `world_blend_pipeline` (src-alpha / inv-src-alpha) and
        // `world_additive_pipeline` (one / one for glows and light planes).
        let world_pipeline_desc = |label: &str, blend: BlendMode, depth_write: bool| PipelineDesc {
            label: label.to_string(),
            layout: vec![
                world_layout.clone(),
                world_texture_layout.clone(),
                shadow_sample_layout.clone(),
            ],
            vertex: VertexState {
                shader: world_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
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
                        // Lightmap UV (`TEXCOORD1`): X-Ray `lmh` = short / 32768.
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: world_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: Some(DepthStencilDesc {
                format: DEPTH_FORMAT,
                depth_write,
                depth_compare: CompareFunction::Less,
            }),
        };
        let world_pipeline =
            device.create_pipeline(&world_pipeline_desc("world-pipeline", BlendMode::Replace, true))?;
        let world_blend_pipeline = device.create_pipeline(&world_pipeline_desc(
            "world-blend-pipeline",
            BlendMode::AlphaBlend,
            false,
        ))?;
        let world_additive_pipeline = device.create_pipeline(&world_pipeline_desc(
            "world-additive-pipeline",
            BlendMode::Additive,
            false,
        ))?;

        // --- skinned pipeline (GPU vertex skinning, double-sided) ------------
        let skin_pipeline = device.create_pipeline(&PipelineDesc {
            label: "skin-pipeline".to_string(),
            layout: vec![
                scene_layout.clone(),
                skin_layout.clone(),
                shadow_sample_layout.clone(),
            ],
            vertex: VertexState {
                shader: skin_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: skin_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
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

        // --- batched skinned pipeline (one draw per mesh and LOD) ------
        let skin_batch_pipeline = device.create_pipeline(&PipelineDesc {
            label: "skin-batch-pipeline".to_string(),
            layout: vec![
                skin_batch_layout.clone(),
                skin_batch_storage_layout.clone(),
                shadow_sample_layout.clone(),
            ],
            vertex: VertexState {
                shader: skin_batch_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: skin_batch_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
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

        // --- depth-only shadow pass pipelines (no color target) -------------
        // Static geometry (world mesh batches + test-scene cubes): pos only.
        let shadow_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-pipeline".to_string(),
            layout: vec![shadow_pass_layout.clone()],
            vertex: VertexState {
                shader: shadow_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![VertexAttribute {
                        location: 0,
                        offset: 0,
                        format: VertexFormat::Float32x3,
                    }],
                }],
            },
            fragment: None,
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
        // World geometry shadow pass: same depth-only shader, but the world
        // vertex stride (pos/uv/normal/lm_uv = 40 bytes; test-scene meshes
        // use the 32-byte scene stride).
        let shadow_world_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-world-pipeline".to_string(),
            layout: vec![shadow_pass_layout.clone()],
            vertex: VertexState {
                shader: shadow_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![VertexAttribute {
                        location: 0,
                        offset: 0,
                        format: VertexFormat::Float32x3,
                    }],
                }],
            },
            fragment: None,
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
        // Alpha-tested world shadow pass: same light transform and world
        // vertex stride, but the fragment stage samples the material base
        // texture (group 1 = the existing per-material bind group; only
        // bindings 0/1 are statically used) and discards cut-out texels
        // (`flora\leaf_wave` and other `AlphaTest` batches) so foliage casts
        // the leaf silhouette instead of solid angular blobs.
        let shadow_world_alpha_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-world-alpha-pipeline".to_string(),
            layout: vec![shadow_pass_layout.clone(), world_texture_layout.clone()],
            vertex: VertexState {
                shader: shadow_alpha_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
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
                shader: shadow_alpha_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Vec::new(),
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
        // Per-instance skinned shadow pass: group 1 is the existing skinned
        // instance bind group (model/tint uniform + palette storage).
        let shadow_skin_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-skin-pipeline".to_string(),
            layout: vec![shadow_pass_layout.clone(), skin_layout.clone()],
            vertex: VertexState {
                shader: shadow_skin_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![
                        VertexAttribute {
                            location: 0,
                            offset: 0,
                            format: VertexFormat::Float32x3,
                        },
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: None,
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
        // Batched skinned shadow pass: group 1 is the existing batch storage
        // bind group (instances + palettes).
        let shadow_skin_batch_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-skin-batch-pipeline".to_string(),
            layout: vec![
                shadow_pass_layout.clone(),
                skin_batch_storage_layout.clone(),
            ],
            vertex: VertexState {
                shader: shadow_skin_batch_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![
                        VertexAttribute {
                            location: 0,
                            offset: 0,
                            format: VertexFormat::Float32x3,
                        },
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: None,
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
        // Alpha-tested skinned shadow pass (per-instance): same light
        // transform, GPU skinning and group 1 instance bind group as
        // `shadow-skin-pipeline`, plus the fragment stage that samples the
        // skinned albedo texture (group 2 = `skin_alpha_layout`) and
        // discards cut-out texels below alpha 0.5 (like the world alpha-test
        // shadow pipeline).
        let shadow_skin_alpha_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-skin-alpha-pipeline".to_string(),
            layout: vec![
                shadow_pass_layout.clone(),
                skin_layout.clone(),
                skin_alpha_layout.clone(),
            ],
            vertex: VertexState {
                shader: shadow_skin_alpha_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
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
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: shadow_skin_alpha_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Vec::new(),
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
        // Alpha-tested skinned shadow pass (batched): group 1 is the existing
        // batch storage bind group (instances + palettes), group 2 the
        // skinned albedo texture + sampler.
        let shadow_skin_batch_alpha_pipeline = device.create_pipeline(&PipelineDesc {
            label: "shadow-skin-batch-alpha-pipeline".to_string(),
            layout: vec![
                shadow_pass_layout.clone(),
                skin_batch_storage_layout.clone(),
                skin_alpha_layout.clone(),
            ],
            vertex: VertexState {
                shader: shadow_skin_batch_alpha_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: SKIN_VERTEX_STRIDE,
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
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Uint32x4,
                        },
                        VertexAttribute {
                            location: 4,
                            offset: 48,
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: shadow_skin_batch_alpha_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Vec::new(),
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

        // --- UI pipeline (pixel-space quads, straight alpha, no depth) --------
        let ui_pipeline = device.create_pipeline(&PipelineDesc {
            label: "ui-pipeline".to_string(),
            layout: vec![quad_layout.clone()],
            vertex: VertexState {
                shader: ui_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: UI_VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![
                        VertexAttribute {
                            location: 0,
                            offset: 0,
                            format: VertexFormat::Float32x2,
                        },
                        VertexAttribute {
                            location: 1,
                            offset: 8,
                            format: VertexFormat::Float32x2,
                        },
                        VertexAttribute {
                            location: 2,
                            offset: 16,
                            format: VertexFormat::Float32x4,
                        },
                        // Corner radius in pixels (SDF rounded rects).
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Float32,
                        },
                        // Draw mode (`3` = MODE_SDF rounded rectangle).
                        VertexAttribute {
                            location: 4,
                            offset: 36,
                            format: VertexFormat::Uint32,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: ui_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: OFFSCREEN_COLOR_FORMAT,
                    blend: BlendMode::AlphaBlend,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: None,
        })?;

        // --- sky pipeline (full-screen triangle at the far plane) -----------
        // Drawn last in the Scene pass at z = 1.0 with a LessEqual depth test
        // and no depth write: only pixels no geometry covered get sky.
        let sky_desc = PipelineDesc {
            label: "sky-pipeline".to_string(),
            layout: vec![sky_layout.clone()],
            vertex: VertexState {
                shader: sky_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: Vec::new(),
            },
            fragment: Some(FragmentState {
                shader: sky_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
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
        };
        let sky_pipeline = device.create_pipeline(&sky_desc)?;

        // --- water pipeline (wave 20B) --------------------------------------
        // `effects\water` materials: transparent pass, alpha blend, depth test
        // on / depth write off (X-Ray `water_soft`). Group 0/1 reuse the world
        // view + material bind groups, group 2 is the pass shadow group, group
        // 3 holds the water uniform, sky atlas and `water_normal` map.
        let water_pipeline = device.create_pipeline(&PipelineDesc {
            label: "water-pipeline".to_string(),
            layout: vec![
                world_layout.clone(),
                world_texture_layout.clone(),
                shadow_sample_layout.clone(),
                water_layout.clone(),
            ],
            vertex: VertexState {
                shader: water_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: water_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend: BlendMode::AlphaBlend,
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
                depth_compare: CompareFunction::Less,
            }),
        })?;

        // --- rain pipeline (wave 20B) ---------------------------------------
        // CPU-built streak quads; alpha blended over the scene, depth tested
        // (occluded by geometry) without writing depth, no culling.
        let rain_pipeline = device.create_pipeline(&PipelineDesc {
            label: "rain-pipeline".to_string(),
            layout: vec![rain_layout.clone(), rain_cover_layout.clone()],
            vertex: VertexState {
                shader: rain_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: RAIN_VERTEX_STRIDE,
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
                            format: VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: rain_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend: BlendMode::AlphaBlend,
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
                depth_compare: CompareFunction::Less,
            }),
        })?;
        // --- weather effects v2 pipeline (plan 38 §2) ------------------------
        // Bolt ribbons + flare glows from the CPU-built quads: additive blending
        // (`One/One`), depth tested against the scene (occluded by geometry, no
        // depth write), no culling. Drawn after the sky / inside Transparent.
        let fx_pipeline = device.create_pipeline(&PipelineDesc {
            label: "weather-fx-pipeline".to_string(),
            layout: vec![fx_layout.clone()],
            vertex: VertexState {
                shader: lightning_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: FX_VERTEX_STRIDE,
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
                            format: VertexFormat::Float32x4,
                        },
                        VertexAttribute {
                            location: 3,
                            offset: 36,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: lightning_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend: BlendMode::Additive,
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
                depth_compare: CompareFunction::Less,
            }),
        })?;
        // --- bullet visual FX pipeline (tracers, muzzle flashes, impacts) ---
        // Additive lights and translucent dust share a vertex layout (44 B)
        // and group 0, the single-uniform `fx_layout` (per-view
        // `BulletFxUniform`: view_proj + camera planes). Depth-tested against
        // the scene (occluded by geometry, no depth write), no culling.
        let dust_depth_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "dust-depth-layout".to_string(),
            entries: vec![BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture2DDepth,
            }],
        })?;
        let bullet_pipeline = |label: &str, blend, dust: bool| device.create_pipeline(&PipelineDesc {
            label: label.to_string(),
            layout: if dust {
                vec![fx_layout.clone(), dust_depth_layout.clone()]
            } else {
                vec![fx_layout.clone()]
            },
            vertex: VertexState {
                shader: bullet_fx_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: BULLET_FX_VERTEX_STRIDE,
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
                            format: VertexFormat::Float32x4,
                        },
                        VertexAttribute {
                            location: 3,
                            offset: 36,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: bullet_fx_shader.clone(),
                entry_point: if dust { "fs_dust" } else { "fs_main" }.to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: (!dust).then_some(DepthStencilDesc {
                format: DEPTH_FORMAT,
                depth_write: false,
                depth_compare: CompareFunction::Less,
            }),
        });
        let bullet_fx_pipeline = bullet_pipeline("bullet-fx-pipeline", BlendMode::Additive, false)?;
        let bullet_dust_pipeline = bullet_pipeline("bullet-dust-pipeline", BlendMode::AlphaBlend, true)?;

        // World textures tile across level surfaces: repeat addressing, linear
        // filtering with linear mip blending and anisotropic filtering (clamped
        // by the adapter); works for any texture size (not only powers of two).
        let world_sampler = device.create_sampler(&SamplerDesc {
            label: "world-repeat".to_string(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            mipmap_filter: rhi::FilterMode::Linear,
            anisotropy: Some(8),
            address_u: rhi::AddressMode::Repeat,
            address_v: rhi::AddressMode::Repeat,
            address_w: rhi::AddressMode::Repeat,
        })?;


        // Lightmaps are baked atlases: clamp sampling so neighbouring pages do
        // not bleed in at the UV border.
        let world_lmap_sampler = device.create_sampler(&SamplerDesc {
            label: "world-lmap-clamp".to_string(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            mipmap_filter: rhi::FilterMode::Linear,
            anisotropy: None,
            address_u: rhi::AddressMode::ClampToEdge,
            address_v: rhi::AddressMode::ClampToEdge,
            address_w: rhi::AddressMode::ClampToEdge,
        })?;
        // --- sampler + procedural checker texture ---------------------------
        let sampler = device.create_sampler(&SamplerDesc {
            label: "linear-clamp".to_string(),
            mag_filter: rhi::FilterMode::Linear,
            min_filter: rhi::FilterMode::Linear,
            mipmap_filter: rhi::FilterMode::Nearest,
            anisotropy: None,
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

        // --- water group resources (wave 20B) --------------------------------
        // 1x1 white / neutral-normal fallbacks so the water bind group always
        // exists: without a weather sky texture the shader reflects the
        // analytic gradient, without `water_normal` the surface stays flat.
        let water_fallback = device.create_texture_with_data(
            &TextureDesc::new(
                "water-fallback",
                1,
                1,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &[255, 255, 255, 255],
        )?;
        let water_normal_fallback = device.create_texture_with_data(
            &TextureDesc::new(
                "water-normal-fallback",
                1,
                1,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &[128, 128, 255, 255],
        )?;
        let water_uniform = device.create_buffer(&BufferDesc::new(
            "water-uniform",
            WATER_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&water_uniform, 0, &[0u8; WATER_UNIFORM_BYTES as usize]);
        let ice_uniform = device.create_buffer(&BufferDesc::new(
            "water-ice", ICE_BYTES, BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        device.write_buffer(&ice_uniform, 0, &[0; ICE_BYTES as usize]);
        let water_bind_group = make_water_bind_group(
            &*device, &water_layout, &water_uniform, &ice_uniform, &world_lmap_sampler, &world_sampler,
            &water_fallback, &water_normal_fallback, &water_fallback,
        )?;

        // --- rain streak resources (wave 20B, second layer wave 24) --------
        // One reusable vertex buffer per view of `RAIN_BUFFER_QUADS` quads
        // (3000 = 1.2x the single-layer maximum so the optional second far
        // layer fits in the same buffer / one draw call), 4 vertices of 36
        // bytes each — allocated in the per-view loop below — a static index
        // buffer (0,1,2, 2,1,3 per quad) and a procedural 8x32 streak texture
        // used until the app supplies `fx\fx_rain`.
        let rain_vb_bytes = (RAIN_BUFFER_QUADS * 4 * RAIN_VERTEX_STRIDE as usize) as u64;
        let rain_ib_bytes = (RAIN_BUFFER_QUADS * 6 * 4) as u64;
        let rain_ib = device.create_buffer(&BufferDesc::new(
            "rain-ib",
            rain_ib_bytes,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        let mut rain_indices: Vec<u32> = Vec::with_capacity(RAIN_BUFFER_QUADS * 6);
        for q in 0..RAIN_BUFFER_QUADS as u32 {
            let base = q * 4;
            rain_indices.extend_from_slice(&[base, base + 1, base + 2, base + 2, base + 1, base + 3]);
        }
        let rain_ib_bytes: Vec<u8> = rain_indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        device.write_buffer(&rain_ib, 0, &rain_ib_bytes);
        let rain_streak_tex = device.create_texture_with_data(
            &TextureDesc::new(
                "rain-streak-fallback",
                8,
                32,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &rain_streak_texture_rgba8(),
        )?;
        let autumn_leaf_texture = device.create_texture_with_data(
            &TextureDesc::new(
                "autumn-leaf-fallback",
                1,
                1,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &[255, 255, 255, 255],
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
        let views = if optic_views {
            crate::view::optic_views(primary_size)
        } else if demo_views {
            default_views(primary_size)
        } else {
            vec![crate::view::primary_view()]
        };

        // Plan 94 D2: the real device limits are validated against every
        // frame target of this primary size and the computed extra-view
        // sizes before the first texture is created.
        crate::size_budget::validate_plan(
            &device.capabilities(),
            &crate::size_budget::TargetPlanOptions {
                width: primary_size.0,
                height: primary_size.1,
                demo_views,
                optic_views,
                hdr,
                deferred: false,
                shadow: None,
                msaa_samples: 1,
                history_targets: 0,
                budget_bytes: None,
            },
        )
        .map_err(|e| e.into_rhi("renderer init"))?;

        // Instanced detail objects (`level.details`): the HDR / legacy
        // variant of `details.wgsl` is compiled once here; models, the atlas
        // and the per-view instances arrive later through `set_details` /
        // `set_details_view`.
        let details_init = crate::details_render::DetailsRender::new(
            &*device,
            hdr,
            &world_layout,
            &shadow_sample_layout,
            &env_buffer,
            views.len(),
        )?;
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
                scene_color_format,
                TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_SRC,
            ))?;
            view_targets.push(ViewTargetGpu {
                width: w,
                height: h,
                texture,
            });
        }
        // LDR output target of the Primary view: separate Rgba8 texture in
        // HDR mode (tone map + composite + UI destination); in legacy mode
        // the Primary scene target itself.
        let ldr_target = if hdr {
            let texture = device.create_texture(&TextureDesc::new(
                "primary-ldr",
                primary_size.0,
                primary_size.1,
                OFFSCREEN_COLOR_FORMAT,
                TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_SRC,
            ))?;
            ViewTargetGpu {
                width: primary_size.0,
                height: primary_size.1,
                texture,
            }
        } else {
            ViewTargetGpu {
                width: view_targets[0].width,
                height: view_targets[0].height,
                texture: view_targets[0].texture.clone(),
            }
        };

        // --- per-view object uniforms + bind groups -------------------------
        let mut object_models = scene_objects();
        object_models.push(ground_transform());
        let mut view_objects: Vec<Vec<ObjectGpu>> = Vec::with_capacity(views.len());
        for (vi, _view) in views.iter().enumerate() {
            let mut objs = Vec::with_capacity(object_models.len());
            for (oi, _) in object_models.iter().enumerate() {
                let uniform = device.create_buffer(&BufferDesc::new(
                    &format!("view{vi}-obj{oi}-uniform"),
                    144,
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
                                size: 144,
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
                        BindGroupEntry {
                            binding: 3,
                            resource: BindingResource::UniformBuffer {
                                buffer: env_buffer.clone(),
                                offset: 0,
                                size: ENV_UNIFORM_BYTES,
                            },
                        },
                    ],
                })?;
                objs.push(ObjectGpu { uniform, bind_group });
            }
            view_objects.push(objs);
        }
        // --- shadow (CSM) GPU resources --------------------------------------
        // Pass uniforms + bind groups are fixed to MAX_SHADOW_CASCADES per view
        // and created once; the sampling bind groups start with a dummy 1x1
        // depth map and are rebuilt by `set_shadows` when cascade maps are
        // first allocated or their resolution/cascade count changes.
        let dummy_depth = device.create_texture(&TextureDesc::new(
            "shadow-dummy-depth",
            1,
            1,
            DEPTH_FORMAT,
            TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING,
        ))?;
        let make_pass_buf = |label: &str, size: u64| -> Result<Buffer, RhiError> {
            device.create_buffer(&BufferDesc::new(
                label,
                size,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))
        };
        let make_pass_bg = |label: &str, buf: &Buffer, size: u64| -> Result<BindGroup, RhiError> {
            device.create_bind_group(&BindGroupDesc {
                label: label.to_string(),
                layout: shadow_pass_layout.clone(),
                entries: vec![BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: buf.clone(),
                        offset: 0,
                        size,
                    },
                }],
            })
        };
        let n_views = views.len();
        let n_objects = object_models.len();
        let n_casc = MAX_SHADOW_CASCADES as usize;
        let mut sample_uniforms: Vec<Buffer> = Vec::with_capacity(n_views);
        let mut sample_bind_groups: Vec<BindGroup> = Vec::with_capacity(n_views);
        let mut world_pass_uniforms: Vec<Vec<Buffer>> = Vec::with_capacity(n_views);
        let mut world_pass_bgs: Vec<Vec<BindGroup>> = Vec::with_capacity(n_views);
        let mut object_pass_uniforms: Vec<Vec<Vec<Buffer>>> = Vec::with_capacity(n_views);
        let mut object_pass_bgs: Vec<Vec<Vec<BindGroup>>> = Vec::with_capacity(n_views);
        let mut skin_pass_uniforms: Vec<Vec<Buffer>> = Vec::with_capacity(n_views);
        let mut skin_pass_bgs: Vec<Vec<BindGroup>> = Vec::with_capacity(n_views);
        let mut batch_pass_uniforms: Vec<Vec<Buffer>> = Vec::with_capacity(n_views);
        let mut batch_pass_bgs: Vec<Vec<BindGroup>> = Vec::with_capacity(n_views);
        // --- clouds (wave 21, `clouds.rs`) -----------------------------------
        // One 256x256 tileable noise tile (256 KB, generated once in Rust) and
        // one `CloudUniform` (256 bytes) per view, shared by the sky pass
        // (group 0 binding 6) and the shadow sample group (5/6/7).
        let clouds_noise = upload_world_texture(
            &*device,
            "clouds-noise",
            &WorldTexture::rgba8(
                crate::clouds::CLOUD_NOISE_SIZE,
                crate::clouds::CLOUD_NOISE_SIZE,
                crate::clouds::cloud_noise_texture(),
            ),
        )?;
        let mut clouds_uniforms: Vec<Buffer> = Vec::with_capacity(n_views);
        for vi in 0..n_views {
            let buf = device.create_buffer(&BufferDesc::new(
                &format!("clouds-uniform-{vi}"),
                CLOUD_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&buf, 0, &[0u8; CLOUD_UNIFORM_BYTES as usize]);
            clouds_uniforms.push(buf);
        }
        for vi in 0..n_views {
            let su = make_pass_buf(
                &format!("shadow-sample-uniform-{vi}"),
                SHADOW_UNIFORM_BYTES,
            )?;
            device.write_buffer(&su, 0, &[0u8; SHADOW_UNIFORM_BYTES as usize]);
            let sbg = device.create_bind_group(&BindGroupDesc {
                label: format!("shadow-sample-bg-{vi}"),
                layout: shadow_sample_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: su.clone(),
                            offset: 0,
                            size: SHADOW_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(dummy_depth.clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Texture(dummy_depth.clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Texture(dummy_depth.clone()),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Texture(dummy_depth.clone()),
                    },
                    BindGroupEntry {
                        binding: 5,
                        resource: BindingResource::UniformBuffer {
                            buffer: clouds_uniforms[vi].clone(),
                            offset: 0,
                            size: CLOUD_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 6,
                        resource: BindingResource::Texture(clouds_noise.clone()),
                    },
                    BindGroupEntry {
                        binding: 7,
                        resource: BindingResource::Sampler(world_sampler.clone()),
                    },
                ],
            })?;
            sample_uniforms.push(su);
            sample_bind_groups.push(sbg);
            let mut wu = Vec::with_capacity(n_casc);
            let mut wb = Vec::with_capacity(n_casc);
            let mut ou = Vec::with_capacity(n_casc);
            let mut ob = Vec::with_capacity(n_casc);
            let mut sku = Vec::with_capacity(n_casc);
            let mut skb = Vec::with_capacity(n_casc);
            let mut bu = Vec::with_capacity(n_casc);
            let mut bb = Vec::with_capacity(n_casc);
            for c in 0..n_casc {
                let u = make_pass_buf(
                    &format!("shadow-world-v{vi}-c{c}"),
                    SHADOW_PASS_UNIFORM_BYTES,
                )?;
                wb.push(make_pass_bg(
                    &format!("shadow-world-v{vi}-c{c}-bg"),
                    &u,
                    SHADOW_PASS_UNIFORM_BYTES,
                )?);
                wu.push(u);
                let mut ouc = Vec::with_capacity(n_objects);
                let mut obc = Vec::with_capacity(n_objects);
                for oi in 0..n_objects {
                    let u = make_pass_buf(
                        &format!("shadow-obj-v{vi}-c{c}-o{oi}"),
                        SHADOW_PASS_UNIFORM_BYTES,
                    )?;
                    obc.push(make_pass_bg(
                        &format!("shadow-obj-v{vi}-c{c}-o{oi}-bg"),
                        &u,
                        SHADOW_PASS_UNIFORM_BYTES,
                    )?);
                    ouc.push(u);
                }
                ou.push(ouc);
                ob.push(obc);
                let u = make_pass_buf(
                    &format!("shadow-skin-v{vi}-c{c}"),
                    SHADOW_PASS_UNIFORM_BYTES,
                )?;
                skb.push(make_pass_bg(
                    &format!("shadow-skin-v{vi}-c{c}-bg"),
                    &u,
                    SHADOW_PASS_UNIFORM_BYTES,
                )?);
                sku.push(u);
                let u = make_pass_buf(
                    &format!("shadow-batch-v{vi}-c{c}"),
                    SHADOW_BATCH_UNIFORM_BYTES,
                )?;
                bb.push(make_pass_bg(
                    &format!("shadow-batch-v{vi}-c{c}-bg"),
                    &u,
                    80,
                )?);
                bu.push(u);
            }
            world_pass_uniforms.push(wu);
            world_pass_bgs.push(wb);
            object_pass_uniforms.push(ou);
            object_pass_bgs.push(ob);
            skin_pass_uniforms.push(sku);
            skin_pass_bgs.push(skb);
            batch_pass_uniforms.push(bu);
            batch_pass_bgs.push(bb);
        }
        let shadow_gpu = ShadowGpu {
            dummy_depth,
            sample_uniforms,
            sample_bind_groups,
            cascade_textures: Vec::new(),
            alloc: None,
            world_pass_uniforms,
            world_pass_bgs,
            object_pass_uniforms,
            object_pass_bgs,
            skin_pass_uniforms,
            skin_pass_bgs,
            batch_pass_uniforms,
            batch_pass_bgs,
        };

        // --- sky pass GPU state: per-view uniforms + bind groups -----------
        // The 1x1 white fallback keeps the atlas / clouds bindings valid while
        // no weather texture is bound (`sky_params.y/z` then select the
        // procedural gradient and skip the cloud layer).
        let sky_fallback = device.create_texture_with_data(
            &TextureDesc::new(
                "sky-fallback",
                1,
                1,
                Format::Rgba8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &[255, 255, 255, 255],
        )?;
        let mut sky_uniforms = Vec::with_capacity(views.len());
        let mut sky_bind_groups = Vec::with_capacity(views.len());
        for vi in 0..views.len() {
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("sky-uniform-{vi}"),
                SKY_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; SKY_UNIFORM_BYTES as usize]);
            let bind_group = make_sky_bind_group(
                &*device,
                &sky_layout,
                &uniform,
                &env_buffer,
                &world_lmap_sampler,
                &world_sampler,
                &sky_fallback,
                // The initial mode is procedural. This must also work
                // without ever loading a weather cube or legacy texture.
                &clouds_noise,
                &clouds_uniforms[vi],
            )?;
            sky_uniforms.push(uniform);
            sky_bind_groups.push(bind_group);
        }
        let sky_gpu = SkyGpu {
            uniforms: sky_uniforms,
            bind_groups: sky_bind_groups,
            fallback: sky_fallback,
            sky_texture: None,
            event: EventSky::default(),
            clouds_texture: None,
        };

        // --- rain per-view buffers, uniforms + bind groups (wave 20B) --------
        let mut rain_vbs = Vec::with_capacity(views.len());
        let mut rain_uniforms = Vec::with_capacity(views.len());
        let mut rain_bind_groups = Vec::with_capacity(views.len());
        for vi in 0..views.len() {
            // One vertex buffer per view: each view's streak cloud is spawned
            // around that view's own camera (see `prepare_frame_weather`).
            let rain_vb = device.create_buffer(&BufferDesc::new(
                &format!("rain-vb-{vi}"),
                rain_vb_bytes,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?;
            rain_vbs.push(rain_vb);
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("rain-uniform-{vi}"),
                RAIN_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; RAIN_UNIFORM_BYTES as usize]);
            let bind_group = device.create_bind_group(&BindGroupDesc {
                label: format!("rain-bg-{vi}"),
                layout: rain_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: RAIN_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(rain_streak_tex.clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Sampler(sampler.clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::UniformBuffer {
                            buffer: env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Texture(autumn_leaf_texture.clone()),
                    },
                ],
            })?;
            rain_uniforms.push(uniform);
            rain_bind_groups.push(bind_group);
        }
        // --- weather effects v2 GPU state (plan 38 §2) -----------------------
        // One additive vertex buffer per view (the quads are built around that
        // view's camera), one `FxUniform` per view, shared quad index buffer.
        let fx_vb_bytes = (FX_MAX_QUADS * 4 * FX_VERTEX_STRIDE as usize) as u64;
        let mut fx_vbs = Vec::with_capacity(views.len());
        let mut fx_uniforms = Vec::with_capacity(views.len());
        let mut fx_bind_groups = Vec::with_capacity(views.len());
        for vi in 0..views.len() {
            let vb = device.create_buffer(&BufferDesc::new(
                &format!("fx-vb-{vi}"),
                fx_vb_bytes,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?;
            fx_vbs.push(vb);
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("fx-uniform-{vi}"),
                FX_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; FX_UNIFORM_BYTES as usize]);
            let bg = device.create_bind_group(&BindGroupDesc {
                label: format!("fx-bg-{vi}"),
                layout: fx_layout.clone(),
                entries: vec![BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: uniform.clone(),
                        offset: 0,
                        size: FX_UNIFORM_BYTES,
                    },
                }],
            })?;
            fx_uniforms.push(uniform);
            fx_bind_groups.push(bg);
        }
        let fx_gpu = FxGpu {
            vbs: fx_vbs,
            ib: rain_ib.clone(),
            uniforms: fx_uniforms,
            bind_groups: fx_bind_groups,
            staging: Vec::new(),
            staging_bytes: Vec::new(),
            view_quads: vec![0; views.len()],
        };
        // --- bullet visual FX GPU state --------------------------------------
        // One additive vertex buffer per view (quads built around that view's
        // own camera), one 80-byte uniform per view, shared quad index buffer.
        let bullet_fx_vb_bytes = ((BULLET_FX_MAX_QUADS + crate::bullet_fx::MARK_MAX) * 4 * BULLET_FX_VERTEX_STRIDE as usize) as u64;
        let mut bullet_fx_vbs = Vec::with_capacity(views.len());
        let mut bullet_fx_uniforms = Vec::with_capacity(views.len());
        let mut bullet_fx_bind_groups = Vec::with_capacity(views.len());
        for vi in 0..views.len() {
            let vb = device.create_buffer(&BufferDesc::new(
                &format!("bullet-fx-vb-{vi}"),
                bullet_fx_vb_bytes,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?;
            bullet_fx_vbs.push(vb);
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("bullet-fx-uniform-{vi}"),
                BULLET_FX_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; BULLET_FX_UNIFORM_BYTES as usize]);
            let bg = device.create_bind_group(&BindGroupDesc {
                label: format!("bullet-fx-bg-{vi}"),
                layout: fx_layout.clone(),
                entries: vec![BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: uniform.clone(),
                        offset: 0,
                        size: BULLET_FX_UNIFORM_BYTES,
                    },
                }],
            })?;
            bullet_fx_uniforms.push(uniform);
            bullet_fx_bind_groups.push(bg);
        }
        let bullet_fx_gpu = BulletFxGpu {
            vbs: bullet_fx_vbs,
            ib: rain_ib.clone(),
            uniforms: bullet_fx_uniforms,
            bind_groups: bullet_fx_bind_groups,
            staging: Vec::new(),
            staging_bytes: Vec::new(),
            view_quads: vec![0; views.len()],
            dust_quads: vec![0; views.len()],
        };
        // --- laser dot glow GPU state (Primary and gameplay lens) --------------------
        // One single-quad vertex buffer + one 80-byte uniform (shared
        // `fx_layout`) and its bind group; the index buffer is the shared quad
        // one (`rain_ib`). Nothing is written or drawn while no dot is set.
        let make_dot = || -> Result<LaserDotGpu, RhiError> {
            let laser_dot_vb = device.create_buffer(&BufferDesc::new(
                "laser-dot-vb",
                LASER_DOT_VERTEX_BYTES as u64,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?;
            let laser_dot_uniform = device.create_buffer(&BufferDesc::new(
                "laser-dot-uniform",
                BULLET_FX_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&laser_dot_uniform, 0, &[0u8; BULLET_FX_UNIFORM_BYTES as usize]);
            let laser_dot_bg = device.create_bind_group(&BindGroupDesc {
                label: "laser-dot-bg".to_string(),
                layout: fx_layout.clone(),
                entries: vec![BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: laser_dot_uniform.clone(),
                        offset: 0,
                        size: BULLET_FX_UNIFORM_BYTES,
                    },
                }],
            })?;
            Ok(LaserDotGpu {
                vb: laser_dot_vb,
                uniform: laser_dot_uniform,
                bind_group: laser_dot_bg,
                staging: Vec::new(),
                staging_bytes: Vec::new(),
                quads: 0,
            })
        };
        let laser_dot_gpu = make_dot()?;
        let lens_dot_gpu = optic_views.then(make_dot).transpose()?;
        let rain_gpu = RainGpu {
            sources: (0..rain_vbs.len()).collect(),
            vbs: rain_vbs,
            ib: rain_ib,
            texture: rain_streak_tex.clone(),
            fallback: rain_streak_tex,
            leaf_texture: autumn_leaf_texture,
            custom_texture: false,
            uniforms: rain_uniforms,
            bind_groups: rain_bind_groups,
            staging: Vec::new(),
            staging_bytes: Vec::new(),
            quads: 0,
        };


        // --- composite quads (secondary views drawn into Primary) -----------
        // Legacy mode: plain textured quads copied over the Primary scene
        // target. HDR mode: tone mapping quads sampling the HDR scene targets
        // into the LDR output (first the full-screen Primary scene, then the
        // secondary view insets).
        let (sw, sh) = (primary_size.0 as f32, primary_size.1 as f32);
        let mut insert_quads = Vec::new();
        let mut tonemap_quads = Vec::new();
        let initial = TonemapSettings::default();
        for (view, target) in views.iter().zip(&view_targets) {
            let rect = match view.id {
                ViewId::PRIMARY if hdr => [-1.0, 1.0, 2.0, 2.0],
                ViewId::SCOPE_LENS if demo_views => px_rect_ndc(sw - 308.0, 28.0, 280.0, 280.0, sw, sh),
                ViewId::REAR_VIEW if demo_views => px_rect_ndc(28.0, sh - 172.0, 256.0, 144.0, sw, sh),
                _ => continue,
            };
            if hdr {
                tonemap_quads.push(Self::make_tonemap_quad(
                    &*device, &quad_layout, &sampler, &target.texture, rect, &initial,
                )?);
            } else if let Some(quad) =
                Self::make_quad(&*device, &quad_layout, &sampler, &target.texture, rect)?
            {
                insert_quads.push(quad);
            }
        }

        // --- present quad (primary offscreen -> swapchain) ------------------
        let present_quad = match config.surface_format {
            Some(_) => Self::make_quad(
                &*device,
                &quad_layout,
                &sampler,
                &ldr_target.texture,
                [-1.0, 1.0, 2.0, 2.0],
            )?,
            None => None,
        };

        let acc = Acc {
            frames: 0,
            cpu_ms_sum: 0.0,
            encode_ms_sum: 0.0,
            submit_ms_sum: 0.0,
            draw_calls_sum: 0,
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

        // --- profiling: zone names + GPU timestamp layout --------------------
        // Zone names must be `'static`: leak them once per view.
        let mut view_build_zones: Vec<&'static str> = Vec::with_capacity(views.len());
        let mut view_encode_zones: Vec<&'static str> = Vec::with_capacity(views.len());
        for view in views.iter() {
            view_build_zones.push(Box::leak(
                format!("render/view/{}/build", view.name).into_boxed_str(),
            ));
            view_encode_zones.push(Box::leak(
                format!("render/view/{}/encode", view.name).into_boxed_str(),
            ));
        }
        // GPU pass slots are (re)built from the shadow settings: the shadow
        // passes shift the Scene/Composite/Ui marks by the cascade count.
        let present_mark_base = views.len() as u32 * GPU_SLOTS_PER_VIEW;
        let max_marks = present_mark_base + GPU_PRESENT_SLOTS;
        // A live Tracy session also needs timestamps in Tracy-only mode.
        let profile = gwe_profiler::mode();
        let gpu_timers = if device.capabilities().rt
            || profile.collects_metrics()
            || (profile.emits_tracy() && gwe_profiler::tracy_running())
        {
            match device.create_gpu_timers(max_marks) {
                Ok(Some(t)) => {
                    log::info!("renderer: GPU timestamps enabled ({max_marks} marks)");
                    Some(t)
                }
                Ok(None) => {
                    log::info!(
                        "renderer: GPU timestamps requested but not supported by the adapter"
                    );
                    None
                }
                Err(e) => {
                    log::warn!("renderer: GPU timer creation failed: {e}");
                    None
                }
            }
        } else {
            None
        };
        let gpu_lag = if gpu_timers.is_some() {
            device.gpu_timer_lag().max(1) as usize
        } else {
            0
        };
        let gpu_marks = GpuMarkAccounting::new(gpu_lag);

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

        // Parallel view encoding: one worker per view, never one per core.
        let parallel_encode = device.capabilities().parallel_encoding;
        let requested = if parallel_encode {
            {
                let jobs = if matches!(std::env::var("GWE_CROWD_HIZ").as_deref(), Ok("1" | "auto" | "force")) {
                    views.len().max(2)
                } else { views.len() };
                view_worker_budget(std::thread::available_parallelism().map_or(1, usize::from), jobs)
            }
        } else {
            0
        };
        let encode_pool = if requested > 0 {
            match rayon::ThreadPoolBuilder::new()
                .num_threads(requested)
                .thread_name(|i| format!("gwe-encode-{i}"))
                .build()
            {
                Ok(pool) => Some(pool),
                Err(error) => {
                    log::warn!("renderer: failed to create {requested} encode workers, using serial views ({error})");
                    None
                }
            }
        } else {
            None
        };
        let width = encode_pool
            .as_ref()
            .map_or(0, |pool| pool.install(rayon::current_num_threads));
        log::info!("cpu pools: encode_requested={requested} encode_actual={width}");
        gwe_profiler::plot("cpu/encode_threads", width as f64);
        let mut me = Self {
            device: device.clone(),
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
            world_layout,
            world_texture_layout,
            seasonal_leaves_uniform,
            unseasonal_leaves_uniform,
            seasonal_leaves: [0.; 4],
            tree_wind_uniform,
            still_canopy_uniform,
            tree_wind_strength: 1.0,
            uploaded_tree_wind: [0.; 4],
            world_pipeline,
            world_blend_pipeline,
            world_additive_pipeline,
            skin_layout,
            skin_pipeline,
            skin_batch_layout,
            skin_batch_storage_layout,
            skin_alpha_layout,
            skin_batch_pipeline,
            world_sampler,
            world_lmap_sampler,
            quad_pipelines,
            env_buffer,
            underground: false,
            flashlight: false,
            indoor_lamps: Vec::new(),
            local_casters: Vec::new(),
            cutaway: CutawaySettings::default(),
            cutaway_points: Vec::new(),
            cutaway_contacts: false,
            cutaway_uniform,
            cutaway_uploaded: [0.0; crate::cutaway::CUTAWAY_UNIFORM_FLOATS],
            environment: Environment::default(),
            weather_base_env: None,
            ui_pipeline,
            ui_uniform,
            ui: UiGpu::new(),
            next_dynamic: Vec::new(),
            ray_lighting: None,
            ray_history: None,
            ray_budget: 1.0,
            ray_options: RayOptions::default(),
            ray_controller: ray_budget::Controller::new(60),
            world: None,
            skinned: None,
            skin_parts: Vec::new(),
            crowd_options: crate::CrowdOptions {
                lod: false,
                cull: false,
                ..Default::default()
            },
            crowd_stats: Default::default(),
            crowd_hiz_enabled: matches!(std::env::var("GWE_CROWD_HIZ").as_deref(), Ok("1" | "auto" | "force")) && device.indirect_first_instance() && device.capabilities().supports_depth_cull(),
            crowd_hiz_forced: std::env::var("GWE_CROWD_HIZ").as_deref() == Ok("force"),
            crowd_hiz: Default::default(),
            ray_actors: local_skin::RayActors::default(),
            ray_npc_detail: 1,
            crowd_actors: Vec::new(),
            crowd_color_distance: f32::INFINITY,
            crowd_indices: Vec::new(),
            hud_skinned: HudSkinnedGpu::new(),
            hud_fov: None,
            details: details_init,
            view_targets,
            view_objects,
            object_models,
            test_scene: TestSceneMode::Auto,
            last_test_scene_active: true,
            test_scene_uniform_writes: AtomicU32::new(0),
            test_scene_shadow_uniform_writes: AtomicU32::new(0),
            test_scene_scene_draws: AtomicU32::new(0),
            test_scene_shadow_draws: AtomicU32::new(0),
            insert_quads,
            optic: None,
            scope_materials: None,
            optic_visible: false,
            present_quad,
            hdr,
            ldr_target,
            tonemap_pipeline,
            tonemap_quads,
            shadow_settings: ShadowSettings::default(),
            tonemap: TonemapSettings::default(),
            shadow_sample_layout,
            shadow_pass_layout,
            shadow_pipeline,
            shadow_world_pipeline,
            shadow_world_alpha_pipeline,
            shadow_skin_pipeline,
            shadow_skin_batch_pipeline,
            shadow_skin_alpha_pipeline,
            shadow_skin_batch_alpha_pipeline,
            shadow_gpu,
            shadow_last: ShadowFrameStat::default(),
            sky_layout,
            sky_pipeline,
            sky_desc,
            cloud_history: None,
            sky_gpu,
            sky: SkySettings::default(),
            contact_ao: false,
            gtao: false,
            startup_writes: StartupWrites::default(),
            contact_shadows: false,
            local_bounce: false,
            indirect_quality: [1, 1],
            ray_strength: [20, 20],
            history_weight: 0.65,
            visual_flags: DEFAULT_VISUAL_FLAGS,
            floor_probes: false,
            deferred: false,
            gbuffer_pipelines: None,
            gbuffer: Vec::new(),
            pool: TransientPool::new(),
        sky_cube_bound: false,
        authored_sky: false,
        sky_clock: Default::default(),
        original_sky_day: None,
        leaf_litter: 0.,
        snow_cover: [0.; 2],
        snow_mesh: Default::default(),
        snow_tracks: Default::default(),
        snow_track_buffer,
        snow_visible: false,
        sky_lut: Default::default(),
        clouds_bound: false,
        last_pipeline_cache_save: std::time::Instant::now(),
        pipeline_cache_writer,
        clouds_gpu: CloudsGpu {
            noise: clouds_noise,
            uniforms: clouds_uniforms,
        },
        clouds: CloudSettings::default(),
        cloud_profile: CloudProfile::empty(),
        cloud_brightness: 1.0,
        cloud_convection: Default::default(),
        clouds_legacy: false,
        water_pipeline,
        water_layout,
        water_bind_group,
        water_uniform,
        ice_uniform,
        water_ice: [0.; 4],
        uploaded_ice: [0.; 4],
        ice_surface: [0.; ICE_FLOATS - 4],
        uploaded_surface: [0.; ICE_FLOATS - 4],
        water_enabled: false,
        water_ssr: false,
        water_contacts: [[0., 0., 0., -10.]; 4],
        water_sky_tex: None,
        water_normal_tex: None,
        water_fallback,
        water_normal_fallback,
        water_mode_requested: WaterMode::Xray,
        water_mode: WaterMode::Xray,
        water_preparing: None,
        water_high: None,
        water_high_retired: Vec::new(),
        water_high_error: None,
        water_high_failed_gen: None,
        water_bindings_gen: 0,
        water_intensity: 1.0,
        rain_pipeline,
        rain_layout,
        rain_cover_layout,
        rain_cover_fallback,
        rain: RainSettings::default(),
        snowfall: Snowfall::default(),
        autumn_leaves: 0.0,
        rain_gpu,
        weather_visual: WeatherVisualSettings::default(),
        puddle_level: None,
        env_visual_dirty: false,
        fx_pipeline,
        fx_layout,
        fx_gpu,
        fx: WeatherFxSettings::default(),
        fx_flash: None,
        fx_flash_intensity: 0.0,
        fx_env_flashed: false,
        breath: Default::default(),
        bullet_fx: BulletFx::new(),
        bullet_fx_pipeline,
        bullet_dust_pipeline,
        dust_depth_layout,
        bullet_fx_gpu,
        laser_dot: None,
        laser_dot_gpu,
        lens_dot_gpu,
        weather_cycle: None,
        anim_time: 0.0,
            optic_views: optic_views.then_some([true, false, false]),
            shared_scope_csm: optic_views,
            frame_index: 0,
            submit_stamp: None,
            acc,
            parallel_encode,
            encode_pool,
            submitted: Vec::new(),
            last_draw_hint: 0,
            world_generation: 0,
            last_gpu_passes: Vec::new(),
            gpu_timers,
            gpu_marks,
            view_build_zones,
            view_encode_zones,
            present_mark_base,
            scratch_active: Vec::new(),
            scratch_results: Vec::new(),
            present_fg: None,
            present_dst: crate::framegraph::ResourceId(0),
            present_format: None,
        };
        me.rebuild_gpu_slots();
        me.last_pipeline_cache_save = std::time::Instant::now();
        // One extraction of the backend pipeline cache blob serves both the
        // asynchronous write and the startup log size.
        let blob_len = me.submit_pipeline_cache_snapshot();
        log::info!("renderer: {}", crate::shader_cache::stats_line(blob_len));
        Ok(me)
    }

    /// Uploads the detail model set (X-Ray `level.details`: grass / clutter)
    /// and its `build_details` alpha-tested atlas. Details draw one instanced
    /// call per model with the per-view instances of
    /// [`Renderer::set_details_view`]; without instances nothing is drawn.
    /// An empty / invalid mesh or atlas is reported as an error (never a
    /// panic) and keeps the previous upload.
    pub fn set_details(
        &mut self,
        mesh: &DetailMesh,
        atlas: &WorldTexture,
    ) -> Result<DetailsStats, RhiError> {
        let _z = gwe_profiler::zone!("render/details_upload");
        self.details.set(&*self.device, &self.world_sampler, mesh, atlas, &self.startup_writes)
    }

    /// Uploads one view's detail draw list and instance stream (32 B per
    /// instance, one `write_buffer` into a grow-as-needed per-view buffer).
    /// Empty lists clear that view's details.
    pub fn set_details_view(
        &mut self,
        view_index: usize,
        draws: &[DetailDraw],
        instances: &[DetailInstanceGpu],
    ) -> Result<(), RhiError> {
        self.details.set_view(&*self.device, view_index, draws, instances)
    }

    /// Drops the uploaded detail models / atlas and every view's draw list
    /// (the detail pipelines and per-view buffers stay allocated).
    pub fn clear_details(&mut self) {
        self.details.clear();
    }

    /// Uploads static world geometry (a real level) with a single base
    /// texture; it is then drawn in the scene pass of every view.
    ///
    /// `mesh` carries interleaved `pos(3f) uv(2f) normal(3f)` vertices plus
    /// `u32` triangle indices; `texture` carries tightly packed RGBA8 pixels.
    /// An empty mesh clears the current world. Malformed input is reported as
    /// an error (never a panic).
    ///
    /// Thin wrapper around [`Renderer::set_world_batches`] (one batch covering
    /// all indices); levels with per-material textures use that method.
    pub fn set_world(
        &mut self,
        mesh: &WorldMesh,
        texture: &WorldTexture,
    ) -> Result<WorldStats, RhiError> {
        if mesh.is_empty() || mesh.indices.len() < 3 {
            self.clear_world();
            return Ok(WorldStats::default());
        }
        let batches = [MaterialBatch {
            index_start: 0,
            index_count: mesh.indices.len() as u32,
            texture: 0,
            ..Default::default()
        }];
        self.set_world_batches(mesh, std::slice::from_ref(texture), &batches)
    }

    /// Uploads static world geometry (a real level) as a set of material
    /// batches sharing one vertex and index buffer.
    ///
    /// Every [`MaterialBatch`] draws `index_count` indices starting at
    /// `index_start` with `textures[batch.texture]`: one draw call per batch
    /// and view. Batches are stably sorted by texture, so consecutive draws
    /// reuse the same bind group. An empty mesh or an empty batch list clears
    /// the current world; malformed input is an error (never a panic).
    pub fn set_world_batches(
        &mut self,
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
    ) -> Result<WorldStats, RhiError> {
        self.set_world_batches_with_rain_cover(mesh, textures, batches, None)
    }

    /// Uploads a level with an optional, immutable precipitation cover field.
    pub fn set_world_batches_with_rain_cover(
        &mut self,
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
        rain_cover: Option<&crate::rain_cover::RainCover>,
    ) -> Result<WorldStats, RhiError> {
        self.upload_world_paced(mesh, textures, batches, rain_cover, 16 << 20, |_, _| Ok(()))
    }

    /// Record the transform used by a successful rigid vertex upload.
    pub fn set_world_rigid_pose(
        &mut self,
        vertices: std::ops::Range<usize>,
        rest: Vec3,
        half: Vec3,
        pose: impl FnOnce() -> Mat4,
    ) {
        if let Some(world) = &mut self.world {
            if world.rays.is_some() && self.ray_options.dynamic_objects && self.ray_options.motion_vectors {
                world.dynamic.pose(vertices, rest, half, pose());
            }
        }
    }

    /// Replace one rigid object's complete interleaved vertex slice in the
    /// buffer shared by color and depth passes. Ranges count vertices and
    /// original (pre-sort) batches. Include all affected batches or use
    /// 0..0 to scan the entire world. Topology stays unchanged.
    pub fn update_world_vertices(
        &mut self,
        data: &[f32],
        vertices: std::ops::Range<usize>,
        batches: std::ops::Range<usize>,
    ) -> Result<(), RhiError> {
        let world = self.world.as_mut().ok_or_else(|| {
            RhiError::Backend("update_world_vertices: no world uploaded".into())
        })?;
        if vertices.is_empty()
            || vertices.end > world.vertex_count as usize
            || vertices.len().checked_mul(WORLD_VERTEX_FLOATS) != Some(data.len())
            || (batches.is_empty() && batches != (0..0))
            || batches.end > world.draw_by_source.len()
            || !data.iter().all(|v| v.is_finite())
        {
            return Err(RhiError::Backend("invalid world vertex update".into()));
        }
        let mut min = Vec3::splat(f32::MAX);
        let mut max = -min;
        for vertex in data.chunks_exact(WORLD_VERTEX_FLOATS) {
            let p = Vec3::from_slice(vertex);
            min = min.min(p);
            max = max.max(p);
        }
        let sphere = ((min + max) * 0.5).extend(min.distance(max) * 0.5);
        if !sphere.is_finite() {
            return Err(RhiError::Backend("invalid world object bounds".into()));
        }
        let offset = vertices.start as u64 * WORLD_VERTEX_FLOATS as u64 * 4;
        #[cfg(target_endian = "little")]
        let bytes = bytemuck::cast_slice(data);
        #[cfg(target_endian = "big")]
        let staging: Vec<_> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
        #[cfg(target_endian = "big")]
        let bytes = staging.as_slice();
        // A static BLAS must never cast the old silhouette after a move.
        if !world.dynamic.update(vertices.clone(), data) {
            world.rays = None;
        }
        self.device.write_buffer(&world.vb, offset, bytes);
        let candidates = if batches.is_empty() {
            0..world.draw_by_source.len()
        } else {
            batches
        };
        for &draw in &world.draw_by_source[candidates] {
            let batch = &mut world.batches[draw as usize];
            let [lo, hi] = batch.vertex_span.map(|v| v as usize);
            if hi < vertices.start || lo >= vertices.end {
                continue;
            }
            if world.materials[batch.material as usize].water {
                // This optional refinement is for static surfaces only.
                world.water_mesh = water_mesh::Surface::Off;
            }
            if vertices.contains(&lo) && vertices.contains(&hi) {
                batch.bounds = sphere.to_array();
            } else {
                // Shared material batches must still enclose stationary objects.
                let center = Vec3::from_slice(&batch.bounds);
                let radius = center.distance(sphere.truncate()) + sphere.w;
                batch.bounds[3] = batch.bounds[3].max(radius);
            }
        }
        Ok(())
    }

    /// The caller can flush queued writes and wait for its next upload
    /// allowance before each chunk. An error drops the private candidate.
    pub fn upload_world_paced(
        &mut self,
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
        rain_cover: Option<&crate::rain_cover::RainCover>,
        chunk_bytes: usize,
        mut charge: impl FnMut(&dyn Device, usize) -> Result<(), RhiError>,
    ) -> Result<WorldStats, RhiError> {
        let _z = gwe_profiler::zone!("render/world_upload");
        let mut dynamic = rt_objects::Objects::new(std::mem::take(&mut self.next_dynamic));
        if mesh.is_empty() || batches.is_empty() {
            self.clear_world();
            return Ok(WorldStats::default());
        }
        if mesh.vertices.len() % WORLD_VERTEX_FLOATS != 0 {
            return Err(RhiError::Backend(format!(
                "world mesh vertex data is not a multiple of {WORLD_VERTEX_FLOATS} floats"
            )));
        }
        if textures.is_empty() {
            return Err(RhiError::Backend(
                "world mesh batches given without any material texture".to_string(),
            ));
        }
        for (ti, t) in textures.iter().enumerate() {
            if !t.is_valid() {
                return Err(RhiError::Backend(format!(
                    "world texture {ti} is invalid: {}x{} {} with {} mips and {} bytes",
                    t.width,
                    t.height,
                    t.format.name(),
                    t.mips,
                    t.data.len()
                )));
            }
        }
        let vertex_count = mesh.vertex_count();
        let index_count = mesh.indices.len();
        if vertex_count == 0 || index_count < 3 {
            self.clear_world();
            return Ok(WorldStats::default());
        }
        // Validate the batches, then order the draws by base texture
        // (stable) so consecutive draws reuse one material bind group when
        // the optional material slots match. Material slots are validated
        // against the texture list too.
        // The batch number (index in `batches`) is kept alongside every entry
        // so the direct batch -> material table of the published world is
        // indexed by the caller's batch numbers even after the texture sort.
        let mut ordered: Vec<(usize, MaterialBatch)> = Vec::with_capacity(batches.len());
        for (bi, b) in batches.iter().enumerate() {
            if !b.is_valid_for(index_count, textures.len()) {
                return Err(RhiError::Backend(format!(
                    "world batch {bi} is out of range: indices {} + {} of {index_count}, texture {} of {}",
                    b.index_start,
                    b.index_count,
                    b.texture,
                    textures.len()
                )));
            }
            if !b.has_valid_slots(textures.len()) {
                return Err(RhiError::Backend(format!(
                    "world batch {bi} has invalid material slots: lightmap {}, detail {} (of {} textures), detail scale {}",
                    b.lightmap,
                    b.detail,
                    textures.len(),
                    b.detail_scale
                )));
            }
            if b.index_count % 3 != 0 || b.index_start % 3 != 0 {
                return Err(RhiError::Backend(format!(
                    "world batch {bi} range {}..{} is not triangle aligned",
                    b.index_start,
                    b.index_start + b.index_count
                )));
            }
            ordered.push((bi, *b));
        }
        ordered.sort_by_key(|(_, b)| b.texture);
        let (rain_cover_texture, rain_cover_grid) =
            crate::rain_cover::RainCover::upload(rain_cover, &*self.device)?;
        // The water shaders have no roof lookup. Reuse those two material
        // slots for a stationary R8 coastline shared by all water batches.
        let shore = rain_cover.filter(|c| !self.underground && c.shore_bytes() > 0 && batches.iter().any(|b| b.water))
            .map(|c| c.upload_shore(&*self.device)).transpose()?;
        let rain_cover_group = bind_rain_cover(
            &*self.device, &self.rain_cover_layout, &rain_cover_texture, &rain_cover_grid,
        )?;

        // --- vertex / index buffers -----------------------------------------
        // Large uploads are split into chunks so no backend needs a single
        // multi-megabyte staging buffer.
        let chunk = chunk_bytes.clamp(4, 16 << 20) / 4;
        let vb = self.device.create_buffer(&BufferDesc::new(
            "world-vb",
            mesh.vertices.len() as u64 * 4,
            BufferUsage::VERTEX | BufferUsage::COPY_DST,
        ))?;
        // The level already owns contiguous f32/u32 arrays. Borrow their
        // bytes through the synchronous RHI write instead of copying the
        // entire payload into a second CPU buffer one chunk at a time.
        #[cfg(target_endian = "big")]
        let mut staging = Vec::with_capacity(chunk.min(mesh.vertices.len().max(index_count)) * 4);
        let mut upload = |dst: &Buffer, words: &[u32]| -> Result<(), RhiError> {
            for (i, values) in words.chunks(chunk).enumerate() {
                charge(&*self.device, values.len() * 4)?;
                #[cfg(target_endian = "little")]
                let data = bytemuck::cast_slice(values);
                #[cfg(target_endian = "big")]
                let data = {
                    staging.clear();
                    staging.extend(values.iter().flat_map(|v| v.to_le_bytes()));
                    staging.as_slice()
                };
                self.device.write_buffer(dst, (i * chunk * 4) as u64, data);
            }
            Ok(())
        };
        upload(&vb, bytemuck::cast_slice(&mesh.vertices))?;
        let ib = self.device.create_buffer(&BufferDesc::new(
            "world-ib",
            index_count as u64 * 4,
            BufferUsage::INDEX | BufferUsage::COPY_DST,
        ))?;
        upload(&ib, &mesh.indices)?;
        #[cfg(target_endian = "big")]
        drop(staging);

        // --- material textures ---------------------------------------------
        let mut tex_gpus: Vec<Arc<WorldTextureGpu>> = Vec::with_capacity(textures.len());
        let mut tex_bytes = 0u64;
        let mut tex_mips = 0u32;
        let mut compressed_textures = 0u32;
        let mut primary = (0u32, 0u32);
        let mut primary_area = 0u64;
        let mut shared_bytes = 0u64;
        let mut shared_count = 0usize;
        shared_textures().retain(|_, entry| entry.strong_count() != 0);
        for (ti, t) in textures.iter().enumerate() {
            let key = WorldTextureKey::new(&self.device, t);
            let existing = shared_textures().get(&key).and_then(std::sync::Weak::upgrade);
            let tex = if let Some(existing) = existing {
                shared_bytes += t.data.len() as u64;
                shared_count += 1;
                existing
            } else {
                // Pacing can wait for the next frame. Never hold the index
                // lock across a wait, allocation or write to the device.
                let texture = upload_texture_paced(
                    &*self.device, &format!("world-texture-{ti}"), t, chunk_bytes,
                    |n| charge(&*self.device, n),
                )?;
                let uploaded = Arc::new(WorldTextureGpu {
                    texture,
                    _device: Arc::downgrade(&self.device),
                    _pixels: Arc::downgrade(&t.data),
                });
                let mut index = shared_textures();
                if let Some(other) = index.get(&key).and_then(std::sync::Weak::upgrade) {
                    other
                } else {
                    index.insert(key, Arc::downgrade(&uploaded));
                    uploaded
                }
            };
            tex_bytes += t.data.len() as u64;
            tex_mips += t.mips.max(1);
            if t.format.is_compressed() {
                compressed_textures += 1;
            }
            let area = t.width as u64 * t.height as u64;
            if area > primary_area {
                primary_area = area;
                primary = (t.width, t.height);
            }
            tex_gpus.push(tex);
        }
        log::info!("GPU world texture cache hits={shared_count} reused_bytes={shared_bytes} logical_bytes={tex_bytes}");

        // --- per-material group 1 bind groups -------------------------------
        // Batches that agree on every render-relevant field share one
        // material (bind group + material uniform). Batches without a
        // lightmap / detail bind a 1x1 white fallback texture and the shader
        // skips the slot through the material uniform.
        let white_tex = upload_world_texture(
            &*self.device,
            "world-white",
            &WorldTexture::rgba8(1, 1, vec![255, 255, 255, 255]),
        )?;
        let mut material_map: HashMap<[u32; 16], u32> = HashMap::new();
        let mut bump_materials = 0u32;
        let mut bump_encodings = [0u32; 3];
        let mut spec_materials = 0u32;
        let mut materials: Vec<WorldMaterialGpu> = Vec::new();
        let mut draw_by_source = vec![0; batches.len()];
        let mut drawable: Vec<WorldBatchGpu> = Vec::with_capacity(ordered.len());
        // Batch table indexed by the caller's batch numbers (original order).
        let mut batch_entries: Vec<BatchEntry> = vec![BatchEntry::default(); batches.len()];
        for (source, b) in &ordered {
            let lmap_mode: f32 = if b.lightmap == WORLD_NO_TEXTURE {
                0.0
            } else if b.lightmap_base_uv {
                2.0
            } else {
                1.0
            };
            let detail_scale: f32 = if b.detail == WORLD_NO_TEXTURE {
                0.0
            } else {
                b.detail_scale
            };
            let blend_code = b.blend.code();
            // Every render-relevant material field, `water` (wave 20B) included.
            let foliage = rain_cover.is_some_and(|c| c.is_foliage(b.index_start));
            let seasonal = b.seasonal_leaves && b.blend == WorldBlendMode::AlphaTest;
            let tree_wind = b.tree_wind && b.blend == WorldBlendMode::AlphaTest;
            let key: [u32; 16] = [
                tree_wind as u32,
                seasonal as u32,
                foliage as u32,
                b.texture,
                b.lightmap,
                b.hemi,
                b.detail,
                detail_scale.to_bits(),
                blend_code.to_bits(),
                b.lightmap_base_uv as u32,
                b.bump,
                b.bump_strength.to_bits(),
                b.bump_encoding.code().to_bits(),
                b.specular.to_bits(),
                b.gloss.to_bits(),
                b.water as u32,
            ];
            let material = match material_map.get(&key) {
                Some(&m) => m,
                None => {
                    let (rain_cover_texture, rain_cover_grid) = match &shore {
                        Some((tex, grid)) if b.water => (tex, grid),
                        _ => (&rain_cover_texture, &rain_cover_grid),
                    };
                    let mi = materials.len();
                    let uniform = self.device.create_buffer(&BufferDesc::new(
                        &format!("world-material-uniform-{mi}"),
                        32,
                        BufferUsage::UNIFORM | BufferUsage::COPY_DST,
                    ))?;
                    let mut params = [0u8; 32];
                    for (k, v) in [
                        lmap_mode,
                        detail_scale,
                        blend_code,
                        b.specular,
                        b.bump_strength,
                        b.bump_encoding.code(),
                        b.gloss,
                        if foliage { 1.0 } else { 0.0 },
                    ]
                    .iter()
                    .enumerate()
                    {
                        params[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    }
                    self.device.write_buffer(&uniform, 0, &params);
                    let base = &tex_gpus[b.texture as usize].texture;
                    let lmap = if b.lightmap == WORLD_NO_TEXTURE {
                        &white_tex
                    } else {
                        &tex_gpus[b.lightmap as usize].texture
                    };
                    let hemi = if b.hemi == WORLD_NO_TEXTURE {
                        &white_tex
                    } else {
                        &tex_gpus[b.hemi as usize].texture
                    };
                    let detail = if detail_scale > 0.0 {
                        &tex_gpus[b.detail as usize].texture
                    } else {
                        &white_tex
                    };
                    let bind_group = self.device.create_bind_group(&BindGroupDesc {
                        label: format!("world-material-bg-{mi}"),
                        layout: self.world_texture_layout.clone(),
                        entries: vec![
                            BindGroupEntry {
                                binding: 0,
                                resource: BindingResource::Texture(base.clone()),
                            },
                            BindGroupEntry {
                                binding: 1,
                                resource: BindingResource::Sampler(self.world_sampler.clone()),
                            },
                            BindGroupEntry {
                                binding: 2,
                                resource: BindingResource::Texture(lmap.clone()),
                            },
                            BindGroupEntry {
                                binding: 3,
                                resource: BindingResource::Texture(detail.clone()),
                            },
                            BindGroupEntry {
                                binding: 4,
                                resource: BindingResource::UniformBuffer {
                                    buffer: uniform.clone(),
                                    offset: 0,
                                    size: 32,
                                },
                            },
                            BindGroupEntry {
                                binding: 5,
                                resource: BindingResource::Sampler(
                                    self.world_lmap_sampler.clone(),
                                ),
                            },
                            BindGroupEntry {
                                binding: 6,
                                resource: BindingResource::Texture(hemi.clone()),
                            },
                            BindGroupEntry {
                                binding: 7,
                                resource: BindingResource::Texture(
                                    if b.bump == WORLD_NO_TEXTURE {
                                        white_tex.clone()
                                    } else {
                                        tex_gpus[b.bump as usize].texture.clone()
                                    },
                                ),
                            },
                            BindGroupEntry {
                                binding: 8,
                                resource: BindingResource::UniformBuffer {
                                    buffer: self.cutaway_uniform.clone(),
                                    offset: 0,
                                    size: CUTAWAY_UNIFORM_BYTES,
                                },
                            },
                            BindGroupEntry {
                                binding: 9,
                                resource: BindingResource::Texture(rain_cover_texture.clone()),
                            },
                            BindGroupEntry {
                                binding: 10,
                                resource: BindingResource::UniformBuffer {
                                    buffer: rain_cover_grid.clone(),
                                    offset: 0,
                                    size: 16,
                                },
                            },
                            BindGroupEntry {
                                binding: 11,
                                resource: BindingResource::UniformBuffer {
                                    buffer: self.snow_track_buffer.clone(),
                                    offset: 0,
                                    size: crate::snow_tracks::GPU_BYTES as u64,
                                },
                            },
                            BindGroupEntry {
                                binding: 12,
                                resource: BindingResource::UniformBuffer {
                                    buffer: if seasonal {
                                        self.seasonal_leaves_uniform.clone()
                                    } else {
                                        self.unseasonal_leaves_uniform.clone()
                                    },
                                    offset: 0,
                                    size: 16,
                                },
                            },
                            BindGroupEntry {
                                binding: 13,
                                resource: BindingResource::UniformBuffer {
                                    buffer: if tree_wind {
                                        self.tree_wind_uniform.clone()
                                    } else {
                                        self.still_canopy_uniform.clone()
                                    },
                                    offset: 0,
                                    size: 16,
                                },
                            },
                        ],
                    })?;
                    if b.bump != WORLD_NO_TEXTURE && b.bump_strength > 0.0 {
                        bump_materials += 1;
                        let ei = match b.bump_encoding {
                            WorldBumpEncoding::Rgb => 0,
                            WorldBumpEncoding::Alpha => 1,
                            WorldBumpEncoding::TwoChannel => 2,
                        };
                        bump_encodings[ei] += 1;
                    }
                    if b.specular > 0.0 {
                        spec_materials += 1;
                    }
                    materials.push(WorldMaterialGpu {
                        uniform,
                        bind_group,
                        blend: b.blend,
                        water: b.water,
                    });
                    let m = mi as u32;
                    material_map.insert(key, m);
                    m
                }
            };
            draw_by_source[*source] = drawable.len() as u32;
            let (bounds, vertex_span) = local_maps::bounds(mesh, b.index_start, b.index_count);
            drawable.push(WorldBatchGpu {
                bounds,
                vertex_span,
                index_start: b.index_start,
                index_count: b.index_count,
                material,
                source_batch: *source as u32,
            });
            batch_entries[*source] = BatchEntry {
                index_start: b.index_start,
                index_count: b.index_count,
                texture: b.texture,
                material,
            };
        }
        let mut batches_by_start: Vec<u32> = (0..drawable.len() as u32).collect();
        batches_by_start.sort_by_key(|&i| drawable[i as usize].index_start);
        // --- per-view uniform buffers + group 0 bind groups ------------------
        let mut uniforms = Vec::with_capacity(self.views.len());
        let mut view_bind_groups = Vec::with_capacity(self.views.len());
        for vi in 0..self.views.len() {
            let uniform = self.device.create_buffer(&BufferDesc::new(
                &format!("view{vi}-world-uniform"),
                144,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            let bind_group = self.device.create_bind_group(&BindGroupDesc {
                label: format!("view{vi}-world-bg"),
                layout: self.world_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: 144,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                ],
            })?;
            uniforms.push(uniform);
            view_bind_groups.push(bind_group);
        }

        let stats = WorldStats {
            vertices: vertex_count as u32,
            indices: index_count as u32,
            triangles: (index_count / 3) as u32,
            texture_width: primary.0,
            texture_height: primary.1,
            textures: tex_gpus.len() as u32,
            texture_bytes: tex_bytes,
            texture_mips: tex_mips,
            compressed_textures,
            batches: drawable.len() as u32,
        };
        let transparent_batches = materials.iter().filter(|m| m.blend.is_transparent()).count();
        let lightmapped_batches = ordered
            .iter()
            .filter(|(_, b)| b.lightmap != WORLD_NO_TEXTURE)
            .count();
        let pbr = if bump_materials > 0 || spec_materials > 0 {
            format!(
                ", PBR: {} bump materials ({} rgb / {} alpha / {} two-channel), {} specular",
                bump_materials, bump_encodings[0], bump_encodings[1], bump_encodings[2], spec_materials
            )
        } else {
            String::new()
        };
        log::info!(
            "renderer: world mesh uploaded: {} vertices ({} bytes vb), {} indices ({} triangles, {} bytes ib), {} material textures ({:.1} MB, {} compressed, {} mips, largest {}x{}), {} batches ({} materials, {} lightmapped, {} transparent){}",
            stats.vertices,
            mesh.vertices.len() * 4,
            stats.indices,
            stats.triangles,
            mesh.indices.len() * 4,
            stats.textures,
            stats.texture_bytes as f64 / (1024.0 * 1024.0),
            stats.compressed_textures,
            stats.texture_mips,
            stats.texture_width,
            stats.texture_height,
            stats.batches,
            materials.len(),
            lightmapped_batches,
            transparent_batches,
            pbr
        );
        // Direct `batch number -> material` table of the published world with
        // its generation (plan 92 R2): indexed by the batch order of the
        // `batches` argument (before the texture ordering above), so a
        // `WorldBatchRange` resolves its material in O(1) and stale lists of
        // an older world generation are detected.
        let generation = self.world_generation.wrapping_add(1).max(1);
        self.world_generation = generation;
        let material_flags: Vec<u8> = materials
            .iter()
            .map(|m| {
                range_material_flags(
                    m.blend.is_transparent(),
                    m.water && matches!(m.blend, WorldBlendMode::AlphaBlend),
                )
            })
            .collect();
        let resolver = RangeResolver::new(generation, index_count, batch_entries, material_flags);
        let rays = if self.device.capabilities().rt {
            let positions: Vec<[f32;3]> = mesh.vertices.chunks_exact(WORLD_VERTEX_FLOATS)
                .map(|v| [v[0], v[1], v[2]]).collect();
            let mut indices = Vec::new();
            let mut energy = floor_probes::RayEnergy::default();
            let start_energy = std::time::Instant::now();
            for batch in &drawable {
                let first = indices.len();
                if materials[batch.material as usize].blend == WorldBlendMode::Opaque {
                    let start = batch.index_start as usize;
                    let part = &mesh.indices[start..start + batch.index_count as usize];
                    dynamic.split(part, &mut indices);
                    floor_probes::append_energy(mesh, textures, &batches[batch.source_batch as usize],
                        &indices[first..], &mut energy);
                }
            }
            let energy = energy.into_words();
            log::info!(target: "gwe_render::renderer::floor_probes", "RT static energy {} bytes, indices and lighting {:?}", energy.len() * 4, start_energy.elapsed());
            dynamic.finish(&positions);
            self.device.ray_scene(bytemuck::cast_slice(&positions), bytemuck::cast_slice(&indices), bytemuck::cast_slice(&energy))
                .unwrap_or_else(|e| { eprintln!("RT scene disabled: {e}"); None })
        } else { None };
        // The new ray scene can have a different group 2 layout.
        if self.water_high.as_ref().is_some_and(|set| set.generation.water_rt) {
            self.water_bindings_gen = self.water_bindings_gen.wrapping_add(1);
        }
        self.water_contacts.fill([0., 0., 0., -10.]);
        self.env_visual_dirty = true;
        self.snow_tracks.set_cover(rain_cover.cloned());
        self.snow_visible = false;
        self.snow_mesh.invalidate();
        self.world = Some(WorldGpu {
            snow_field: rain_cover.filter(|_| !self.underground).map(|cover| {
                let _z = gwe_profiler::zone!("render/snow_support");
                // On authored levels the static lightmapped shell includes
                // roads, paving and terrain. Keep small props and rocks on
                // their existing coating instead of extruding detached caps.
                let mapped = batches.iter().any(|b| b.lightmap_base_uv && b.lightmap != WORLD_NO_TEXTURE);
                let ground: Vec<_> = batches.iter().copied()
                    .filter(|b| !cover.is_foliage(b.index_start) && (!mapped || b.lightmap != WORLD_NO_TEXTURE))
                    .collect();
                Arc::new(crate::snow_field::SnowField::build_filtered(mesh, &ground, |t| dynamic.moving_triangle(t)))
            }),
            dynamic_cover: Default::default(),
            blockers: lamp_blockers::Blockers::build(mesh, batches, &self.indoor_lamps, &dynamic),
            dynamic,
            rays,
            probe_cache: Default::default(),
            floor_probes: if self.floor_probes {
                FloorProbes::build(mesh, textures, batches)
            } else {
                None
            },
            vb,
            ib,
            _rain_cover_grid: rain_cover_grid,
            _shore: shore,
            rain_cover_group,
            vertex_count: stats.vertices,
            index_count: stats.indices,
            texture_width: stats.texture_width,
            texture_height: stats.texture_height,
            texture_bytes: stats.texture_bytes,
            texture_mips: stats.texture_mips,
            compressed_textures: stats.compressed_textures,
            textures: tex_gpus,
            water_mesh: water_mesh::Surface::capture(mesh, batches),
            has_tree_wind: batches.iter().any(|b| b.tree_wind && b.blend == WorldBlendMode::AlphaTest),
            has_water: materials
                .iter()
                .any(|m| m.water && matches!(m.blend, WorldBlendMode::AlphaBlend)),
            materials,
            batches: drawable,
            draw_by_source,
            batches_by_start,
            resolver,
            legacy_scratch: Vec::new(),
            view_ranges: (0..self.views.len()).map(|_| None).collect(),
            refresh_views: vec![false; self.views.len()],
            shadow_ranges: (0..self.views.len())
                .map(|_| (0..MAX_SHADOW_CASCADES as usize).map(|_| None).collect())
                .collect(),
            uniforms,
            view_bind_groups,
        });
        self.upload_lamp_blockers();
        self.refresh_ray_lighting();
        Ok(stats)
    }

    // Only the primary deferred view traces static blockers. The tail of
    // LightUniform survives all per-frame writes to the 176-byte header.
    fn upload_lamp_blockers(&self) {
        let (Some(world), Some(gb)) = (&self.world, self.gbuffer.get(PRIMARY_VIEW_INDEX)) else {
            return;
        };
        let bytes = world.blockers.upload_bytes();
        if !bytes.is_empty() {
            self.device.write_buffer(&gb.light_uniform, 176, bytes);
        }
    }

    /// Sets the visible world draw ranges of one view (`R-1` frustum culling).
    ///
    /// `ranges` replaces the previous list of the view: the scene pass of
    /// `view_index` then draws exactly these index ranges, in the given order,
    /// switching the material bind group only when `texture` changes, instead
    /// of the full material batches. An empty slice marks the view as seeing
    /// no world geometry (0 world draw calls). Views without a list keep
    /// drawing all batches ([`Renderer::clear_world_view_ranges`] resets one).
    ///
    /// Every range must lie inside the uploaded index buffer, be triangle
    /// aligned and reference an existing texture. The stored buffer is reused
    /// across calls (no allocation per frame once its capacity covers the
    /// visible ranges). Errors when no world mesh is uploaded.
    pub fn set_world_view_ranges(
        &mut self,
        view_index: usize,
        ranges: &[WorldDrawRange],
    ) -> Result<(), RhiError> {
        let Some(world) = self.world.as_mut() else {
            return Err(RhiError::Backend(
                "set_world_view_ranges: no world mesh is uploaded".to_string(),
            ));
        };
        if view_index >= world.view_ranges.len() {
            return Err(RhiError::Backend(format!(
                "set_world_view_ranges: view {view_index} is out of range ({} views)",
                world.view_ranges.len()
            )));
        }
        let index_count = world.index_count as usize;
        let texture_count = world.textures.len();
        // Validate before touching the stored list (a bad update keeps the
        // previous ranges intact).
        validate_world_ranges(ranges, index_count, texture_count).map_err(RhiError::Backend)?;
        let WorldGpu {
            view_ranges,
            legacy_scratch,
            resolver,
            batches,
            batches_by_start,
            ..
        } = world;
        // Legacy texture-addressed ranges convert to batch numbers through
        // the published batch table (never material = texture id) and are then
        // validated again against the direct batch table of the world.
        legacy_to_batch_ranges(
            ranges,
            |r| {
                source_batch_of_range(
                    batches,
                    batches_by_start,
                    resolver,
                    r.index_start,
                    r.index_count,
                    r.texture,
                )
            },
            legacy_scratch,
        )
        .map_err(|m| RhiError::Backend(format!("set_world_view_ranges: {m}")))?;
        resolver
            .validate(legacy_scratch)
            .map_err(|m| RhiError::Backend(format!("set_world_view_ranges: {m}")))?;
        let list = view_ranges[view_index].get_or_insert_with(ResolvedList::default);
        resolver.commit(legacy_scratch, list);
        Ok(())
    }

    /// Sets the visible world draw ranges of one view addressed by **batch
    /// number** (plan 92 R2): the preferred path of the culler.
    ///
    /// Every range is validated against the direct `batch -> material` table
    /// built when the world was published (generation stamp, existing batch,
    /// range inside that batch, triangle alignment) before the stored list is
    /// touched; then the ranges are written into the reused per-view
    /// [`ResolvedList`] together with its one-time opaque / transparent / water
    /// pass partition. An empty slice marks the view as seeing no geometry;
    /// the previous list survives any validation error. Errors when no world
    /// mesh is uploaded or the view index is out of range.
    pub fn set_world_view_batches(
        &mut self,
        view_index: usize,
        ranges: &[WorldBatchRange],
    ) -> Result<(), RhiError> {
        let Some(world) = self.world.as_mut() else {
            return Err(RhiError::Backend(
                "set_world_view_batches: no world mesh is uploaded".to_string(),
            ));
        };
        if view_index >= world.view_ranges.len() {
            return Err(RhiError::Backend(format!(
                "set_world_view_batches: view {view_index} is out of range ({} views)",
                world.view_ranges.len()
            )));
        }
        let WorldGpu {
            view_ranges,
            resolver,
            ..
        } = world;
        resolver
            .validate(ranges)
            .map_err(|m| RhiError::Backend(format!("set_world_view_batches: {m}")))?;
        let list = view_ranges[view_index].get_or_insert_with(ResolvedList::default);
        resolver.commit(ranges, list);
        world.refresh_views[view_index] = !self.views[view_index].is_due(self.frame_index);
        Ok(())
    }

    /// Sets the shadow-caster draw ranges of one cascade of a view (`R-1` /
    /// CSM per-cascade culling; legacy texture-addressed path): the depth-only
    /// shadow pass of `cascade` then draws exactly these index ranges instead
    /// of the conservative caster set (all opaque world batches). Same
    /// validation and buffer reuse as [`Renderer::set_world_view_ranges`];
    /// `cascade` must be below `MAX_SHADOW_CASCADES`.
    pub fn set_world_shadow_ranges(
        &mut self,
        view_index: usize,
        cascade: usize,
        ranges: &[WorldDrawRange],
    ) -> Result<(), RhiError> {
        let Some(world) = self.world.as_mut() else {
            return Err(RhiError::Backend(
                "set_world_shadow_ranges: no world mesh is uploaded".to_string(),
            ));
        };
        if view_index >= world.shadow_ranges.len() {
            return Err(RhiError::Backend(format!(
                "set_world_shadow_ranges: view {view_index} is out of range ({} views)",
                world.shadow_ranges.len()
            )));
        }
        if cascade >= MAX_SHADOW_CASCADES as usize {
            return Err(RhiError::Backend(format!(
                "set_world_shadow_ranges: cascade {cascade} is out of range ({MAX_SHADOW_CASCADES} cascades)"
            )));
        }
        let index_count = world.index_count as usize;
        let texture_count = world.textures.len();
        validate_world_ranges(ranges, index_count, texture_count)
            .map_err(|m| RhiError::Backend(format!("shadow {m}")))?;
        let WorldGpu {
            shadow_ranges,
            legacy_scratch,
            resolver,
            batches,
            batches_by_start,
            ..
        } = world;
        legacy_to_batch_ranges(
            ranges,
            |r| {
                source_batch_of_range(
                    batches,
                    batches_by_start,
                    resolver,
                    r.index_start,
                    r.index_count,
                    r.texture,
                )
            },
            legacy_scratch,
        )
        .map_err(|m| RhiError::Backend(format!("set_world_shadow_ranges: {m}")))?;
        resolver
            .validate(legacy_scratch)
            .map_err(|m| RhiError::Backend(format!("set_world_shadow_ranges: {m}")))?;
        let slot = &mut shadow_ranges[view_index][cascade];
        let list = slot.get_or_insert_with(ResolvedList::default);
        resolver.commit(legacy_scratch, list);
        Ok(())
    }

    /// Atomically replaces all per-cascade shadow-caster lists of one view
    /// (plan 92 R3): every list is validated before any slot is touched, so
    /// either all cascades of the view are installed or the previous state is
    /// kept unchanged (no mix of old and new cascade lists). Cascades beyond
    /// `cascades.len()` are cleared back to the conservative caster set.
    pub fn set_world_shadow_cascades(
        &mut self,
        view_index: usize,
        cascades: &[Vec<WorldBatchRange>],
    ) -> Result<(), RhiError> {
        let Some(world) = self.world.as_mut() else {
            return Err(RhiError::Backend(
                "set_world_shadow_cascades: no world mesh is uploaded".to_string(),
            ));
        };
        if view_index >= world.shadow_ranges.len() {
            return Err(RhiError::Backend(format!(
                "set_world_shadow_cascades: view {view_index} is out of range ({} views)",
                world.shadow_ranges.len()
            )));
        }
        if cascades.len() > MAX_SHADOW_CASCADES as usize {
            return Err(RhiError::Backend(format!(
                "set_world_shadow_cascades: {} cascades given ({MAX_SHADOW_CASCADES} supported)",
                cascades.len()
            )));
        }
        let WorldGpu {
            shadow_ranges,
            resolver,
            ..
        } = world;
        for (c, ranges) in cascades.iter().enumerate() {
            resolver.validate(ranges).map_err(|m| {
                RhiError::Backend(format!("set_world_shadow_cascades: cascade {c}: {m}"))
            })?;
        }
        let per_view = &mut shadow_ranges[view_index];
        for (c, slot) in per_view.iter_mut().enumerate() {
            match cascades.get(c) {
                Some(ranges) => {
                    let list = slot.get_or_insert_with(ResolvedList::default);
                    resolver.commit(ranges, list);
                }
                None => *slot = None,
            }
        }
        Ok(())
    }

    /// Drops the shadow-caster range list of one cascade of a view: the
    /// cascade's shadow pass falls back to the conservative caster set of the
    /// current world (all opaque world batches).
    pub fn clear_world_shadow_ranges(&mut self, view_index: usize, cascade: usize) {
        if let Some(world) = self.world.as_mut() {
            if let Some(slot) = world
                .shadow_ranges
                .get_mut(view_index)
                .and_then(|per_view| per_view.get_mut(cascade))
            {
                *slot = None;
            }
        }
    }

    /// Drops every per-cascade shadow-caster list of one view (plan 92 R3
    /// degradation path): all cascades of the view use the conservative caster
    /// set of the current world again, so no stale list can be drawn.
    pub fn clear_world_shadow_ranges_view(&mut self, view_index: usize) {
        if let Some(world) = self.world.as_mut() {
            if let Some(per_view) = world.shadow_ranges.get_mut(view_index) {
                for slot in per_view.iter_mut() {
                    *slot = None;
                }
            }
        }
    }

    /// Drops the culled range list of one view: it draws the full material
    /// batches again.
    pub fn clear_world_view_ranges(&mut self, view_index: usize) {
        if let Some(world) = self.world.as_mut() {
            if let Some(slot) = world.view_ranges.get_mut(view_index) {
                *slot = None;
            }
        }
    }

    /// Frame index the next [`Renderer::frame`] call will render.
    pub fn frame_index(&self) -> u64 {
        self.frame_index
    }

    /// Window diagnostics for the last frame call. The third field is the
    /// origin of a fresh readback, never the last cached overlay value.
    #[doc(hidden)]
    pub fn submit_stamp(&self) -> Option<(u64, Instant, Option<u64>)> {
        self.submit_stamp
    }

    /// Drops the uploaded world mesh (back to the procedural test scene only).
    pub fn clear_world(&mut self) {
        self.next_dynamic.clear();
        self.ray_history = None;
        self.ray_lighting = None;
        self.water_contacts.fill([0., 0., 0., -10.]);
        self.world = None;
        self.snow_mesh.invalidate();
        self.env_visual_dirty = true;
    }

    /// Transfer only level-owned resources. Keep the active surface, camera and HUD.
    pub fn exchange_level(&mut self, staged: &mut Self) -> Result<(), RhiError> {
        if !Arc::ptr_eq(&self.device, &staged.device) || staged.world.is_none() {
            return Err(RhiError::Backend("incompatible staged world".into()));
        }
        std::mem::swap(&mut self.world, &mut staged.world);
        self.snow_mesh.invalidate();
        staged.snow_mesh.invalidate();
        staged.env_visual_dirty = true;
        std::mem::swap(&mut self.ray_lighting, &mut staged.ray_lighting);
        self.ray_history = None;
        // World bind groups reference the buffer allocated by their original renderer.
        std::mem::swap(&mut self.snow_track_buffer, &mut staged.snow_track_buffer);
        std::mem::swap(&mut self.seasonal_leaves_uniform, &mut staged.seasonal_leaves_uniform);
        std::mem::swap(&mut self.unseasonal_leaves_uniform, &mut staged.unseasonal_leaves_uniform);
        std::mem::swap(&mut self.seasonal_leaves, &mut staged.seasonal_leaves);
        std::mem::swap(&mut self.tree_wind_uniform, &mut staged.tree_wind_uniform);
        std::mem::swap(&mut self.still_canopy_uniform, &mut staged.still_canopy_uniform);
        std::mem::swap(&mut self.uploaded_tree_wind, &mut staged.uploaded_tree_wind);
        self.snow_tracks.exchange_cover(&staged.snow_tracks);
        self.snow_visible = false;
        staged.snow_visible = false;
        std::mem::swap(&mut self.underground, &mut staged.underground);
        std::mem::swap(&mut self.indoor_lamps, &mut staged.indoor_lamps);
        self.env_visual_dirty = true;
        self.details.exchange_models(&mut staged.details);
        self.clear_bullet_fx();
        self.clear_laser_dot();
        Ok(())
    }

    /// Summary of the currently uploaded world mesh, if any.
    pub fn world_stats(&self) -> Option<WorldStats> {
        self.world.as_ref().map(|w| WorldStats {
            vertices: w.vertex_count,
            indices: w.index_count,
            triangles: w.index_count / 3,
            texture_width: w.texture_width,
            texture_height: w.texture_height,
            textures: w.textures.len() as u32,
            texture_bytes: w.texture_bytes,
            texture_mips: w.texture_mips,
            compressed_textures: w.compressed_textures,
            batches: w.batches.len() as u32,
        })
    }

    /// Uploads a skinned (skeleton-bound) mesh and its albedo texture.
    ///
    /// The GPU blends up to 4 bone influences per vertex from a per-instance
    /// skinning palette (`global * inverse(bind)` matrices); nothing is drawn
    /// until [`Renderer::set_skinned_instances`] supplies at least one
    /// instance. Instances are drawn in the scene pass of every view right
    /// after the world mesh, so their cost is part of that view's `Scene` GPU
    /// pass. An empty/invalid mesh is reported as an error (never a panic).
    pub fn set_skinned_mesh(
        &mut self,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
    ) -> Result<SkinnedStats, RhiError> {
        let reserve = self.crowd_reserve(mesh.bone_count, 1);
        let (gpu, stats) = self.make_skin(mesh, texture, reserve)?;
        self.skin_parts.clear();
        self.crowd_actors.clear();
        self.crowd_stats = Default::default();
        self.local_casters.clear();
        self.crowd_hiz.get_mut().unwrap().clear();
        if self.device.capabilities().rt {
            self.ray_actors.fit(mesh);
            if let Some(history) = &mut self.ray_history { history.reset(); }
        }
        self.skinned = Some(gpu);
        Ok(stats)
    }

    fn crowd_reserve(&self, bones: u32, parts: u64) -> u64 {
        let n = self.crowd_options.reserve_instances as u64;
        if self.crowd_options.byte_limit == 0 || n == 0 {
            return 0;
        }
        let ids = parts * n * (self.views.len() as u64 * crate::crowd::PASSES as u64 + 1) * 4;
        n * (crate::skinned::SKIN_INSTANCE_BYTES + u64::from(bones) * SKIN_MATRIX_BYTES as u64)
            + ids.next_multiple_of(16)
    }

    fn make_skin(
        &self,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        used: u64,
    ) -> Result<(SkinnedGpu, SkinnedStats), RhiError> {
        let _z = gwe_profiler::zone!("render/skinned_upload");
        mesh.validate().map_err(RhiError::Backend)?;
        if !texture.is_valid() {
            return Err(RhiError::Backend(format!(
                "skinned texture is invalid: {}x{} {} with {} mips and {} bytes",
                texture.width,
                texture.height,
                texture.format.name(),
                texture.mips,
                texture.data.len()
            )));
        }
        let vertex_count = mesh.vertices.len() as u32;
        let index_count = mesh.indices.len() as u32;
        let options = self.crowd_options;
        if options.vertex_limit > 0 && vertex_count > options.vertex_limit {
            return Err(RhiError::Backend(format!(
                "crowd mesh: {vertex_count} exported vertices exceeds limit {}",
                options.vertex_limit
            )));
        }
        let texture_bytes = texture.data.len() as u64;
        let fixed = used + texture_bytes + vertex_count as u64 * SKIN_VERTEX_STRIDE as u64;
        let mut allowed = crate::skinned::SKIN_MAX_BUFFER_BYTES;
        if options.byte_limit > 0 {
            allowed = allowed.min(options.byte_limit.saturating_sub(fixed));
        }
        if allowed < index_count as u64 * 4 {
            return Err(RhiError::Backend(format!(
                "crowd mesh exceeds budget: {} bytes needed, limit {}",
                fixed + index_count as u64 * 4,
                options.byte_limit
            )));
        }
        let (geometry, all_indices) =
            crate::crowd::Geometry::build(mesh, texture_bytes, options.lod, (allowed / 4) as usize);
        log::info!(
            "skin mesh: {vertex_count} exported vertices, triangles per LOD {:?}, {} geometry bytes",
            geometry.counts(),
            geometry.index_bytes + vertex_count as u64 * SKIN_VERTEX_STRIDE as u64
        );

        // --- vertex / index buffers -----------------------------------------
        let (vb, ib) =
            self.startup_writes
                .skinned_buffers(&*self.device, "skinned", mesh, &all_indices)?;
        drop(all_indices);

        // --- texture ---------------------------------------------------------
        // Accepts RGBA8 and block-compressed textures (the NPC fallback may be
        // a level material texture uploaded in its native format).
        let tex = self.startup_writes.texture(&*self.device, "skinned-texture", texture)?;

        // --- per-view group 0 (view_proj + texture + sampler) ----------------
        let mut view_uniforms = Vec::with_capacity(self.views.len());
        let mut view_bind_groups = Vec::with_capacity(self.views.len());
        for vi in 0..self.views.len() {
            let uniform = self.device.create_buffer(&BufferDesc::new(
                &format!("view{vi}-skin-uniform"),
                144,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            let bind_group = self.device.create_bind_group(&BindGroupDesc {
                label: format!("view{vi}-skin-bg0"),
                layout: self.scene_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: 144,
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
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                ],
            })?;
            view_uniforms.push(uniform);
            view_bind_groups.push(bind_group);
        }

        // --- batched pipeline group 0 (view uniform + texture + env) --------
        let mut batch_uniforms = Vec::with_capacity(self.views.len());
        let mut batch_view_bind_groups = Vec::with_capacity(self.views.len());
        for vi in 0..self.views.len() {
            let uniform = self.device.create_buffer(&BufferDesc::new(
                &format!("view{vi}-skin-batch-uniform"),
                SKIN_BATCH_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            let bind_group = self.device.create_bind_group(&BindGroupDesc {
                label: format!("view{vi}-skin-batch-bg0"),
                layout: self.skin_batch_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: SKIN_BATCH_UNIFORM_BYTES,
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
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                ],
            })?;
            batch_uniforms.push(uniform);
            batch_view_bind_groups.push(bind_group);
        }

        // --- alpha-tested shadow material group (group 2) ----------------
        // The skinned mesh's base texture + repeat sampler under
        // `skin_alpha_layout`; only bound by the cutout skinned shadow
        // pipelines when `SkinnedMaterial::alpha_test` is set.
        let alpha_bind_group = self.device.create_bind_group(&BindGroupDesc {
            label: "skin-alpha-bg2".to_string(),
            layout: self.skin_alpha_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::Texture(tex.clone()),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(self.world_sampler.clone()),
                },
            ],
        })?;

        let stats = SkinnedStats {
            vertices: vertex_count,
            indices: index_count,
            triangles: index_count / 3,
            bones: mesh.bone_count,
            instances: 0,
            texture_width: texture.width,
            texture_height: texture.height,
        };
        log::info!(
            "renderer: skinned mesh uploaded: {} vertices (stride {}B), {} indices ({} triangles), {} bones, texture {}x{}",
            stats.vertices,
            SKIN_VERTEX_STRIDE,
            stats.indices,
            stats.triangles,
            stats.bones,
            stats.texture_width,
            stats.texture_height
        );
        let gpu = SkinnedGpu {
            geometry,
            visibility: None,
            visibility_cap: 0,
            vb,
            ib,
            vertex_count,
            index_count,
            bones: mesh.bone_count,
            texture_width: texture.width,
            texture_height: texture.height,
            view_uniforms,
            view_bind_groups,
            instance_uniforms: Vec::new(),
            palettes: Vec::new(),
            instance_bind_groups: Vec::new(),
            batch_uniforms,
            batch_view_bind_groups,
            batch_instances: None,
            batch_palettes: None,
            batch_bind_group: None,
            batch_instances_cap: 0,
            batch_palettes_cap: 0,
            batch_instances_count: 0,
            batch_instances_staging: Vec::new(),
            batch_palettes_staging: Vec::new(),
            palette_scratch: Vec::new(),
            material: SkinnedMaterial::default(),
            alpha_bind_group,
        };
        Ok((gpu, stats))
    }

    /// Sets the material flags of the skinned mesh uploaded by
    /// [`Renderer::set_skinned_mesh`] (see [`SkinnedMaterial`]).
    ///
    /// `alpha_test = true` routes the skinned shadow casters (both the
    /// per-instance and the batched path) to the cutout shadow pipelines
    /// (`shadow_alpha_skinned*.wgsl`), which sample the skinned mesh's albedo
    /// texture in the shadow fragment stage and discard below alpha 0.5, so
    /// skinned materials with alpha holes cast cutout shadows instead of
    /// solid blobs. The default (`SkinnedMaterial::default()`, also restored
    /// by every [`Renderer::set_skinned_mesh`] upload) keeps the depth-only
    /// shadow pipelines: no fragment stage, no extra texture fetch, the frame
    /// stays bit-identical. The scene colour pass is not affected.
    ///
    /// Errors when no skinned mesh has been uploaded yet.
    pub fn set_skinned_material(&mut self, material: SkinnedMaterial) -> Result<(), RhiError> {
        let Some(skinned) = self.skinned.as_mut() else {
            return Err(RhiError::Backend(
                "set_skinned_material: no skinned mesh uploaded".to_string(),
            ));
        };
        if skinned.material != material {
            log::info!(
                "renderer: skinned material alpha_test = {}",
                material.alpha_test
            );
        }
        skinned.material = material;
        Ok(())
    }

    /// Material flags currently applied to the skinned mesh (`None` when no
    /// skinned mesh is uploaded).
    pub fn skinned_material(&self) -> Option<SkinnedMaterial> {
        self.skinned.as_ref().map(|s| s.material)
    }

    /// Uploads the per-instance data of the skinned mesh set by
    /// [`Renderer::set_skinned_mesh`]: the instance transform, albedo tint and
    /// the bone palette (one skin matrix per bone, padded with identity /
    /// truncated to the mesh's `bone_count`).
    ///
    /// Call once per frame before [`Renderer::frame`]; an empty slice disables
    /// all instances (the mesh stays uploaded).
    pub fn set_skinned_instances(
        &mut self,
        instances: &[SkinnedInstance<'_>],
    ) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/skinned_update");
        let Some(skinned) = self.skinned.as_mut() else {
            return Err(RhiError::Backend(
                "set_skinned_instances: no skinned mesh uploaded".to_string(),
            ));
        };
        // R6: the mesh palette (`bone_count`) is the palette size the vertices
        // address; an empty instance palette or one past `SKIN_MAX_BONES` is a
        // plain error before any GPU write (O(1) per instance, no allocation).
        for (i, inst) in instances.iter().enumerate() {
            if let Err(e) = check_skin_palette(inst.skin, skinned.bones) {
                return Err(RhiError::Backend(e.message(&format!("skinned instance {i}"))));
            }
        }
        let bones = skinned.bones as usize;
        // R5: checked palette size (never overflows, never a panic).
        let palette_bytes = (bones as u64)
            .checked_mul(SKIN_MATRIX_BYTES as u64)
            .ok_or_else(|| {
                RhiError::Backend(format!(
                    "skinned palette size overflows: {bones} x {SKIN_MATRIX_BYTES} bytes"
                ))
            })?;

        // (Re)create the per-instance buffers and bind groups on a count change.
        if skinned.palettes.len() != instances.len() {
            let mut instance_uniforms = Vec::with_capacity(instances.len());
            let mut palettes = Vec::with_capacity(instances.len());
            let mut instance_bind_groups = Vec::with_capacity(instances.len());
            for i in 0..instances.len() {
                let uniform = self.device.create_buffer(&BufferDesc::new(
                    &format!("skin-inst{i}-uniform"),
                    SKIN_INSTANCE_UNIFORM_BYTES,
                    BufferUsage::UNIFORM | BufferUsage::COPY_DST,
                ))?;
                let palette = self.device.create_buffer(&BufferDesc::new(
                    &format!("skin-inst{i}-palette"),
                    palette_bytes,
                    BufferUsage::STORAGE | BufferUsage::COPY_DST,
                ))?;
                let bind_group = self.device.create_bind_group(&BindGroupDesc {
                    label: format!("skin-inst{i}-bg1"),
                    layout: self.skin_layout.clone(),
                    entries: vec![
                        BindGroupEntry {
                            binding: 0,
                            resource: BindingResource::UniformBuffer {
                                buffer: uniform.clone(),
                                offset: 0,
                                size: SKIN_INSTANCE_UNIFORM_BYTES,
                            },
                        },
                        BindGroupEntry {
                            binding: 1,
                            resource: BindingResource::StorageBuffer {
                                buffer: palette.clone(),
                                offset: 0,
                                size: palette_bytes,
                            },
                        },
                    ],
                })?;
                instance_uniforms.push(uniform);
                palettes.push(palette);
                instance_bind_groups.push(bind_group);
            }
            skinned.instance_uniforms = instance_uniforms;
            skinned.palettes = palettes;
            skinned.instance_bind_groups = instance_bind_groups;
        }

        // Upload the per-instance transforms and skinning palettes. The
        // palette staging buffer lives on the skinned state and is reused
        // (no per-call allocation).
        let palette_scratch = &mut skinned.palette_scratch;
        palette_scratch.clear();
        palette_scratch.reserve(palette_bytes as usize);
        for (i, inst) in instances.iter().enumerate() {
            let mut uniform = [0u8; SKIN_INSTANCE_UNIFORM_BYTES as usize];
            let model = inst.model.to_cols_array();
            for c in 0..16 {
                uniform[c * 4..c * 4 + 4].copy_from_slice(&model[c].to_le_bytes());
            }
            let tint = skin_tint(self.world.as_ref(), &self.environment, inst, self.underground);
            for c in 0..4 {
                uniform[64 + c * 4..64 + c * 4 + 4].copy_from_slice(&tint[c].to_le_bytes());
            }
            self.device
                .write_buffer(&skinned.instance_uniforms[i], 0, &uniform);
            palette_scratch.clear();
            for b in 0..bones {
                let cols = inst
                    .skin
                    .get(b)
                    .copied()
                    .unwrap_or(Mat4::IDENTITY)
                    .to_cols_array();
                for c in cols {
                    palette_scratch.extend_from_slice(&c.to_le_bytes());
                }
            }
            self.device
                .write_buffer(&skinned.palettes[i], 0, palette_scratch.as_slice());
        }
        Ok(())
    }

    /// Drops the skinned mesh and all its instances.
    pub fn clear_skinned(&mut self) {
        self.ray_actors = Default::default();
        if let Some(history) = &mut self.ray_history { history.reset(); }
        self.local_casters.clear();
        self.crowd_hiz.get_mut().unwrap().clear();
        self.skinned = None;
        self.skin_parts.clear();
        self.crowd_actors.clear();
        self.crowd_stats = Default::default();
    }

    /// Summary of the currently uploaded skinned mesh and instance count.
    pub fn skinned_stats(&self) -> Option<SkinnedStats> {
        self.skinned.as_ref().map(|s| SkinnedStats {
            vertices: s.vertex_count,
            indices: s.index_count,
            triangles: s.index_count / 3,
            bones: s.bones,
            instances: s.palettes.len() as u32 + s.batch_instances_count,
            texture_width: s.texture_width,
            texture_height: s.texture_height,
        })
    }

    /// Vertical equipment FOV, independent of world and optical cameras.
    pub fn set_hud_fov(&mut self, degrees: f32) {
        self.hud_fov = degrees.is_finite().then(|| degrees.clamp(30.0, 110.0));
    }

    fn equipment_camera(&self, mut camera: crate::Camera) -> crate::Camera {
        if let Some(fov) = self.hud_fov {
            camera.fov_y_deg = fov;
        }
        camera
    }

    // --- HUD-skinned layers (plan 48, waves 2A / 2C-2; `hud_skinned.rs`) ------
    //
    // Independent slots ([`HudLayer::Weapon`] / [`HudLayer::Body`] /
    // [`HudLayer::Offhand`]) drawn through the existing skinned pipeline
    // (`skin_pipeline` / `skinned.wgsl`), in the Primary view only
    // (`view_index == 0`), after the regular skinned objects and before the
    // transparent world materials. They reuse the same material bindings, CSM
    // sample bind group (group 2) and environment / weather uniform, with the
    // ordinary depth test and depth write, so the HUD gets the world's
    // lighting, shadows and fog without a second shader, shadow map or shadow
    // pass. An unused slot (empty or without an instance) costs nothing.

    /// Uploads the skinned mesh + albedo texture of a HUD layer and resets its
    /// instance: nothing is drawn until [`Renderer::set_hud_skinned_instance`]
    /// supplies the transform and the bone palette.
    ///
    /// The layer owns its own vertex / index buffers, texture, bind groups and
    /// single instance, independent of the other layer and of the regular
    /// skinned mesh ([`Renderer::set_skinned_mesh`]). Validation matches
    /// `set_skinned_mesh`: an invalid mesh or texture is an [`RhiError`] (never
    /// a panic) and leaves the previous slot untouched.
    pub fn set_hud_skinned_mesh(
        &mut self,
        layer: HudLayer,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
    ) -> Result<HudSkinnedStats, RhiError> {
        let _z = gwe_profiler::zone!("render/hud_skinned_upload");
        let ctx = HudUploadContext {
            writes: &self.startup_writes,
            device: &*self.device,
            scene_layout: &self.scene_layout,
            skin_layout: &self.skin_layout,
            skin_alpha_layout: &self.skin_alpha_layout,
            sampler: &self.world_sampler,
            env_buffer: &self.env_buffer,
        };
        let stats = self.hud_skinned.set_mesh(layer, mesh, texture, &ctx)?;
        if matches!(layer, HudLayer::Weapon) {
            self.optic_visible = false;
            self.optic = None;
            self.scope_materials = None;
            self.set_optic_views(false, false);
        }
        Ok(stats)
    }

    /// Attaches a rigid sight to the current HUD weapon. The next weapon
    /// instance supplies its pose and tint. Replacing the weapon drops it.
    pub fn set_hud_weapon_optic(
        &mut self,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        local: glam::Mat4,
    ) -> Result<(), RhiError> {
        self.set_hud_weapon_attachment(WeaponAttachment::Optic, mesh, texture, local)
    }

    /// Mount a rigid laser independently of the weapon optic.
    pub fn set_hud_weapon_laser(
        &mut self,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        local: glam::Mat4,
    ) -> Result<(), RhiError> {
        self.set_hud_weapon_attachment(WeaponAttachment::Laser, mesh, texture, local)
    }

    pub fn clear_hud_weapon_laser(&mut self) {
        self.hud_skinned.clear_weapon_laser();
    }

    fn set_hud_weapon_attachment(
        &mut self,
        kind: WeaponAttachment,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        local: glam::Mat4,
    ) -> Result<(), RhiError> {
        let ctx = HudUploadContext {
            writes: &self.startup_writes,
            device: &*self.device,
            scene_layout: &self.scene_layout,
            skin_layout: &self.skin_layout,
            skin_alpha_layout: &self.skin_alpha_layout,
            sampler: &self.world_sampler,
            env_buffer: &self.env_buffer,
        };
        self.hud_skinned.set_weapon_attachment(kind, mesh, texture, local, &ctx)
    }

    /// Bind consecutive index ranges of an optic assembly to their OGF albedos.
    /// Each entry ends at an exclusive index. None keeps the original albedo.
    pub fn set_optic_albedos(
        &mut self,
        mounted: bool,
        sections: &[(u32, Option<WorldTexture>)],
    ) -> Result<(), RhiError> {
        let ctx = HudUploadContext {
            writes: &self.startup_writes,
            device: &*self.device,
            scene_layout: &self.scene_layout,
            skin_layout: &self.skin_layout,
            skin_alpha_layout: &self.skin_alpha_layout,
            sampler: &self.world_sampler,
            env_buffer: &self.env_buffer,
        };
        self.hud_skinned.set_optic_albedos(mounted, sections, &ctx)
    }

    /// Uploads the single instance (world transform, albedo tint and bone
    /// palette) of a HUD layer uploaded by
    /// [`Renderer::set_hud_skinned_mesh`]. Call once per frame before
    /// [`Renderer::frame`]; the layer is then drawn in the Primary view.
    ///
    /// The palette is padded with identity / truncated to the mesh's
    /// `bone_count` exactly like [`Renderer::set_skinned_instances`]. Errors
    /// when the layer has no mesh, when the palette exceeds
    /// [`crate::skinned::SKIN_MAX_BONES`] or when the transform / tint /
    /// palette contain non-finite values; a rejected update keeps the previous
    /// instance.
    pub fn set_hud_skinned_instance(
        &mut self,
        layer: HudLayer,
        instance: &SkinnedInstance<'_>,
    ) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/hud_skinned_update");
        self.hud_skinned.set_instance(layer, instance, &*self.device)?;
        if layer == HudLayer::Weapon && self.scope_materials.is_some() {
            self.set_lens_pose(Some(instance.model));
        }
        Ok(())
    }

    /// Stops drawing a HUD layer while keeping its mesh and texture uploaded
    /// (the next [`Renderer::set_hud_skinned_instance`] resumes without a new
    /// mesh upload). Zero cost: no draw call, no uniform write.
    pub fn clear_hud_skinned_instance(&mut self, layer: HudLayer) {
        self.hud_skinned.clear_instance(layer);
        if layer == HudLayer::Weapon {
            self.set_lens_pose(None);
        }
    }

    /// Drops the mesh, texture, buffers and bind groups of a HUD layer: the
    /// slot becomes empty and costs nothing (no draw call, no uniform write,
    /// frame identical to a frame without the feature).
    pub fn clear_hud_skinned(&mut self, layer: HudLayer) {
        self.hud_skinned.clear(layer);
        if matches!(layer, HudLayer::Weapon) {
            self.optic_visible = false;
            self.optic = None;
            self.scope_materials = None;
            self.set_optic_views(false, false);
        }
    }

    /// Summary of a HUD layer (`None` while the slot is empty).
    pub fn hud_skinned_stats(&self, layer: HudLayer) -> Option<HudSkinnedStats> {
        self.hud_skinned.stats(layer)
    }

    /// Enables / disables shadow casting of a HUD layer through the existing
    /// per-instance skinned shadow pipeline (Primary cascades only, no extra
    /// pass or shadow map). Default `false`: HUD layers are receiver-only.
    /// Intended for [`HudLayer::Body`]; a viewmodel in the
    /// [`HudLayer::Weapon`] slot should normally stay receiver-only. Errors
    /// when the slot is empty.
    pub fn set_hud_skinned_cast_shadow(
        &mut self,
        layer: HudLayer,
        cast: bool,
    ) -> Result<(), RhiError> {
        self.hud_skinned.set_cast_shadow(layer, cast)
    }

    /// Shadow-caster flag of a HUD layer (`false` for an empty slot).
    pub fn hud_skinned_casts_shadow(&self, layer: HudLayer) -> bool {
        self.hud_skinned.casts_shadow(layer)
    }

    /// Uploads the per-instance data for the batched skinned path: all
    /// instances of the mesh set by [`Renderer::set_skinned_mesh`] are drawn
    /// in one draw per populated LOD and pass.
    ///
    /// The palettes of all instances live in one read-only storage buffer
    /// (`bones * 64` bytes per instance, contiguous) and the instance
    /// transforms/tints in a second one (80 bytes per instance). A third buffer
    /// maps compact draw indices back to the shared poses. These buffers
    /// and their bind group are reused across frames and only grow when the
    /// instance count exceeds their capacity; the CPU staging buffers are
    /// reused as well, so steady-state updates allocate nothing. An empty
    /// slice disables the batch (the mesh stays uploaded).
    pub fn set_skinned_batch(
        &mut self,
        instances: &[SkinnedInstance<'_>],
    ) -> Result<(), RhiError> {
        self.set_skinned_population(instances, &[])
    }

    /// Configure before uploading the crowd. Existing LOD resources are immutable.
    pub fn set_crowd_options(&mut self, options: crate::CrowdOptions) -> Result<(), RhiError> {
        if self.skinned.is_some() {
            return Err(RhiError::Backend(
                "set crowd options before uploading meshes".into(),
            ));
        }
        self.crowd_options = options;
        Ok(())
    }

    /// Register another body or accessory in the primary skeleton's bind space.
    /// Bit 0 selects the original mesh. Multiple bits can share the same pose.
    pub fn add_skinned_part(
        &mut self,
        bit: u64,
        mesh: &SkinnedMesh,
        texture: &WorldTexture,
        material: SkinnedMaterial,
    ) -> Result<(), RhiError> {
        let Some(main) = self.skinned.as_ref() else {
            return Err(RhiError::Backend("missing crowd base mesh".into()));
        };
        if main.bones != mesh.bone_count
            || !bit.is_power_of_two()
            || bit == 1
            || self.skin_parts.iter().any(|p| p.geometry.mask == bit)
            || main.batch_instances_count != 0
        {
            return Err(RhiError::Backend(
                "invalid, duplicate or late crowd part, or incompatible palette".into(),
            ));
        }
        let stats = self.crowd_stats();
        let reserve = self.crowd_reserve(mesh.bone_count, stats.meshes as u64 + 1);
        let used = stats.bytes() - stats.storage_bytes + reserve.max(stats.storage_bytes);
        let (mut part, _) = self.make_skin(mesh, texture, used)?;
        part.geometry.mask = bit;
        part.material = material;
        if self.device.capabilities().rt {
            self.ray_actors.add_mesh(bit, mesh);
        }
        self.skin_parts.push(part);
        Ok(())
    }

    /// Mesh and texture payload plus allocated batch storage. No double-counting instances.
    pub fn crowd_stats(&self) -> crate::CrowdStats {
        let mut stats = self.crowd_stats;
        for s in self.skinned.iter().chain(&self.skin_parts) {
            stats.meshes += 1;
            stats.vertices += s.vertex_count as u64;
            stats.mesh_bytes +=
                s.vertex_count as u64 * SKIN_VERTEX_STRIDE as u64 + s.geometry.index_bytes;
            stats.texture_bytes += s.geometry.texture_bytes;
            stats.storage_bytes += s.batch_instances_cap + s.batch_palettes_cap + s.visibility_cap;
        }
        stats
    }

    /// Diagnostics for the latest frame. Actor slots submitted in colour
    /// draws across active views, excluding shadow-only draws. Mesh parts and
    /// repeated views of one slot count once. This does not measure pixel coverage.
    /// Returns the union, primary, scope and rear view counts in that order.
    pub fn submitted_crowd_counts(&self, report: &FrameReport, seen: &mut Vec<u8>) -> [usize; 4] {
        let mut counts = [0; 4];
        seen.clear();
        if self.crowd_stats.color_triangles == 0 || self.frame_index.checked_sub(1) != Some(report.frame_index) {
            return counts;
        }
        seen.resize(self.crowd_actors.len(), 0);
        for (vi, view) in self.views.iter().enumerate() {
            if !report.views.iter().any(|v| v.rendered && v.id == view.id) {
                continue;
            }
            let mask = match view.id {
                ViewId::PRIMARY => 1,
                ViewId::SCOPE_LENS => 2,
                ViewId::REAR_VIEW => 4,
                _ => 8,
            };
            for part in self.skinned.iter().chain(&self.skin_parts) {
                for draw in part.geometry.draws(vi, 0) {
                    if draw.indices.is_empty() {
                        continue;
                    }
                    for index in draw.instances.clone() {
                        seen[self.crowd_indices[index as usize] as usize] |= mask;
                    }
                }
            }
        }
        for &mask in seen.iter() {
            counts[0] += usize::from(mask != 0);
            for i in 0..3 {
                counts[i + 1] += usize::from(mask & (1 << i) != 0);
            }
        }
        counts
    }

    /// Includes forced redraws after a visibility change, just like frame().
    pub fn view_active(&self, index: usize) -> bool {
        self.view_active_at(index, self.frame_index)
    }

    fn view_active_at(&self, index: usize, frame_index: u64) -> bool {
        if let Some(mask) = self.optic_views {
            return mask.get(index).copied().unwrap_or(false)
                && (index != 2 || self.reflection_due(frame_index));
        }
        self.views.get(index).is_some_and(|v| {
            v.is_due(frame_index)
                || self.world.as_ref().is_some_and(|w| w.refresh_views[index])
        })
    }

    fn prepare_crowd(&mut self, active: &[usize]) {
        self.crowd_stats = Default::default();
        let light_dir = Vec3::from_array(self.celestial_light(self.environment).0.sun_dir);
        let Some(main) = self.skinned.as_mut() else {
            return;
        };
        if main.batch_instances_count == 0 {
            return;
        }
        let _zone = gwe_profiler::zone!("render/crowd_lists");
        let out = &mut self.crowd_indices;
        out.clear();
        if self.contact_shadows && self.deferred && (self.flashlight || self.underground) {
            local_skin::append_indices(out, main, &self.skin_parts, &self.crowd_actors);
        }
        let bones = main.bones as usize;
        let poses = bytemuck::cast_slice(&main.batch_palettes_staging);
        for (idx, &vi) in active.iter().enumerate() {
            let target = &self.view_targets[vi];
            let cam = &self.views[vi].camera;
            let aspect = target.width as f32 / target.height.max(1) as f32;
            let shadows = if self.shadow_settings.enabled && self.shadow_gpu.alloc.is_some()
                && !(self.shared_scope_csm && vi == 1) {
                compute_shadow_cascades(
                    cam,
                    aspect,
                    light_dir,
                    self.shadow_settings,
                )
            } else {
                Default::default()
            };
            let receivers = if self.crowd_options.cull && shadows.count > 0 {
                crate::crowd::ReceiverClip::new(cam, aspect, &shadows, self.shadow_settings)
            } else {
                None
            };
            let mut ctx = crate::crowd::Context {
                view: vi,
                first_view: idx == 0,
                cam,
                aspect,
                height: target.height,
                resolution: self.shadow_settings.resolution,
                shadows: &shadows,
                receivers: receivers.as_ref(),
                actors: &self.crowd_actors,
                color_distance: self.crowd_color_distance,
                poses,
                bones,
                options: self.crowd_options,
                alpha_test: main.material.alpha_test,
            };
            main.geometry.prepare(&ctx, out, &mut self.crowd_stats);
            for part in &mut self.skin_parts {
                ctx.alpha_test = part.material.alpha_test;
                part.geometry.prepare(&ctx, out, &mut self.crowd_stats);
            }
        }
        if !out.is_empty() {
            self.device.write_buffer(
                main.visibility.as_ref().unwrap(),
                0,
                bytemuck::cast_slice(out),
            );
        }
    }

    /// Upload poses once. Provide one (stable actor id, mesh bit mask) per pose,
    /// or an empty slice to render the primary mesh for every instance.
    pub fn set_skinned_population(
        &mut self,
        instances: &[SkinnedInstance<'_>],
        parts: &[(u64, u64)],
    ) -> Result<(), RhiError> {
        self.set_skinned_population_limited(instances, parts, f32::INFINITY)
    }

    /// The caster union may include actors beyond the colour cutoff. Apply
    /// that cutoff independently to the posed geometry for each camera.
    pub fn set_skinned_population_limited(
        &mut self,
        instances: &[SkinnedInstance<'_>],
        parts: &[(u64, u64)],
        color_distance: f32,
    ) -> Result<(), RhiError> {
        if !parts.is_empty() {
            let allowed = self.skin_parts.iter().fold(1, |a, p| a | p.geometry.mask);
            if parts.len() != instances.len()
                || parts
                    .iter()
                    .any(|(_, mask)| *mask == 0 || mask & !allowed != 0)
            {
                return Err(RhiError::Backend("invalid crowd instance masks".into()));
            }
        }
        let used = if self.crowd_options.byte_limit > 0 {
            let report = self.crowd_stats();
            report.bytes() - report.storage_bytes
        } else {
            0
        };
        let _z = gwe_profiler::zone!("render/skinned_batch_update");
        let Some(skinned) = self.skinned.as_mut() else {
            return Err(RhiError::Backend(
                "set_skinned_batch: no skinned mesh uploaded".to_string(),
            ));
        };
        // R6: bone addressing against the mesh palette before any upload.
        for (i, inst) in instances.iter().enumerate() {
            if let Err(e) = check_skin_palette(inst.skin, skinned.bones) {
                return Err(RhiError::Backend(e.message(&format!(
                    "skinned batch instance {i}"
                ))));
            }
        }
        let n = instances.len();
        if n == 0 {
            skinned.batch_instances_count = 0;
            self.local_casters.clear();
            return Ok(());
        }
        let bones = skinned.bones as usize;
        // R5: the three batch buffers are bound as one read-only storage buffer
        // each, so their sizes are checked against the storage-buffer binding
        // limit (128 MiB, 44 620 full 47-bone poses) before any buffer is
        // created or grown.
        let (needed_instances, needed_palettes) =
            skin_batch_bytes(n, skinned.bones).map_err(RhiError::Backend)?;

        // Build a complete replacement set before publishing any buffer.
        let slots = if parts.is_empty() {
            n
        } else {
            parts.iter().map(|(_, m)| m.count_ones() as usize).sum()
        };
        let ids = slots as u64 * (self.views.len() as u64 * crate::crowd::PASSES as u64 + 1) * 4;
        let cap = |need: u64, old: u64| {
            if need <= old {
                Ok(old)
            } else {
                grow_skinned_capacity(need, old, crate::skinned::SKIN_MAX_STORAGE_BINDING_BYTES)
                    .ok_or_else(|| {
                        RhiError::Backend(format!(
                            "crowd storage exceeds device limit: {need} bytes"
                        ))
                    })
            }
        };
        let mut sizes = [
            cap(needed_instances, skinned.batch_instances_cap)?,
            cap(needed_palettes, skinned.batch_palettes_cap)?,
            cap(ids, skinned.visibility_cap)?,
        ];
        let limit = self.crowd_options.byte_limit;
        if limit > 0 && used + sizes.iter().sum::<u64>() > limit {
            // Forego geometric growth before refusing a population that still fits.
            sizes = [
                needed_instances.max(skinned.batch_instances_cap),
                needed_palettes.max(skinned.batch_palettes_cap),
                ids.next_multiple_of(16).max(skinned.visibility_cap),
            ];
        }
        let total = used + sizes.iter().sum::<u64>();
        if limit > 0 && total > limit {
            return Err(RhiError::Backend(format!(
                "crowd payload {total} exceeds budget {limit}"
            )));
        }
        let old = [
            skinned.batch_instances_cap,
            skinned.batch_palettes_cap,
            skinned.visibility_cap,
        ];
        if sizes != old || skinned.batch_bind_group.is_none() {
            let buffer = |i: usize, prev: &Option<Buffer>, name: &str| {
                if old[i] == sizes[i] {
                    if let Some(buf) = prev {
                        return Ok(buf.clone());
                    }
                }
                self.device.create_buffer(&BufferDesc::new(
                    name,
                    sizes[i],
                    BufferUsage::STORAGE | BufferUsage::COPY_DST,
                ))
            };
            let buffers = [
                buffer(0, &skinned.batch_instances, "skin-batch-instances")?,
                buffer(1, &skinned.batch_palettes, "skin-batch-palettes")?,
                buffer(2, &skinned.visibility, "skin-visible-ids")?,
            ];
            let group = self.device.create_bind_group(&BindGroupDesc {
                label: "skin-batch-bg1".into(),
                layout: self.skin_batch_storage_layout.clone(),
                entries: buffers
                    .iter()
                    .enumerate()
                    .map(|(i, b)| BindGroupEntry {
                        binding: i as u32,
                        resource: BindingResource::StorageBuffer {
                            buffer: b.clone(),
                            offset: 0,
                            size: sizes[i],
                        },
                    })
                    .collect(),
            })?;
            let [instances_buf, palettes, visibility] = buffers;
            skinned.batch_instances = Some(instances_buf);
            skinned.batch_palettes = Some(palettes);
            skinned.visibility = Some(visibility);
            [
                skinned.batch_instances_cap,
                skinned.batch_palettes_cap,
                skinned.visibility_cap,
            ] = sizes;
            self.crowd_hiz.get_mut().unwrap().clear();
            skinned.batch_bind_group = Some(group);
        }
        self.crowd_actors.clear();
        self.crowd_actors
            .extend(instances.iter().enumerate().map(|(i, inst)| {
                let (id, mask) = parts.get(i).copied().unwrap_or((i as u64, 1));
                crate::crowd::Actor {
                    model: inst.model,
                    mask,
                    id,
                }
            }));
        // Fill the reusable float staging buffers and upload each storage
        // buffer with a single write. Each instance's model/tint and its whole
        // palette slice are copied in bulk (no per-float conversions /
        // `extend_from_slice` calls); the f32 staging vectors are viewed as
        // bytes only for `write_buffer` (all supported hosts are
        // little-endian, matching the previous `to_le_bytes` layout).
        {
            let _z = gwe_profiler::zone!("render/skinned_batch_pack");
            let inst_stage = &mut skinned.batch_instances_staging;
            let pal_stage = &mut skinned.batch_palettes_staging;
            inst_stage.clear();
            pal_stage.clear();
            inst_stage.reserve(n * SKIN_INSTANCE_FLOATS);
            pal_stage.reserve(n * bones * SKIN_MATRIX_FLOATS);
            let cache_enabled = self.visual_flags & VISUAL_PROBE_CACHE != 0;
            for inst in instances {
                let model: &[f32; 16] = inst.model.as_ref();
                inst_stage.extend_from_slice(model);
                let tint = match self.world.as_mut() {
                    Some(WorldGpu { floor_probes: Some(probes), probe_cache, .. }) =>
                        probes.tint_with_cache(
                            inst.model.w_axis.truncate(), inst.tint, &self.environment,
                            self.underground, cache_enabled.then_some(probe_cache),
                        ),
                    _ => skin_tint(None, &self.environment, inst, self.underground),
                };
                inst_stage.extend_from_slice(&tint);
                let skin = inst.skin;
                let have = skin.len().min(bones);
                if have > 0 {
                    // The whole palette slice is copied in one bulk extend.
                    let cols: &[f32] = bytemuck::cast_slice(&skin[..have]);
                    pal_stage.extend_from_slice(cols);
                }
                for _ in have..bones {
                    pal_stage.extend_from_slice(&SKIN_IDENTITY_COLS);
                }
            }
        }
        {
            let _z = gwe_profiler::zone!("render/skinned_batch_write");
            self.device.write_buffer(
                skinned.batch_instances.as_ref().unwrap(),
                0,
                bytemuck::cast_slice(&skinned.batch_instances_staging),
            );
            self.device.write_buffer(
                skinned.batch_palettes.as_ref().unwrap(),
                0,
                bytemuck::cast_slice(&skinned.batch_palettes_staging),
            );
        }
        self.crowd_color_distance = color_distance.max(0.);
        skinned.batch_instances_count = n as u32;
        if self.contact_shadows && self.deferred && (self.flashlight || self.underground) {
            local_casters::update(&mut self.local_casters, self.views[0].camera.position,
                instances.iter().map(|inst| inst.model.w_axis.truncate()));
        } else {
            self.local_casters.clear();
        }
        Ok(())
    }

    /// Sets the world lighting/atmosphere uniform used by all scene shaders
    /// (world mesh, test scene, skinned NPCs). Takes effect on the next
    /// frame; [`Environment::default`] is applied at construction. The
    /// exposure / tone mapping controls (see [`Renderer::set_tonemap`]) live
    /// in the two reserved padding slots of the same uniform and are kept.
    pub fn set_environment(&mut self, env: Environment) {
        self.environment = env;
        self.write_env_uniform(self.environment);
    }

    /// Environment currently applied to the scene shaders.
    pub fn environment(&self) -> Environment {
        self.environment
    }

    /// Sets the cutaway occlusion options (plan 39). Stored CPU-side and
    /// uploaded per frame; [`CutawaySettings::default`] is disabled and leaves
    /// every frame bit-identical. See [`crate::cutaway`].
    pub fn set_cutaway_settings(&mut self, settings: CutawaySettings) {
        self.cutaway = settings.sanitized();
    }

    /// Cutaway occlusion options currently stored.
    pub fn cutaway_settings(&self) -> CutawaySettings {
        self.cutaway
    }

    /// Replaces the cut sphere list uploaded to the world / G-buffer shaders
    /// (`cutaway.wgsl`). The stored buffer is reused (no per-frame
    /// allocation); points with non-finite centres are ignored and at most
    /// [`crate::cutaway::CUTAWAY_MAX_POINTS`] points are kept (the effective
    /// count is further capped by `CutawaySettings::max_points`).
    pub fn set_cutaway_points(&mut self, points: &[CutPoint]) {
        self.cutaway_contacts = false;
        self.cutaway_points.clear();
        for p in points {
            if self.cutaway_points.len() >= crate::cutaway::CUTAWAY_MAX_POINTS {
                break;
            }
            if p.center.is_finite() {
                self.cutaway_points.push(*p);
            }
        }
    }

    /// The app classifies every world hit using the collision normal.
    /// Unlike manual spheres, non-wall contacts may only cut slabs.
    pub fn set_cutaway_contacts(&mut self, points: &[CutPoint]) {
        self.set_cutaway_points(points);
        self.cutaway_contacts = true;
    }

    /// Cut spheres currently stored for upload.
    pub fn cutaway_points(&self) -> &[CutPoint] {
        &self.cutaway_points
    }

    /// Base environment for the weather layer: the environment captured the
    /// first time the weather was applied (`set_weather_base_env`), or the
    /// current environment while no weather has been applied yet.
    pub fn weather_base_env(&self) -> Environment {
        self.weather_base_env.unwrap_or(self.environment)
    }

    /// Remembers the base environment for the weather layer (see
    /// [`Renderer::weather_base_env`]).
    pub fn set_weather_base_env(&mut self, env: Environment) {
        self.weather_base_env = Some(env);
    }

    /// Applies cascaded shadow map (CSM) settings; values are clamped by
    /// [`ShadowSettings::sanitized`]. Disabled (`false`, the default) issues no
    /// shadow passes and leaves the shading identical to a renderer without
    /// shadows. Enabling allocates per-view cascade depth maps (and rebuilds
    /// the sampling bind groups) only when the resolution / cascade count
    /// changed; the depth-only pass pipelines and uniforms already exist.
    pub fn set_shadows(&mut self, settings: ShadowSettings) {
        let _z = gwe_profiler::zone!("render/set_shadows");
        let s = settings.sanitized();
        let old = self.shadow_settings;
        if s.enabled {
            if self.shadow_gpu.alloc != Some((s.resolution, s.cascades)) {
                if let Err(e) = self.rebuild_shadow_textures(s.resolution, s.cascades) {
                    log::warn!(
                        "set_shadows: allocating {}x{} x{} shadow maps failed, keeping previous state: {e}",
                        s.resolution,
                        s.resolution,
                        s.cascades
                    );
                    return;
                }
            }
            self.shadow_settings = s;
        } else {
            self.shadow_settings = s;
            // Shading switches off; the cached depth maps stay allocated for
            // the next enable with the same resolution/cascade count.
            let zero = [0u8; SHADOW_UNIFORM_BYTES as usize];
            for buf in &self.shadow_gpu.sample_uniforms {
                self.device.write_buffer(buf, 0, &zero);
            }
        }
        let old_passes = if old.enabled {
            old.cascades.clamp(1, MAX_SHADOW_CASCADES)
        } else {
            0
        };
        let new_passes = if self.shadow_settings.enabled {
            self.shadow_settings.cascades.clamp(1, MAX_SHADOW_CASCADES)
        } else {
            0
        };
        if old_passes != new_passes {
            self.rebuild_gpu_slots();
        }
    }

    /// Shadow settings currently applied (sanitized).
    pub fn shadows(&self) -> ShadowSettings {
        self.shadow_settings
    }

    /// Applies exposure / tone mapping to all scene shaders (world, test
    /// scene, skinned). Values are clamped by [`TonemapSettings::sanitized`];
    /// the default (`exposure: 1.0`, `mode: None`) is a pixel-exact no-op.
    /// Applies exposure / tone mapping. In HDR mode the scene shaders write
    /// linear colour into `Rgba16Float` targets and the Primary Composite pass
    /// applies exposure + the curve into the LDR output; legacy mode applies
    /// them inside every scene shader. Values are clamped by
    /// [`TonemapSettings::sanitized`]; the default (`exposure: 1.0`,
    /// `mode: None`) is a no-op.
    pub fn set_tonemap(&mut self, settings: TonemapSettings) {
        let _z = gwe_profiler::zone!("render/set_tonemap");
        self.tonemap = settings.sanitized();
        self.write_env_uniform(self.environment);
        // HDR Composite tone mapping quads carry their own `{ rect, tonemap }`
        // uniform: rewrite the exposure / mode slots (the rect stays).
        if !self.tonemap_quads.is_empty() {
            let exposure = self.tonemap.exposure;
            let mode = self.tonemap.mode.code();
            for quad in &self.tonemap_quads {
                let values = [
                    quad.rect[0],
                    quad.rect[1],
                    quad.rect[2],
                    quad.rect[3],
                    exposure,
                    mode,
                    0.0,
                    0.0,
                ];
                self.device.write_buffer(&quad.uniform, 0, &f32_bytes(&values));
            }
        }
    }

    /// Exposure / tone mapping currently applied.
    pub fn tonemap(&self) -> TonemapSettings {
        self.tonemap
    }

    /// Applies the procedural sky settings (`--sky` / `--no-sky`, weather).
    /// Values are clamped by [`SkySettings::sanitized`]; the sky triangle is
    /// drawn at the end of every Scene pass only while enabled.
    pub fn set_sky(&mut self, settings: SkySettings) {
        self.sky = settings.sanitized();
    }

    /// Sky settings currently applied (sanitized).
    pub fn sky(&self) -> SkySettings {
        self.sky
    }


    // --- wave 20B: weather sky / clouds / water / rain ---------------------

    fn sky_horizon_mode(&self) -> f32 {
        u8::from(self.visual_flags & VISUAL_SKY_HORIZON != 0) as f32
    }

    /// An authored weather event owns the sky and its reflection until it ends.
    /// Leave the normal procedural fallback in place when its DDS is missing.
    pub fn set_authored_sky(&mut self, authored: bool) {
        self.authored_sky = authored;
    }

    /// Update local time without replacing the selected weather file.
    /// Each complete 24-hour cycle advances the optional sky calendar.
    pub fn set_sky_hour(&mut self, hour: f32) {
        if self.sky_clock.set_hour(hour) {
            self.env_visual_dirty = true;
        }
    }

    /// Night, twilight and weather-event controls applied to all views.
    pub fn set_sky_controls(&mut self, controls: crate::celestial::SkyControls) {
        let day = self.sky_clock.controls.day;
        self.sky_clock.controls = controls;
        if let Some(original) = &mut self.original_sky_day {
            *original = controls.day;
            self.sky_clock.controls.day = day;
        }
        self.env_visual_dirty = true;
    }

    /// Keep a live edit to r_sky_day for when the seasonal clock releases it.
    pub fn set_climate_day(&mut self, day: Option<f32>) {
        let next = match day {
            Some(day) => {
                self.original_sky_day.get_or_insert(self.sky_clock.controls.day);
                day
            }
            None => self.original_sky_day.take().unwrap_or(self.sky_clock.controls.day),
        };
        if self.sky_clock.controls.day != next {
            self.sky_clock.controls.day = next;
            self.env_visual_dirty = true;
        }
    }

    pub fn is_underground(&self) -> bool {
        self.underground
    }

    /// Share the static cover and contact state with local movement.
    pub fn snow_tracks(&self) -> crate::snow_tracks::SnowTracks {
        self.snow_tracks.clone()
    }

    pub fn sync_snow_tracks(&mut self) {
        let mut bytes = [0; crate::snow_tracks::GPU_BYTES];
        let eye = self.views.first().map_or([0.; 3], |v| v.camera.position.to_array());
        if let Some(visible) = self.snow_tracks.take_gpu(eye, &mut bytes) {
            if visible {
                self.device.write_buffer(&self.snow_track_buffer, 0, &bytes);
            }
            if self.snow_visible != visible {
                self.snow_visible = visible;
                self.env_visual_dirty = true;
            }
        }
    }

    /// Apply visual weights from the calendar's winter, spring, summer and autumn.
    pub fn set_seasonal_leaves(&mut self, season: [f32; 4], strength: f32) {
        let [winter, spring, _, autumn] = season;
        let next = [
            spring * strength,
            autumn * strength,
            winter * strength,
            (0.78 * winter + 0.24 * autumn) * strength,
        ];
        if self.seasonal_leaves != next {
            self.seasonal_leaves = next;
            write_uniform_f32(&*self.device, &self.seasonal_leaves_uniform, &next, &mut [0; 16]);
        }
    }

    pub fn set_leaf_litter(&mut self, coverage: f32) {
        let next = if coverage.is_finite() { coverage.clamp(0., 1.) } else { 0. };
        if self.leaf_litter != next {
            self.leaf_litter = next;
            self.env_visual_dirty = true;
        }
    }

    pub fn set_snow_cover(&mut self, cm: f32, quality: u8, through: f32, leaves: f32) {
        // Surface colour saturates at 10 cm. Geometry uses the real depth.
        self.snow_mesh.set_depth(cm, quality, through);
        let next = if quality == 0 && through == 0. && leaves == 0. {
            [0.; 2]
        } else {
            // Exact integer in a spare f32 lane. Two 8-bit gains and 2 bits of quality.
            let unorm = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
            let controls = quality.min(2) as u32 | (unorm(through) << 2) | (unorm(leaves) << 10);
            let depth = if quality > 0 && cm.is_finite() { cm.clamp(0., 10.) } else { 0. };
            [(depth * 100.).round() / 100., controls as f32]
        };
        if self.snow_cover != next {
            self.snow_cover = next;
            self.env_visual_dirty = true;
        }
    }

    /// While playing an event, pause the renderer's hourly weather override.
    pub fn set_weather_event(&mut self, glow: Option<f32>) {
        self.sky_clock.effect = glow;
        self.env_visual_dirty = true;
    }

    fn sky_open(&self) -> f32 {
        crate::celestial::transmission(&self.cloud_profile, self.clouds)
    }

    fn clear_weather_sky(&self) -> bool {
        (self.sky_cube_bound || self.sky_clock.hour.is_some()) && !self.authored_sky
            && !self.clouds_legacy && self.visual_flags & VISUAL_SKY_CLEAR != 0
    }

    fn celestial_light(&self, env: Environment) -> (Environment, f32) {
        if self.underground { return (env, 0.); }
        self.sky_clock.environment(env, self.sky_open(), self.rain.density)
    }

    // A positive mode selects the gradient. Negative values carry the
    // transient red glow of the event cube, shared with the water shader.
    fn sky_background_mode(&self, clear: bool) -> f32 {
        if clear { 1.0 } else if self.authored_sky && !self.underground {
            -self.sky_clock.surge_light()
        } else { 0.0 }
    }

    fn sky_for_background(&self) -> SkySettings {
        if self.clear_weather_sky() {
            self.sky_clock.sky(self.sky.clear_background(), self.sky_open())
        } else {
            self.sky
        }
    }

    /// Binds the weather sky textures (wave 20B): the `sky_texture` cube map
    /// packed as a 3x2 atlas and the `clouds_texture` 2D layer. `None` (the
    /// default) keeps the procedural gradient and disables the cloud layer.
    ///
    /// The sky bind groups are rebuilt with the new textures; errors leave
    /// the previous textures bound.
    pub fn set_sky_textures(&mut self, textures: SkyTextures) -> Result<(), RhiError> {
        let device = self.device.clone();
        let upload = |label: &str, t: &Option<WorldTexture>| -> Result<Option<TextureResource>, RhiError> {
            match t {
                Some(t) if t.is_valid() => upload_world_texture(&*device, label, t).map(Some),
                _ => Ok(None),
            }
        };
        let sky_tex = upload("sky-atlas", &textures.sky)?;
        let clouds_tex = upload("sky-clouds", &textures.clouds)?;
        self.sky_gpu.event = EventSky::default();
        self.sky_gpu.sky_texture = sky_tex;
        self.sky_gpu.clouds_texture = clouds_tex;
        self.sky_cube_bound = self.sky_gpu.sky_texture.is_some();
        self.clouds_bound = self.sky_gpu.clouds_texture.is_some();
        self.rebuild_sky_bind_groups()?;
        self.rebuild_water_bind_group()
    }

    /// Advance the timed sky without keeping a CPU cache of the whole clip.
    /// GPU handles are reused in either order (A-B-A), including repeated keys.
    /// Returns true only when the bindings changed.
    pub fn set_event_sky_textures(
        &mut self,
        pair: [&str; 2],
        position: f32,
        phase: f32,
        mut load: impl FnMut(&str) -> Option<WorldTexture>,
    ) -> Result<bool, RhiError> {
        let width = self.sky_clock.controls.surge_blend.clamp(0., 1.);
        let (names, blend) = if pair[0] == pair[1] || width == 0. {
            ([pair[usize::from(position >= 0.5)], ""], 0.)
        } else {
            // Compress the crossfade about the original nearest-key switch.
            let t = ((position - 0.5) / width + 0.5).clamp(0., 1.);
            (pair, t * t * (3. - 2. * t))
        };
        let gpu = &self.sky_gpu;
        if gpu.event.names == names {
            self.sky_gpu.event.blend = blend;
            self.sky_gpu.event.phase = phase;
            return Ok(false);
        }
        let mut resolve = |name: &str| -> Result<Option<TextureResource>, RhiError> {
            if name.is_empty() {
                return Ok(None);
            }
            if name == gpu.event.names[0] {
                return Ok(gpu.sky_texture.clone());
            }
            if name == gpu.event.names[1] {
                return Ok(gpu.event.next.clone());
            }
            load(name).filter(WorldTexture::is_valid)
                .map(|texture| upload_world_texture(&*self.device, "event-sky", &texture))
                .transpose()
        };
        let first = resolve(names[0])?;
        let next = resolve(names[1])?;
        self.sky_gpu.sky_texture = first;
        self.sky_gpu.clouds_texture = None;
        self.sky_gpu.event = EventSky { names: names.map(str::to_owned), next, phase, blend };
        self.sky_cube_bound = self.sky_gpu.atlas().is_some();
        self.clouds_bound = false;
        self.rebuild_sky_bind_groups()?;
        self.rebuild_water_bind_group()?;
        Ok(true)
    }

    // Only the authored atlas branch reads these values. The cloud tint
    // (sky) and gradient zenith (water) are both unused in that branch.
    fn event_sky_params(&self) -> Option<[f32; 4]> {
        if self.underground || !self.authored_sky || !self.sky_cube_bound {
            return None;
        }
        let envelope = self.sky_clock.effect?;
        let event = &self.sky_gpu.event;
        let controls = self.sky_clock.controls;
        let blend = if self.sky_gpu.sky_texture.is_some() && event.next.is_some() {
            event.blend
        } else { 0. };
        Some([blend, event.phase, envelope * controls.surge_front,
              envelope * controls.surge_arcs * self.fx_flash_intensity])
    }

    /// Rebuilds the sky pass bind groups from the bound sky atlas, the
    /// weather `clouds_texture` layer and the cloud noise tile (`clouds.rs`):
    /// binding 4 holds the `sky_oblaka` layer in `legacy` mode and the
    /// procedural noise tile otherwise, binding 6 is the per-view
    /// `CloudUniform`.
    fn rebuild_sky_bind_groups(&mut self) -> Result<(), RhiError> {
        let sky_ref = self
            .sky_gpu
            .atlas()
            .unwrap_or(&self.sky_gpu.fallback);
        // Both cloud paths are suspended while an event owns the sky.
        let clouds_ref = if let Some(next) = &self.sky_gpu.event.next {
            next
        } else if self.clouds_legacy {
            self.sky_gpu
                .clouds_texture
                .as_ref()
                .unwrap_or(&self.sky_gpu.fallback)
        } else {
            &self.clouds_gpu.noise
        };
        let mut bind_groups = Vec::with_capacity(self.sky_gpu.uniforms.len());
        for (vi, uniform) in self.sky_gpu.uniforms.iter().enumerate() {
            let cloud_uniform = self.clouds_gpu.uniforms.get(vi).unwrap_or(uniform);
            bind_groups.push(make_sky_bind_group(
                &*self.device,
                &self.sky_layout,
                uniform,
                &self.env_buffer,
                &self.world_lmap_sampler,
                &self.world_sampler,
                sky_ref,
                clouds_ref,
                cloud_uniform,
            )?);
        }
        self.sky_gpu.bind_groups = bind_groups;
        Ok(())
    }

    /// `true` while a weather sky cube atlas is bound to the sky pass.
    pub fn sky_cube_bound(&self) -> bool {
        self.sky_cube_bound
    }

    /// `true` while a weather clouds texture is bound to the sky pass.
    pub fn clouds_bound(&self) -> bool {
        self.clouds_bound
    }

    // --- clouds (wave 21, `clouds.rs`) --------------------------------------

    /// Applies the engine cloud settings (`plan §1.9`) and the effective
    /// weather profile. Called once per weather / mode change, never per
    /// frame: the per-frame time and wind values are packed into the
    /// per-view `CloudUniform` in `encode_view`. Switching to `legacy` or
    /// back re-binds the sky cloud texture (noise tile ↔ `sky_oblaka`).
    pub fn set_clouds(&mut self, settings: CloudSettings, profile: CloudProfile) {
        self.clouds = settings.sanitized();
        self.cloud_profile = profile;
        self.env_visual_dirty = true;
        let legacy = self.clouds.enabled && matches!(self.clouds.mode, CloudMode::Legacy);
        if legacy != self.clouds_legacy {
            self.clouds_legacy = legacy;
            if let Err(e) = self.rebuild_sky_bind_groups() {
                log::warn!("set_clouds: sky bind group rebuild failed: {e}");
            }
        }
    }

    /// Scale weather-driven sway on authored tree canopies.
    pub fn set_tree_wind(&mut self, strength: f32) {
        self.tree_wind_strength = if strength.is_finite() {
            strength.clamp(0.0, 3.0)
        } else {
            0.0
        };
    }

    /// Change procedural cloud radiance without affecting opacity or shadows.
    pub fn set_cloud_brightness(&mut self, scale: f32) {
        self.cloud_brightness = if scale.is_finite() { scale.clamp(0.25, 2.0) } else { 1.0 };
    }

    /// Update the local air mass without rebuilding the weather profile.
    pub fn set_cloud_convection(&mut self, value: crate::clouds_profile::CloudConvection) {
        self.cloud_convection = value;
    }

    /// Cloud settings currently applied (sanitized).
    pub fn clouds(&self) -> CloudSettings {
        self.clouds
    }

    /// Cloud profile currently uploaded (empty profile = no clouds).
    pub fn cloud_profile(&self) -> &CloudProfile {
        &self.cloud_profile
    }

    /// Enables the water branch (`--no-water` disables it): `effects\water`
    /// materials are drawn with the water shader instead of the plain
    /// alpha-blend pipeline. Off by default (pixel-identical legacy path).
    pub fn set_water(&mut self, enabled: bool) {
        if self.water_enabled != enabled {
            self.water_enabled = enabled;
            if self.water_mode.is_high() {
                self.rebuild_gpu_slots();
            }
        }
    }

    /// `true` while the water shader branch is active.
    pub fn water_enabled(&self) -> bool {
        self.water_enabled
    }

    /// Request screen-space water reflections. Only the primary deferred
    /// HDR view in High mode can use the scene before transparent draws.
    pub fn set_water_ssr(&mut self, enabled: bool) {
        self.water_ssr = enabled;
    }

    /// Feed the moving actor's contact with the water plane. Old waves keep
    /// travelling after the actor stops. Time and distance gate new crests.
    pub fn set_water_contact(&mut self, position: Option<[f32; 3]>) {
        let now = self.anim_time;
        let [x, _, z, last] = self.water_contacts[0];
        if now < last {
            self.water_contacts.fill([0., 0., 0., -10.]);
        }
        let Some([px, py, pz]) = position else { return };
        if ![px, py, pz].into_iter().all(f32::is_finite) {
            return;
        }
        if now >= last && (now - last < 0.18
            || (now - last < 1.4 && (px - x).hypot(pz - z) < 0.22))
        {
            return;
        }
        self.water_contacts.rotate_right(1);
        self.water_contacts[0] = [px, py, pz, now];
    }

    fn water_ssr_requested(&self) -> bool {
        // The same opaque snapshot feeds transmission and reflection.
        (self.water_ssr || self.sky_clock.controls.water_refraction > 0.)
            && self.water_enabled
            && self.hdr
            && self.deferred
            && self.world.as_ref().is_some_and(|world| world.has_water)
    }

    fn water_rt_requested(&self) -> bool {
        self.water_ssr
            && self.sky_clock.controls.water_rt > 0.
            && self.water_ssr_requested()
            && self.ray_lighting.is_some()
            && self.world.as_ref().is_some_and(|world| world.rays.is_some())
    }

    fn water_rt_debug_requested(&self) -> bool {
        self.sky_clock.controls.water_rt_debug >= 0.5 && self.water_rt_requested()
    }

    fn water_ssr_for_view(&self, vi: usize) -> Option<&WaterSsrGpu> {
        if vi != PRIMARY_VIEW_INDEX {
            return None;
        }
        let ssr = self.water_high.as_ref()?.ssr.as_ref()?;
        if self
            .world_view_list(vi)
            .is_some_and(|list| list.water_indices().is_empty())
        {
            return None;
        }
        Some(ssr)
    }

    /// Water shader mode the render path actually uses (`--water xray|high`) —
    /// the effective mode, not the requested one (see [`Self::water_status`]).
    pub fn water_mode(&self) -> WaterMode {
        self.water_mode
    }

    /// Water mode requested by CLI / cvars / console (`--water`, `r_water_mode`).
    pub fn water_mode_requested(&self) -> WaterMode {
        self.water_mode_requested
    }

    /// Complete water mode status: requested, preparing and effective mode
    /// plus the reason of the last failed preparation (plan 68 §7 W1). Also
    /// publishes the snapshot to the console mirror of the calling thread.
    pub fn water_status(&self) -> WaterStatus {
        let status = self.water_status_snapshot();
        publish_water_status(status.clone());
        status
    }

    /// `true` when the frame boundary must (re)build the `high` set for the
    /// requested mode: an effective `high` set is stale / missing, or `high`
    /// is requested while not effective (pending first attempt, or a previous
    /// failure whose view / deferred / binding generation changed since).
    fn water_retry_pending(&self) -> bool {
        if !self.water_mode_requested.is_high() {
            return false;
        }
        if self.water_mode.is_high() {
            return self.water_high_needs_rebuild();
        }
        match (&self.water_high_error, &self.water_high_failed_gen) {
            (None, _) => true,
            (Some(_), Some(failed)) => !self.water_generation_matches(failed),
            (Some(_), None) => true,
        }
    }

    /// Snapshot of the water status without publishing it.
    fn water_status_snapshot(&self) -> WaterStatus {
        let preparing = if self.water_preparing.is_some() || self.water_retry_pending() {
            Some(WaterMode::High)
        } else {
            None
        };
        WaterStatus {
            requested: self.water_mode_requested,
            effective: self.water_mode,
            preparing,
            error: self.water_high_error.clone(),
        }
    }

    /// Publishes the current water status to the console mirror.
    fn publish_status(&self) {
        publish_water_status(self.water_status_snapshot());
    }

    /// `true` while the `high` water branch actually runs: water enabled,
    /// mode `high` and its GPU state allocated.
    pub fn water_high_active(&self) -> bool {
        self.water_enabled && self.water_mode.is_high() && self.water_high.is_some()
    }

    /// Sets the weather `water_intensity` (absorption scale of the `high`
    /// water; `1.0` = default, non-finite / negative values are clamped).
    pub fn set_water_intensity(&mut self, intensity: f32) {
        self.water_intensity = if intensity.is_finite() {
            intensity.clamp(0.05, 4.0)
        } else {
            1.0
        };
    }

    /// Weather `water_intensity` currently applied.
    pub fn water_intensity(&self) -> f32 {
        self.water_intensity
    }

    /// GPU bytes of the persistent `high` water targets (depth copies,
    /// forward depth, optional HDR snapshot), `0` in `xray` mode.
    pub fn water_high_bytes(&self) -> u64 {
        self.water_high.as_ref().map(|w| w.bytes()).unwrap_or(0)
    }

    /// Water generation the `high` set must match right now: per-view target
    /// sizes, deferred flag and the shared binding counter.
    fn water_generation(&self) -> WaterGeneration {
        WaterGeneration {
            sizes: self
                .view_targets
                .iter()
                .map(|t| (t.width.max(1), t.height.max(1)))
                .collect(),
            deferred: self.deferred,
            ssr: self.water_ssr_requested(),
            water_rt: self.water_rt_requested(),
            water_rt_debug: self.water_rt_debug_requested(),
            bindings: self.water_bindings_gen,
        }
    }

    /// `true` when `generation` matches the current view sizes / deferred flag
    /// / binding counter (allocation-free).
    fn water_generation_matches(&self, generation: &WaterGeneration) -> bool {
        generation.deferred == self.deferred
            && generation.ssr == self.water_ssr_requested()
            && generation.water_rt == self.water_rt_requested()
            && generation.water_rt_debug == self.water_rt_debug_requested()
            && generation.bindings == self.water_bindings_gen
            && generation.sizes.len() == self.view_targets.len()
            && generation
                .sizes
                .iter()
                .zip(self.view_targets.iter())
                .all(|(&(w, h), t)| (w, h) == (t.width.max(1), t.height.max(1)))
    }

    /// `true` while the effective `high` set is missing or built for a stale
    /// generation (view resized, deferred toggled, sky / normal re-bound).
    /// Allocation-free: compared per frame at the frame boundary.
    fn water_high_needs_rebuild(&self) -> bool {
        if !self.water_mode.is_high() {
            return false;
        }
        match self.water_high.as_ref() {
            Some(wh) => !self.water_generation_matches(&wh.generation),
            None => true,
        }
    }

    /// GPU bytes of the persistent targets a `high` set of `generation` needs
    /// (linear depth copies, forward-mode depth and optional HDR target).
    fn water_high_need_bytes(generation: &WaterGeneration) -> u64 {
        let mut total = 0u64;
        for (vi, &(w, h)) in generation.sizes.iter().enumerate() {
            let px = w.max(1) as u64 * h.max(1) as u64;
            total += px * 4;
            if generation.ssr && vi == PRIMARY_VIEW_INDEX {
                total += px * 8;
            }
            if !generation.deferred {
                total += px * 4;
            }
        }
        total
    }

    /// `true` when the device reports a memory budget that can hold the
    /// already allocated bytes plus `need` more (`true` without a budget).
    fn water_budget_allows(&self, need: u64) -> bool {
        match self.device.allocator_report() {
            Some(report) => match report.budget_bytes {
                Some(budget) => report.allocated_bytes.saturating_add(need) <= budget,
                None => true,
            },
            None => true,
        }
    }

    /// Drops the effective `high` set for real and returns to the cheap `xray`
    /// configuration (memory-pressure path before rebuilding `high`).
    fn drop_water_high_now(&mut self) {
        let had = self.water_high.take().is_some();
        self.water_mode = WaterMode::Xray;
        self.water_preparing = None;
        if had {
            self.rebuild_gpu_slots();
        }
        self.publish_status();
    }

    /// Records a failed `high` preparation: restores the working `xray`
    /// configuration (the old set is retired, never half-installed) and keeps
    /// the reason (plan 68 §7 W1).
    fn water_high_fail(&mut self, generation: &WaterGeneration, reason: String) {
        self.water_preparing = None;
        if let Some(old) = self.water_high.take() {
            self.retire_water_high(old);
        }
        let was_high = self.water_mode.is_high();
        self.water_mode = WaterMode::Xray;
        self.water_high_error = Some(reason.clone());
        self.water_high_failed_gen = Some(generation.clone());
        if was_high {
            self.rebuild_gpu_slots();
        }
        log::warn!("renderer: water mode high failed, keeping xray: {reason}");
        self.publish_status();
    }

    /// Installs a completely built `high` set at the frame boundary and
    /// retires the replaced one (released only after a later frame boundary).
    fn install_water_high(&mut self, set: WaterHighGpu) {
        let bytes = set.bytes();
        let views = set.generation.sizes.len();
        if set.ssr.as_ref().is_some_and(|ssr| ssr.ray.is_some()) {
            log::info!("renderer: water RT fallback ready (shared lighting TLAS)");
        }
        if let Some(old) = self.water_high.replace(set) {
            self.retire_water_high(old);
        }
        self.water_mode = WaterMode::High;
        self.water_preparing = None;
        self.water_high_error = None;
        self.water_high_failed_gen = None;
        self.rebuild_gpu_slots();
        log::info!(
            "renderer: water mode high (GWE water v2: {} views, {:.2} MB targets, SSR {})",
            views,
            bytes as f64 / (1024.0 * 1024.0),
            self.water_high.as_ref().is_some_and(|water| water.ssr.is_some())
        );
        self.publish_status();
    }

    fn retire_water_high(&mut self, old: WaterHighGpu) {
        if old.submitted_once {
            let marker = WaterRetirement {
                frame: self.frame_index,
                done: self.device.submitted_work_done(),
            };
            self.water_high_retired.push((marker, old));
        }
    }

    /// Poll only while a replaced set is actually pending.
    fn release_retired_water_high(&mut self) {
        if self.water_high_retired.is_empty() {
            return;
        }
        self.device.poll(false);
        let now = self.frame_index;
        self.water_high_retired.retain(|(marker, _)| !marker.ready(now));
    }

    fn build_water_pipelines(
        &self,
        group_two: Option<&BindGroupLayout>,
        ray: bool,
    ) -> Result<WaterPipelines, RhiError> {
        let ssr = group_two.is_some();
        let device = self.device.clone();
        let vars = if ssr { crate::water::VARS_WATER_SSR } else { VARS_NONE };
        let scene_color_format = if self.hdr {
            Format::Rgba16Float
        } else {
            OFFSCREEN_COLOR_FORMAT
        };
        // --- shaders -------------------------------------------------------
        let water_shader = device.create_shader(&ShaderDesc {
            label: "water_high.wgsl".to_string(),
            // As in lighting_variant, use native WGSL for ray queries.
            source: if ray {
                // Keep source classification out of the hot shader: even
                // a uniform branch here increases register pressure.
                let variant = if self.water_rt_debug_requested() {
                    crate::water::VARS_WATER_RT_DEBUG
                } else {
                    crate::water::VARS_WATER_RT
                };
                let src = crate::shader_files::active_resolver()
                    .load("water_high.wgsl", self.hdr, variant)
                    .map_err(RhiError::Backend)?;
                rhi::ShaderSource::Wgsl(src)
            } else {
                shader_source(device.as_ref(), "water_high.wgsl", self.hdr, vars)?
            },
        })?;
        let depth_shader = device.create_shader(&ShaderDesc {
            label: "water_depth_copy.wgsl".to_string(),
            source: shader_source(device.as_ref(), "water_depth_copy.wgsl", false, vars)?,
        })?;
        // --- group 3 layout (shared sky and normal bindings + depth) ----------------
        let mut surface = BindGroupLayoutDesc {
            label: "water-high-layout".to_string(),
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
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::SamplerFiltering,
                },
                BindGroupLayoutEntry {
                    binding: 5,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::Texture2DUnfilterable,
                },
                BindGroupLayoutEntry {
                    binding: 8,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 12,
                    visibility: ShaderStages::VERTEX_FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
            ],
        };
        // --- depth copy group layout (uniform + scene depth) ---------------
        let mut copy = BindGroupLayoutDesc {
            label: "water-depth-copy-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
            ],
        };
        let mut targets = vec![ColorTargetState {
            format: Format::R32Float,
            blend: BlendMode::Replace,
        }];
        if ssr {
            let texture = |binding| BindGroupLayoutEntry {
                binding,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture2D,
            };
            surface.entries.extend([texture(6), texture(7)]);
            if ray {
                // Leave group 2 intact for the lighting TLAS and energy buffer.
                for (binding, ty) in [(9, BindingType::UniformBuffer),
                    (10, BindingType::Texture2D), (11, BindingType::SamplerFiltering)]
                {
                    surface.entries.push(BindGroupLayoutEntry {
                        binding, ty, visibility: ShaderStages::FRAGMENT,
                    });
                }
            }
            copy.entries.push(texture(2));
            targets.push(ColorTargetState {
                format: Format::Rgba16Float,
                blend: BlendMode::Replace,
            });
        }
        let layout = device.create_bind_group_layout(&surface)?;
        let depth_copy_layout = device.create_bind_group_layout(&copy)?;
        // --- water surface pipeline (same vertex layout as the xray one) ---
        let pipeline = device.create_pipeline(&PipelineDesc {
            label: "water-high-pipeline".to_string(),
            layout: vec![
                self.world_layout.clone(),
                self.world_texture_layout.clone(),
                group_two.unwrap_or(&self.shadow_sample_layout).clone(),
                layout.clone(),
            ],
            vertex: VertexState {
                shader: water_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: water_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: vec![ColorTargetState {
                    format: scene_color_format,
                    blend: BlendMode::AlphaBlend,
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
                depth_compare: CompareFunction::Less,
            }),
        })?;
        // --- depth copy pipeline (`Depth32Float` -> `R32Float` linear depth) -
        let depth_copy_pipeline = device.create_pipeline(&PipelineDesc {
            label: "water-depth-copy-pipeline".to_string(),
            layout: vec![depth_copy_layout.clone()],
            vertex: VertexState {
                shader: depth_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: Vec::new(),
            },
            fragment: Some(FragmentState {
                shader: depth_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets,
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: None,
        })?;
        Ok(WaterPipelines { pipeline, depth_copy_pipeline, layout, depth_copy_layout })
    }

    /// Reuse the primary depth uniform and depth copy. Lighting and Sky
    /// write the HDR texture. WaterDepth copies it to the view's colour
    /// target so Transparent can sample the untouched opaque scene.
    fn build_water_ssr(
        &self,
        depth: &BindGroupDesc,
        surface: &BindGroupDesc,
    ) -> Result<WaterSsrGpu, RhiError> {
        let target = &self.view_targets[PRIMARY_VIEW_INDEX];
        let need = u64::from(target.width) * u64::from(target.height) * 8;
        if !self.water_budget_allows(need) {
            return Err(RhiError::Backend("water SSR exceeds the GPU memory budget".into()));
        }
        // The extra weather atlas would put the SSR pipeline above the
        // portable limit of 16 sampled textures if it inherited the whole
        // shadow group. SSR only reads the primary cloud deck in group 2.
        let entry = |binding, ty| BindGroupLayoutEntry {
            binding,
            visibility: ShaderStages::FRAGMENT,
            ty,
        };
        let layout = self.device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "water-ssr-clouds".into(),
            entries: vec![
                entry(5, BindingType::UniformBuffer),
                entry(6, BindingType::Texture2D),
                entry(7, BindingType::SamplerFiltering),
            ],
        })?;
        let pipelines = self.build_water_pipelines(Some(&layout), false)?;
        let cloud_desc = BindGroupDesc {
            label: "water-ssr-clouds".into(),
            layout,
            entries: vec![
                BindGroupEntry {
                    binding: 5,
                    resource: BindingResource::UniformBuffer {
                        buffer: self.clouds_gpu.uniforms[PRIMARY_VIEW_INDEX].clone(),
                        offset: 0,
                        size: CLOUD_UNIFORM_BYTES,
                    },
                },
                BindGroupEntry {
                    binding: 6,
                    resource: BindingResource::Texture(self.clouds_gpu.noise.clone()),
                },
                BindGroupEntry {
                    binding: 7,
                    resource: BindingResource::Sampler(self.world_sampler.clone()),
                },
            ],
        };
        let clouds = self.device.create_bind_group(&cloud_desc)?;
        let opaque = self.device.create_texture(&TextureDesc::new(
            "water-ssr-opaque",
            target.width,
            target.height,
            Format::Rgba16Float,
            TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING,
        ))?;
        let texture = |binding, tex: &TextureResource| BindGroupEntry {
            binding,
            resource: BindingResource::Texture(tex.clone()),
        };
        let mut copy = depth.clone();
        copy.layout = pipelines.depth_copy_layout.clone();
        copy.label = "water-ssr-copy".into();
        copy.entries.push(texture(2, &opaque));
        let mut water = surface.clone();
        water.layout = pipelines.layout.clone();
        water.label = "water-ssr-surface".into();
        water.entries.extend([
            texture(6, &opaque),
            texture(7, &self.gbuffer[PRIMARY_VIEW_INDEX].g1),
        ]);
        let build_ray = |layout: &BindGroupLayout| -> Result<WaterRayGpu, RhiError> {
            let rt = self.build_water_pipelines(Some(layout), true)?;
            let mut desc = water.clone();
            desc.label = "water-rt-surface".into();
            desc.layout = rt.layout;
            desc.entries.extend(cloud_desc.entries.into_iter().map(|mut entry| {
                entry.binding += 4;
                entry
            }));
            Ok(WaterRayGpu {
                pipeline: rt.pipeline,
                group: self.device.create_bind_group(&desc)?,
            })
        };
        let ray = if self.water_rt_requested() {
            self.world.as_ref().and_then(|w| w.rays.as_ref()).and_then(|(layout, _, _)| {
                build_ray(layout).map_err(|e| log::warn!("water RT unavailable, keeping SSR: {e}")).ok()
            })
        } else { None };
        Ok(WaterSsrGpu {
            ray,
            clouds,
            opaque,
            pipelines,
            depth_group: self.device.create_bind_group(&copy)?,
            water_group: self.device.create_bind_group(&water)?,
        })
    }

    /// Stage a complete High set for atomic installation at the frame boundary.
    fn build_water_high(&self, generation: &WaterGeneration) -> Result<WaterHighGpu, RhiError> {
        let device = self.device.clone();
        let WaterPipelines { pipeline, depth_copy_pipeline, layout, depth_copy_layout } =
            self.build_water_pipelines(None, false)?;
        let mut ssr_inputs = None;
        let views = generation.sizes.len();
        let mut depth_copies = Vec::with_capacity(views);
        let mut depth_copy_uniforms = Vec::with_capacity(views);
        let mut depth_copy_bind_groups = Vec::with_capacity(views);
        let mut water_bind_groups = Vec::with_capacity(views);
        let mut forward_depths = Vec::with_capacity(views);
        let usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING;
        let sky_tex = self
            .sky_gpu
            .atlas()
            .cloned()
            .unwrap_or_else(|| self.water_fallback.clone());
        let normal_tex = self
            .water_normal_tex
            .clone()
            .unwrap_or_else(|| self.water_normal_fallback.clone());
        for (vi, &(w, h)) in generation.sizes.iter().enumerate() {
            let w = w.max(1);
            let h = h.max(1);
            let copy = device.create_texture(&TextureDesc::new(
                &format!("water-depth-copy-v{vi}"),
                w,
                h,
                Format::R32Float,
                usage,
            ))?;
            let uniform = device.create_buffer(&BufferDesc::new(
                &format!("water-depth-uniform-v{vi}"),
                WATER_DEPTH_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&uniform, 0, &[0u8; WATER_DEPTH_UNIFORM_BYTES as usize]);
            // Forward mode needs a persistent, sampleable scene depth target:
            // the transient Scene depth is render-attachment only.
            let forward = if generation.deferred {
                None
            } else {
                let depth = device.create_texture(&TextureDesc::new(
                    &format!("water-forward-depth-v{vi}"),
                    w,
                    h,
                    DEPTH_FORMAT,
                    usage,
                ))?;
                Some(depth)
            };
            // Scene depth the copy pass samples: the G-buffer depth in
            // deferred mode, the fresh forward depth target otherwise.
            let scene_depth = if generation.deferred {
                match self.gbuffer.get(vi) {
                    Some(gb) => gb.depth.clone(),
                    None => {
                        return Err(RhiError::Backend(format!(
                            "water high: scene depth view of view {vi} is missing"
                        )))
                    }
                }
            } else {
                match forward.as_ref() {
                    Some(depth) => depth.clone(),
                    None => {
                        return Err(RhiError::Backend(format!(
                            "water high: forward depth target of view {vi} is missing"
                        )))
                    }
                }
            };
            let depth_desc = BindGroupDesc {
                label: format!("water-depth-bg-{vi}"),
                layout: depth_copy_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: WATER_DEPTH_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(scene_depth),
                    },
                ],
            };
            let water_desc = BindGroupDesc {
                label: format!("water-high-bg-{vi}"),
                layout: layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 12,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.ice_uniform.clone(),
                            offset: 0,
                            size: ICE_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.water_uniform.clone(),
                            offset: 0,
                            size: WATER_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(sky_tex.clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Sampler(self.world_lmap_sampler.clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Texture(normal_tex.clone()),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Sampler(self.world_sampler.clone()),
                    },
                    BindGroupEntry {
                        binding: 5,
                        resource: BindingResource::Texture(copy.clone()),
                    },
                    BindGroupEntry {
                        binding: 8,
                        resource: BindingResource::Texture(
                            self.sky_gpu.event.next.as_ref().unwrap_or(&sky_tex).clone(),
                        ),
                    },
                ],
            };
            let depth_bg = device.create_bind_group(&depth_desc)?;
            let water_bg = device.create_bind_group(&water_desc)?;
            if generation.ssr && vi == PRIMARY_VIEW_INDEX {
                ssr_inputs = Some((depth_desc, water_desc));
            }
            depth_copies.push(copy);
            depth_copy_uniforms.push(uniform);
            depth_copy_bind_groups.push(depth_bg);
            water_bind_groups.push(water_bg);
            forward_depths.push(forward);
        }
        // Allocate last so optional HDR storage never crowds out another
        // view's depth target. Retry failures only on a new generation.
        let ssr = ssr_inputs.and_then(|(depth, surface)| {
            self.build_water_ssr(&depth, &surface)
                .map_err(|err| log::warn!("water SSR unavailable, using sky reflection: {err}"))
                .ok()
        });
        Ok(WaterHighGpu {
            submitted_once: false,
            ssr,
            pipeline,
            depth_copy_pipeline,
            depth_copy_uniforms,
            depth_copy_bind_groups,
            water_bind_groups,
            depth_copies,
            forward_depths,
            generation: generation.clone(),
        })
    }

    /// Attempts to build and install the `high` set for the current
    /// generation. On a recoverable failure the effective mode stays / falls
    /// back to `xray` with the reason recorded; a half-built set is never
    /// installed and the previous working set is retired, not mutated.
    fn prepare_water_high(&mut self) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/set_water_mode");
        self.water_preparing = Some(WaterMode::High);
        self.publish_status();
        for attempt in 0..2 {
            let generation = self.water_generation();
            let need = Self::water_high_need_bytes(&generation);
            // Weak GPU: the old `high` set and the new one may not fit
            // together. Switch to the cheap `xray` configuration first (drop
            // the old set for real), then try to build `high` alone.
            if self.water_high.is_some() && !self.water_budget_allows(need) {
                log::info!(
                    "renderer: water high: memory budget is tight for two sets, dropping high before rebuild"
                );
                self.drop_water_high_now();
            }
            let built = match self.build_water_high(&generation) {
                Ok(set) => set,
                Err(e) => {
                    self.water_high_fail(&generation, e.to_string());
                    return Err(e);
                }
            };
            // The generation must still be current at the commit: a size /
            // deferred / binding change while the temporary set was assembled
            // discards it and rebuilds for the new generation.
            if !self.water_generation_matches(&generation) {
                drop(built);
                if attempt == 0 {
                    continue;
                }
                // Still changing every attempt: stay in the preparing state
                // and retry at the next frame boundary instead of committing
                // a stale set.
                self.water_preparing = Some(WaterMode::High);
                self.publish_status();
                return Ok(());
            }
            self.install_water_high(built);
            return Ok(());
        }
        Ok(())
    }

    /// Frame-boundary step (plan 68 §7 W1): releases retired sets, then
    /// commits / rebuilds / retries the `high` water set for the current
    /// generation. A recoverable build failure falls back to the working
    /// `xray` configuration with the reason recorded — the frame still
    /// renders.
    fn water_frame_boundary(&mut self) {
        self.release_retired_water_high();
        if self.water_retry_pending() {
            let _ = self.prepare_water_high();
        }
        if self.water_high_active() && self.sky_clock.controls.water_displacement > 0. {
            if let Some(world) = &mut self.world {
                world.water_mesh.prepare(&*self.device);
            }
        }
    }

    /// Selects the water shader (`--water xray|high`).
    ///
    /// `Xray` (default) keeps the Wave 20B X-Ray port untouched. `High`
    /// builds the complete GWE water v2 set (shaders, pipelines, per-view
    /// `R32Float` linear scene-depth copies, forward-mode scene depth targets
    /// and every bind group) in a temporary object and installs it at the
    /// frame boundary; switching back to `Xray` retires the set and restores
    /// the old path pixel for pixel. A failed preparation leaves the working
    /// `xray` configuration effective, records the reason
    /// ([`Renderer::water_status`]) and is retried by the next call with the
    /// same request or when the view generation changes.
    pub fn set_water_mode(&mut self, mode: WaterMode) -> Result<(), RhiError> {
        self.water_mode_requested = mode;
        if !mode.is_high() {
            let was_high = self.water_mode.is_high() || self.water_high.is_some();
            self.water_preparing = None;
            self.water_high_error = None;
            self.water_high_failed_gen = None;
            if let Some(old) = self.water_high.take() {
                self.retire_water_high(old);
            }
            self.water_mode = WaterMode::Xray;
            if was_high {
                self.rebuild_gpu_slots();
                log::info!("renderer: water mode xray (Wave 20B water_soft port)");
            }
            self.publish_status();
            return Ok(());
        }
        // `high` already effective and current: idempotent no-op. A repeated
        // request after a failure (or for a stale generation) retries below.
        if self.water_mode.is_high()
            && self.water_high.is_some()
            && self.water_high_error.is_none()
            && !self.water_high_needs_rebuild()
        {
            self.water_preparing = None;
            self.publish_status();
            return Ok(());
        }
        self.prepare_water_high()
    }

    /// Sets the `water_normal` map of the water shader (`None` = flat).
    pub fn set_water_normal(&mut self, texture: Option<&WorldTexture>) -> Result<(), RhiError> {
        let tex = match texture {
            Some(t) if t.is_valid() => {
                Some(upload_world_texture(&*self.device, "water-normal", t)?)
            }
            _ => None,
        };
        self.water_normal_tex = tex;
        self.rebuild_water_bind_group()
    }

    /// Rebuilds the water group bind group from the current sky atlas /
    /// `water_normal` map (1x1 white fallbacks when unset).
    fn rebuild_water_bind_group(&mut self) -> Result<(), RhiError> {
        let sky_tex = self
            .sky_gpu
            .atlas()
            .cloned()
            .unwrap_or_else(|| self.water_fallback.clone());
        let normal_tex = self
            .water_normal_tex
            .clone()
            .unwrap_or_else(|| self.water_normal_fallback.clone());
        self.water_bind_group = make_water_bind_group(
            &*self.device,
            &self.water_layout,
            &self.water_uniform,
            &self.ice_uniform,
            &self.world_lmap_sampler,
            &self.world_sampler,
            &sky_tex,
            &normal_tex,
            self.sky_gpu.event.next.as_ref().unwrap_or(&sky_tex),
        )?;
        // The `high` water group shares the sky atlas / normal map: bump the
        // binding generation so a complete set is rebuilt (temporary object,
        // frame-boundary swap) before the next frame.
        self.water_bindings_gen = self.water_bindings_gen.wrapping_add(1);
        self.publish_status();
        Ok(())
    }

    /// Sets the rain layer parameters (`rain_density`, `rain_color`, wind).
    /// With `enabled == false` or `density <= 0` no rain vertices are built
    /// and the frame stays identical to a dry weather.
    pub fn set_rain(&mut self, settings: RainSettings) {
        if self.rain != settings
            && (self.sky_clock.controls.rain_dynamic_cover > 0. || self.snowfall.fraction > 0.)
        {
            self.env_visual_dirty = true;
        }
        self.rain = settings;
    }

    /// Sets the snow share of the current precipitation and the fraction of
    /// its particle budget to draw. Water splashes depend only on the phase.
    pub fn set_snowfall(&mut self, fraction: f32, particles: f32) {
        let fraction = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
        let particles = if particles.is_finite() { particles.clamp(0.0, 1.0) } else { 0.0 };
        if self.snowfall.fraction != fraction {
            self.env_visual_dirty = true;
        }
        self.snowfall = Snowfall { fraction, particles };
    }

    /// Sets the density of seasonal windblown leaves in outdoor views.
    pub fn set_autumn_leaves(&mut self, density: f32) {
        self.autumn_leaves = if density.is_finite() { density.clamp(0.0, 1.0) } else { 0.0 };
    }

    /// Loads the leaf sprite, replacing the procedural silhouette.
    pub fn set_autumn_leaf_texture(&mut self, texture: &WorldTexture) -> Result<(), RhiError> {
        if texture.is_valid() {
            let texture = upload_world_texture(&*self.device, "autumn-leaf", texture)?;
            self.rebuild_rain_bind_groups(self.rain_gpu.texture.clone(), texture)?;
        }
        Ok(())
    }

    /// Replace all moving rain blockers with current world-space collider
    /// centers, half extents and rotations, independently of hardware RT.
    pub fn set_rain_colliders(&mut self, boxes: impl Iterator<Item = (Vec3, Vec3, glam::Quat)>) {
        if let Some(world) = &mut self.world {
            world.dynamic_cover.replace(self.views[0].camera.position, boxes);
            if self.sky_clock.controls.rain_dynamic_cover > 0. {
                self.env_visual_dirty = true;
            }
        }
    }

    /// Rain parameters currently applied.
    pub fn rain(&self) -> RainSettings {
        self.rain
    }

    /// Sets the rain streak texture (`fx\fx_rain`); `None` (or an invalid
    /// texture) restores the built-in procedural streak fallback, rebuilding
    /// the per-view bind groups like [`Renderer::set_water_normal`].
    pub fn set_rain_texture(&mut self, texture: Option<&WorldTexture>) -> Result<(), RhiError> {
        let (tex, custom) = match texture {
            Some(t) if t.is_valid() => (
                upload_world_texture(&*self.device, "rain-streak", t)?,
                true,
            ),
            _ => (self.rain_gpu.fallback.clone(), false),
        };
        self.rebuild_rain_bind_groups(tex, self.rain_gpu.leaf_texture.clone())?;
        self.rain_gpu.custom_texture = custom;
        Ok(())
    }

    /// `true` while the rain layer draws the built-in procedural streak
    /// texture (no `fx_rain` bound, or `set_rain_texture(None)` restored it).
    pub fn rain_texture_is_fallback(&self) -> bool {
        !self.rain_gpu.custom_texture
    }

    /// Rebinds the rain streak texture on the per-view rain bind groups.
    fn rebuild_rain_bind_groups(&mut self, tex: TextureResource, leaf: TextureResource) -> Result<(), RhiError> {
        let mut bind_groups = Vec::with_capacity(self.rain_gpu.uniforms.len());
        for (vi, uniform) in self.rain_gpu.uniforms.iter().enumerate() {
            let bg = self.device.create_bind_group(&BindGroupDesc {
                label: format!("rain-bg-{vi}"),
                layout: self.rain_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: uniform.clone(),
                            offset: 0,
                            size: RAIN_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(tex.clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Sampler(self.world_lmap_sampler.clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Texture(leaf.clone()),
                    },
                ],
            })?;
            bind_groups.push(bg);
        }
        self.rain_gpu.bind_groups = bind_groups;
        self.rain_gpu.texture = tex;
        self.rain_gpu.leaf_texture = leaf;
        Ok(())
    }

    /// Number of rain and snow quads uploaded for the current frame.
    pub fn rain_quads(&self) -> u32 {
        self.rain_gpu.quads
    }

    /// Applies the weather visual v2 settings (plan 38 §2): height fog, wet
    /// surfaces, the second rain layer and wind gusts. Values are clamped by
    /// [`WeatherVisualSettings::sanitized`]; the default is fully disabled
    /// (the frame stays bit-identical to a renderer without the system).
    pub fn set_weather_visual(&mut self, settings: WeatherVisualSettings) {
        self.weather_visual = settings.sanitized();
        self.env_visual_dirty = true;
    }

    /// Multiplier for the simulation's drying clock, never for rain buildup.
    pub fn surface_drying_rate(&self) -> f32 {
        let k = self.sky_clock.controls.wet_drying;
        if self.underground || k <= 0. { return 1.; }
        let sky = self.sky_for_background().sanitized();
        let sun = sky.sun_dir[1].clamp(0., 1.) * sky.sun_intensity.clamp(0., 1.);
        let wind = (self.rain.wind_velocity.max(0.) / 20.).min(1.);
        1. + k.min(1.) * (2. * sun + wind)
    }

    /// Advances the outdoor puddle level independently of the surface film.
    pub fn advance_rain_puddles(&mut self, rain: Option<f32>, dt: f32) -> f32 {
        let controls = self.sky_clock.controls;
        let level = match rain {
            Some(target) if !self.underground && controls.wet_patches > 0.0 => {
                let previous = self.puddle_level.unwrap_or(0.0);
                let next = if target >= previous {
                    crate::weather_visual::step_puddle_level(previous, target, dt, controls.puddle_fill_time)
                } else {
                    crate::weather_visual::step_puddle_level(
                        previous, target, dt * self.surface_drying_rate(), controls.puddle_evaporation_time,
                    )
                };
                Some(next)
            }
            _ => None,
        };
        if self.puddle_level != level {
            self.puddle_level = level;
            self.env_visual_dirty = true;
        }
        level.unwrap_or(0.0)
    }

    /// Weather visual v2 settings currently applied (sanitized).
    pub fn weather_visual(&self) -> WeatherVisualSettings {
        self.weather_visual
    }

    /// Replace the current level's point lights. An empty slice disables local lighting.
    pub fn set_indoor_lamps(&mut self, lamps: &[[f32; 8]]) {
        let count = lamps.len().min(crate::weather_visual::MAX_INDOOR_LAMPS);
        if let Some(history) = &mut self.ray_history {
            if self.indoor_lamps.as_slice() != &lamps[..count] {
                history.reset();
            }
        }
        self.indoor_lamps.clear();
        self.indoor_lamps.extend_from_slice(&lamps[..count]);
        self.env_visual_dirty = true;
    }

    /// Writes weather and local lighting together so per-view updates preserve both.
    pub fn set_underground(&mut self, enabled: bool) {
        self.underground = enabled;
        if !enabled {
            self.indoor_lamps.clear();
        }
        self.env_visual_dirty = true;
    }

    pub fn flashlight(&self) -> bool {
        self.flashlight
    }

    pub fn set_flashlight(&mut self, enabled: bool) {
        self.flashlight = enabled;
        self.env_visual_dirty = true;
    }

    fn background(&self) -> [f64; 4] {
        if self.underground { [0., 0., 0., 1.] } else { CLEAR_BG }
    }

    fn write_env_uniform(&mut self, env: Environment) {
        let (lit, baked_dim) = self.celestial_light(env);
        let mut packed = pack_env_uniform(&lit, &self.tonemap, &self.weather_visual, self.anim_time);
        packed[45] = baked_dim;
        let controls = self.sky_clock.controls;
        let surface = crate::weather_visual::ATMOSPHERE_START - 4;
        if !self.underground {
            packed[surface] = controls.terrain_stochastic.clamp(0., 1.);
            packed[surface + 1] = controls.terrain_relief.clamp(0., 1.);
            let gain = controls.wet_patches.clamp(0., 1.);
            packed[surface + 2] = match self.puddle_level {
                // Values above one carry gain and water level as unorm8, preserving the uniform layout.
                Some(level) if gain > 0.0 => 2.0 + (gain * 255.0).round() * 256.0 + (level * 255.0).round(),
                _ => gain,
            };
            if self.rain.enabled && self.rain.density > 0. {
                packed[surface + 3] = controls.rain_splashes.clamp(0., 1.) * self.rain.density.min(1.)
                    * self.snowfall.liquid_fraction();
                if controls.rain_slant > 0. && self.rain.wind_direction.is_finite() {
                    let wind = (self.rain.wind_velocity / 20.).clamp(0., 1.);
                    let slope = (10f32.to_radians() * wind).tan() * controls.rain_slant.min(1.);
                    let (z, x) = self.rain.wind_direction.to_radians().sin_cos();
                    packed[19] = slope * x;
                    packed[27] = slope * z;
                }
            }
        }
        if !self.underground && controls.rain_dynamic_cover > 0. {
            if let Some(world) = &self.world {
                let upwind = Vec3::new(-packed[19], 1., -packed[27]);
                world.dynamic_cover.pack(
                    &mut packed[crate::weather_visual::DYNAMIC_COVER_START..],
                    upwind,
                    controls.rain_dynamic_cover,
                );
            }
        }
        if !self.underground {
            let slot = crate::weather_visual::DYNAMIC_COVER_START + 2;
            packed[slot..slot + 2].copy_from_slice(&self.snow_cover);
            if self.snow_visible { packed[slot + 1] += 262144.; }
        }
        if !self.underground && self.clear_weather_sky() && controls.sky_lut > 0. {
            let sky = self.sky_for_background().sanitized();
            let sun = Vec3::from_array(sky.sun_dir).normalize_or_zero();
            let elevation = if sun == Vec3::ZERO { packed[1] } else { sun.y };
            packed[46] = controls.sky_lut.min(1.);
            packed[47] = controls.sky_multiscatter.max(0.).min(1.);
            packed[crate::weather_visual::ATMOSPHERE_START..crate::weather_visual::DYNAMIC_COVER_START]
                .copy_from_slice(self.sky_lut.get(elevation, sky.haze * controls.haze));
        }
        if !self.underground && (controls.aerial_perspective > 0. || controls.fog_volume > 0.) {
            crate::atmosphere::pack_mist(
                &mut packed,
                controls.aerial_perspective,
                controls.fog_volume,
                self.sky_for_background().sanitized().horizon_color,
            );
        }
        if !self.underground {
            // The fourth sky LUT alpha lane is free after the three mist colour lanes.
            packed[crate::weather_visual::ATMOSPHERE_START + 15] = self.leaf_litter;
        }
        // Mask every weather update, including interpolated cycles and flashes.
        if self.underground {
            packed[3..11].fill(0.0);
            packed[12..36].fill(0.0);
            packed[43] = 1.0;
        }
        if self.flashlight {
            let camera = &self.views[0].camera;
            packed[36..39].copy_from_slice(&camera.position.to_array());
            packed[39] = 1.0;
            let dir = (camera.target - camera.position).normalize_or_zero();
            packed[40..43].copy_from_slice(&dir.to_array());
        }
        packed[44] = self.indoor_lamps.len() as f32;
        for (dst, lamp) in packed[48..].chunks_exact_mut(8).zip(&self.indoor_lamps) {
            dst.copy_from_slice(lamp);
        }
        let mut scratch = [0u8; ENV_UNIFORM_BYTES as usize];
        write_uniform_f32(&*self.device, &self.env_buffer, &packed, &mut scratch);
    }

    /// Sets the animation clock in seconds (`set_time`): cloud scroll, water
    /// scroll and the rain fall phase. `0.0` (the default) keeps everything
    /// static, so frames without a clock stay reproducible.
    pub fn set_time(&mut self, seconds: f32) {
        self.anim_time = if seconds.is_finite() && seconds >= 0.0 {
            seconds
        } else {
            0.0
        };
    }

    /// Animation clock in seconds currently applied.
    pub fn time(&self) -> f32 {
        self.anim_time
    }

    /// Applies the weather-effects v2 settings (`--weather-fx low|high`,
    /// `r_lightning`, `r_flares`, the weather `bolt_period` / `bolt_duration`
    /// / `flares` keys, `thunderbolt.ltx` / `flares.ltx`). `low` (the default
    /// [`WeatherFxSettings::default`]) builds no geometry and costs nothing.
    pub fn set_weather_fx(&mut self, settings: WeatherFxSettings) {
        self.fx = settings;
    }

    /// Weather-effects settings currently applied.
    pub fn weather_fx(&self) -> WeatherFxSettings {
        self.fx.clone()
    }

    /// Lightning flash intensity of the last prepared frame (`0..=1`).
    pub fn flash_intensity(&self) -> f32 {
        self.fx_flash_intensity
    }

    /// Number of weather-effect quads built for the last prepared frame (the
    /// maximum over the views; `0` = no FX draw call).
    pub fn fx_quads(&self) -> u32 {
        self.fx_gpu.view_quads.iter().copied().max().unwrap_or(0)
    }

    /// Applies the bullet visual FX settings (`bullet_fx.rs`): master switch,
    /// width / lifetime / size scales and per-pool caps (sanitized). The
    /// default settings with empty pools build nothing and record no draw
    /// call — a frame stays bit-identical to one without the system.
    pub fn set_bullet_fx_settings(&mut self, settings: BulletFxSettings) {
        self.bullet_fx.set_settings(settings);
    }

    /// Bullet visual FX settings currently applied (sanitized).
    pub fn bullet_fx_settings(&self) -> BulletFxSettings {
        self.bullet_fx.settings()
    }

    /// Spawns one tracer (start -> end segment, speed, width, lifetime,
    /// colour, optional trail / max range). Returns `false` when the input is
    /// rejected (non-finite position, invalid life, degenerate segment,
    /// disabled settings or zero cap). Full pool drops the oldest tracer.
    /// Traces are visible once the head moved past the muzzle (advance with
    /// [`Renderer::advance_bullet_fx`]) and expire at `age >= life`.
    pub fn push_tracer(&mut self, tracer: Tracer) -> bool {
        self.bullet_fx.push_tracer(tracer)
    }

    /// Spawns one muzzle flash billboard (position, barrel direction, size,
    /// lifetime, colour). Returns `false` when rejected (non-finite position,
    /// invalid life, disabled settings or zero cap).
    pub fn push_muzzle_flash(&mut self, flash: MuzzleFlash) -> bool {
        self.bullet_fx.push_muzzle_flash(flash)
    }

    /// Spawns one bullet impact billboard (hit position, surface normal,
    /// surface tint, dust / sparks variant). Returns `false` when rejected.
    pub fn push_bullet_impact(&mut self, impact: ImpactFx) -> bool {
        self.bullet_fx.push_impact(impact)
    }

    /// Advances the bullet FX ages by `dt` seconds, including the smoke
    /// after a flash. Non-finite / non-positive `dt` is ignored. Call
    /// once per frame with the simulation step before [`Renderer::frame`].
    pub fn advance_bullet_fx(&mut self, dt: f32) {
        self.bullet_fx.advance(dt);
    }

    /// Drops every live tracer / muzzle flash / impact and resets the
    /// deterministic seed counter (pool capacities are kept).
    pub fn clear_bullet_fx(&mut self) {
        self.bullet_fx.clear();
    }

    /// `(tracers, flashes, impacts)` live item counts of the bullet FX pools.
    pub fn bullet_fx_counts(&self) -> (usize, usize, usize) {
        self.bullet_fx.counts()
    }

    /// Bullet FX quads built for the last prepared frame (maximum over the
    /// views; `0` = no draw call).
    pub fn bullet_fx_quads(&self) -> u32 {
        self.bullet_fx_gpu
            .view_quads
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
    }

    /// Sets (or clears with `None`) the laser dot glow: one additive emissive
    /// camera-facing billboard at the laser world hit (`laser_dot.rs`, drawn
    /// through the existing `bullet_fx_pipeline` in Primary and the active gameplay lens,
    /// depth-tested against the scene with no depth write — no dynamic light,
    /// no second shadow / lighting pass).
    ///
    /// `dot.position` is the world hit point (callers usually offset it a few
    /// millimetres toward the camera or along the surface normal to avoid
    /// z-fighting with the hit surface). The dot is sanitized on set:
    /// non-finite position or `intensity <= 0` clears it, non-finite scalars /
    /// colour channels fall back to defaults and every range is clamped
    /// (`intensity 0..=16`, `radius_m 0.001..=5`, `min_px 0.5..=256`,
    /// `max_px min_px..=512`) — never panics. Call once per frame before
    /// [`Renderer::frame`]; the setting persists until changed or cleared.
    ///
    /// Zero cost when off (`None`, the default): no uniform / vertex writes,
    /// no draw call, the frame stays bit-identical. An active dot adds one
    /// additive indexed draw call in the Primary Scene / Transparent pass
    /// (2 triangles) and one in the active gameplay lens.
    pub fn set_laser_dot(&mut self, dot: Option<LaserDot>) {
        self.laser_dot = dot.and_then(|d| d.sanitized());
    }

    /// Clears the laser dot glow (same as `set_laser_dot(None)`): no draw
    /// call, the next frame returns to the baseline bit-for-bit.
    pub fn clear_laser_dot(&mut self) {
        self.laser_dot = None;
    }

    /// Active (sanitized) laser dot glow; `None` when off.
    pub fn laser_dot(&self) -> Option<LaserDot> {
        self.laser_dot
    }

    /// Laser dot quads built for the last prepared frame (`0` or `1`; `0` =
    /// no draw call). Primary view only.
    pub fn laser_dot_quads(&self) -> u32 {
        self.laser_dot_gpu.quads
    }

    /// Installs the hourly weather cycle (`--weather-cycle <seconds per game
    /// day>`, [`WeatherDay`]): every frame the renderer resamples the weather
    /// file at `hour = anim_time / seconds_per_day * 24` (wrapped to `0..24`,
    /// linearly interpolated between the hour sections) and re-applies the
    /// sky / rain / fog it drives. `None` (or a non-positive period) keeps the
    /// startup hour frozen (`--weather-hour`).
    #[allow(clippy::too_many_arguments)]
    pub fn set_weather_cycle(
        &mut self,
        day: Option<WeatherDay>,
        seconds_per_day: f32,
        base_env: Environment,
        sky_enabled: bool,
        clouds_enabled: bool,
        rain_enabled: bool,
    ) {
        self.weather_cycle = day.and_then(|d| {
            (seconds_per_day.is_finite() && seconds_per_day > 0.0).then(|| WeatherCycleGpu {
                day: d,
                seconds_per_day,
                base_env,
                sky_enabled,
                clouds_enabled,
                rain_enabled,
                flares_ltx: None,
            })
        });
    }

    /// Gives the hourly weather cycle the raw `flares.ltx` text so crossing an
    /// hour with a different `flares` key re-resolves the flare section (the
    /// bolt period/duration and far plane follow the hour regardless).
    pub fn set_weather_cycle_flares(&mut self, flares_ltx: Option<String>) {
        if let Some(cycle) = self.weather_cycle.as_mut() {
            cycle.flares_ltx = flares_ltx;
        }
    }

    /// Resamples the hourly weather cycle at the animation clock (`set_time`)
    /// and applies it to the sky, rain and fog (one lookup + lerp per frame).
    fn apply_weather_cycle(&mut self) {
        let Some(cycle) = self.weather_cycle.as_ref() else {
            return;
        };
        let hour = (self.anim_time / cycle.seconds_per_day * 24.0).rem_euclid(24.0);
        let Some(w) = cycle.day.at(hour) else {
            return;
        };
        let mut sky = w.sky_settings();
        sky.enabled = cycle.sky_enabled;
        if !cycle.clouds_enabled {
            sky.clouds_alpha = 0.0;
        }
        self.sky = sky;
        self.rain.enabled = cycle.rain_enabled;
        self.rain.density = w.rain_density;
        self.rain.color = w.rain_color;
        self.rain.wind_velocity = w.wind_velocity;
        self.rain.wind_direction = w.wind_direction;
        let mut env = cycle.base_env;
        w.apply_to_environment(&mut env);
        self.environment = env;
        self.water_intensity = w.water_intensity;
        // Weather-derived FX keys follow the sampled hour (bolt period /
        // duration, flare section, far plane); the FX mode and the enable
        // switches stay as configured by `--weather-fx`/cvar'ы.
        apply_weather_fx_keys(&mut self.fx, &w, cycle.flares_ltx.as_deref());
        // Keep the shared environment uniform in sync with the sampled hour
        // (the flash write in `prepare_weather_fx` builds on this value).
        self.write_env_uniform(self.environment);
    }

    /// Adds the lightning flash of this frame to the packed sky uniform
    /// (`SkyUniform` floats): the zenith / horizon / sun colour, the cloud
    /// tint and the sky cube tint brighten by the `thunderbolt.ltx`
    /// `sky_color` / `sun_color` / `fog_color` multipliers. No-op without a
    /// flash (between flashes the sky uniform is unchanged).
    fn apply_sky_flash(&self, p: &mut [f32; SKY_UNIFORM_FLOATS]) {
        let f = self.fx_flash_intensity;
        if f <= 0.0 {
            return;
        }
        let tb = &self.fx.thunderbolt;
        let sky = f * tb.sky_color * 1.5;
        let fog = f * tb.fog_color * 1.5;
        let sun = f * tb.sun_color * 1.0;
        for k in 0..3 {
            p[24 + k] += sun * BOLT_COLOR[k];
            p[28 + k] += sky * BOLT_COLOR[k];
            p[32 + k] += fog * BOLT_COLOR[k];
            p[44 + k] += sky * 0.9 * BOLT_COLOR[k];
            p[48 + k] += sky * 0.9 * BOLT_COLOR[k];
        }
    }

    /// Three shore-to-channel thermal bands. Quality never changes thermal time.
    pub fn set_water_ice(&mut self, cm: [f32; 3], quality: u8) {
        let [near, mid, far] = cm.map(|v| if v.is_finite() { v.clamp(0., 300.) } else { 0. });
        self.water_ice = if quality == 0 || near.max(mid).max(far) <= 0. {
            [0.; 4]
        } else {
            [near, mid, far, quality.min(2) as f32]
        };
    }

    /// Only upload changed controls and local contacts. No per-hole bindings.
    pub fn set_ice_surface(&mut self, snow_cm: f32, marks: &[[f32; 4]]) {
        let surface = &mut self.ice_surface;
        surface.fill(0.);
        if snow_cm.is_finite() {
            surface[0] = snow_cm.clamp(0., 100.);
        }
        let mut count = 0;
        for &[x, z, radius, damage] in marks.iter().take(ICE_MARKS) {
            if x.is_finite() && z.is_finite() && (0.01..=10.).contains(&radius)
                && (0.0..=1.).contains(&damage) && damage > 0.
            {
                count += 1;
                surface[4 * count..4 * count + 4].copy_from_slice(&[x, z, radius, damage]);
            }
        }
        surface[1] = count as f32;
    }

    pub fn water_ice_summary(&self) -> String {
        let [near, mid, far, quality] = self.uploaded_ice;
        format!("ice draw: quality {quality} shore_cm {near:.4} middle_cm {mid:.4} deep_cm {far:.4} snow_cm {:.3} damage_sites {:.0}",
                self.uploaded_surface[0], self.uploaded_surface[1])
    }

    /// Packs the per-frame `WaterUniform` (16 `vec4` = 256 bytes):
    /// `params` (time, rain density, sky atlas flag, wind ripple gain),
    /// `misc` (sky rotation, wind speed, wind direction xz), `zenith`,
    /// `horizon`, `ground`, `sky_color` (sky gradient / tint) and `wave`
    /// (amplitude, roughness, foam, absorption scale) + `extra` (sky sun
    /// colour and the procedural cloud reflection switch), stars and moon.
    fn water_uniform_floats(&self) -> [f32; WATER_UNIFORM_FLOATS] {
        let s = self.sky_for_background().sanitized();
        let rain = if self.rain.enabled && !self.underground {
            self.rain.density.clamp(0.0, 1.0) * self.snowfall.liquid_fraction()
        } else {
            0.0
        };
        let wp = water_wave_params(
            self.rain.wind_velocity,
            self.rain.wind_direction,
            rain,
            self.water_intensity,
        );
        let mut out = [0.0f32; WATER_UNIFORM_FLOATS];
        out[0] = self.anim_time;
        out[1] = if rain.is_finite() { rain } else { 0.0 };
        out[2] = if self.sky_cube_bound { 1.0 } else { 0.0 };
        // Absorption is already packed in wave.w. Use the duplicate slot
        // for the micro-slope gain without growing the water bind group.
        out[3] = self.sky_clock.controls.water_ripples.clamp(0., 2.);
        out[4] = s.sky_rotation;
        out[5] = wp.wind_speed;
        out[6] = wp.wind_dir[0];
        out[7] = wp.wind_dir[1];
        out[8..11].copy_from_slice(&s.zenith_color);
        out[11] = s.horizon_exponent;
        out[12..15].copy_from_slice(&s.horizon_color);
        out[15] = s.haze;
        out[16..19].copy_from_slice(&s.ground_color);
        let clear = self.clear_weather_sky();
        out[19] = self.sky_background_mode(clear);
        out[20..23].copy_from_slice(&s.sky_color);
        out[23] = self.sky_horizon_mode();
        if let Some(event) = self.event_sky_params() {
            out[2] = 2.;
            out[8..12].copy_from_slice(&event);
        }
        out[24] = wp.amplitude;
        out[25] = wp.roughness;
        out[26] = wp.foam;
        out[27] = wp.absorb_scale;
        let controls = self.sky_clock.controls;
        out[40] = controls.water_refraction.clamp(0., 1.);
        out[41] = controls.water_shallow.clamp(0., 1.);
        out[42] = crate::water::pack_optics(self.water_ssr, &controls);
        out[43] = controls.water_reflection_fade.clamp(0., 1.);
        out[44] = controls.water_swell.clamp(0., 1.);
        out[45] = controls.water_impacts.clamp(0., 1.);
        if self.water_rt_requested() {
            if let Some((_, _, range)) = self.world.as_ref().and_then(|w| w.rays.as_ref()) {
                out[46] = controls.water_rt.clamp(0., 1.);
                out[47] = (*range as f32).min(16.) * self.ray_budget.clamp(0., 1.);
            }
        }
        for (dst, src) in out[48..].chunks_exact_mut(4).zip(self.water_contacts) {
            dst.copy_from_slice(&src);
        }
        out[28..31].copy_from_slice(&s.sun_color);
        out[31] = u8::from(
            self.visual_flags & VISUAL_WATER_CLOUDS != 0 && s.enabled && !self.underground,
        ) as f32;
        if clear {
            let controls = self.sky_clock.controls;
            let sample = self.sky_clock.sample();
            crate::sky::pack_atmosphere(&mut out[8..16], controls, sample.map_or(0., |s| s.night));
            // No atlas rotation / horizon remap in the gradient path.
            out[4] = 0.;
            if let Some(sample) = sample {
                let open = self.sky_open();
                out[4] = sample.hour + 1.;
                out[23] = self.sky_clock.palette(1. - open, self.rain.density);
                out[2] = sample.twilight(controls.twilight);
                if s.enabled && !self.underground && sample.night > 0.001 {
                    let night = crate::water::night_reflection(
                        sample, controls, wp.roughness, open, out[31] > 0.,
                    );
                    out[32..40].copy_from_slice(&night);
                }
            }
        }
        out
    }

    /// Per-frame weather work before the views are encoded: the water
    /// uniform, the hourly weather cycle, the CPU rain streak vertices and
    /// the weather-effects v2 quads (lightning + flares; `low` = none).
    fn prepare_frame_weather(&mut self, frame_index: u64) {
        if self.snow_visible || self.snow_tracks.active() {
            self.sync_snow_tracks();
        }
        // `--weather-cycle`: resample the hourly weather before packing the
        // water / rain / FX state so every pass sees the same hour.
        if self.weather_cycle.is_some() && self.sky_clock.effect.is_none() {
            self.apply_weather_cycle();
        }
        if self.world.as_ref().is_some_and(|world| world.has_tree_wind) {
            let next = if self.underground {
                [0.; 4]
            } else {
                pack_tree_wind(self.rain, self.anim_time, self.tree_wind_strength)
            };
            if self.uploaded_tree_wind != next {
                write_uniform_f32(&*self.device, &self.tree_wind_uniform, &next, &mut [0; 16]);
                self.uploaded_tree_wind = next;
            }
        }
        // Weather visual v2 (plan 38 §2): the extended environment uniform
        // (wetness + height fog) is rewritten while active (wet surface
        // ripples follow the animation clock) or after `set_weather_visual`
        // changed the settings. Default settings write nothing here.
        if self.flashlight || self.weather_visual.affects_env() || self.env_visual_dirty {
            let env = self.environment;
            self.write_env_uniform(env);
            self.env_visual_dirty = false;
        }
        // The reflected discharge must use the same flash as the sky.
        self.prepare_weather_fx(frame_index);
        if self.water_enabled {
            let packed = self.water_uniform_floats();
            let device = self.device.clone();
            // Stack scratch: no per-frame allocation in the water path.
            let mut scratch = [0u8; WATER_UNIFORM_BYTES as usize];
            write_uniform_f32(&*device, &self.water_uniform, &packed, &mut scratch);
            let ice = if self.underground || !self.world.as_ref().is_some_and(|w| w.has_water) {
                [0.; 4]
            } else {
                self.water_ice
            };
            let mut surface = if ice[3] > 0. { self.ice_surface } else { [0.; ICE_FLOATS - 4] };
            if surface[0] > 0. && self.snow_visible {
                surface[2] = 1.;
            }
            if ice != self.uploaded_ice || surface != self.uploaded_surface {
                let mut values = [0.; ICE_FLOATS];
                values[..4].copy_from_slice(&ice);
                values[4..].copy_from_slice(&surface);
                let mut bytes = [0; ICE_BYTES as usize];
                write_uniform_f32(&*device, &self.ice_uniform, &values, &mut bytes);
                self.uploaded_ice = ice;
                self.uploaded_surface = surface;
            }
        }
        let base_quads = if self.rain.enabled && !self.underground {
            rain_quad_count(self.rain.density)
        } else {
            0
        };
        let (liquid_base, rain, snow) = self.snowfall.quad_counts(base_quads, self.weather_visual.rain_layers);
        let leaves = if self.underground {
            0
        } else {
            (self.autumn_leaves * AUTUMN_LEAF_QUADS as f32).round() as u32
        };
        let quads = rain + snow + leaves;
        let max_bytes = RAIN_BUFFER_QUADS * 4 * RAIN_VERTEX_STRIDE as usize;
        let view_count = self.views.len().min(self.rain_gpu.vbs.len());
        {
            self.rain_gpu.quads = quads;
            if quads > 0 {
                let _rain = gwe_profiler::zone!("render/rain_vertices");
                let share = self.visual_flags & VISUAL_RAIN_SHARE != 0;
                let optic = self.has_optic_views();
                // Particle vertices depend only on the eye position. Only
                // share a buffer written this frame.
                for vi in 0..view_count {
                    if optic && !self.view_active_at(vi, frame_index) {
                        self.rain_gpu.sources[vi] = usize::MAX;
                        continue;
                    }
                    let eye = self.views[vi].camera.position;
                    let rg = &mut self.rain_gpu;
                    if share {
                        if let Some(owner) = (0..vi).find(|&j| {
                            rg.sources[j] == j && self.views[j].camera.position == eye
                        }) {
                            rg.sources[vi] = owner;
                            continue;
                        }
                    }
                    rg.sources[vi] = vi;
                    let _upload = gwe_profiler::zone!("render/rain_view_upload");
                    build_rain_vertices_visual(
                        &mut rg.staging,
                        liquid_base,
                        eye.to_array(),
                        self.anim_time,
                        &self.rain,
                        &self.weather_visual,
                    );
                    if snow > 0 {
                        append_snow_vertices(&mut rg.staging, snow, eye, self.anim_time, &self.rain);
                    }
                    if leaves > 0 {
                        append_autumn_leaf_vertices(&mut rg.staging, leaves, eye, self.anim_time, &self.rain);
                    }
                    let bytes = if share && cfg!(target_endian = "little") {
                        bytemuck::cast_slice::<f32, u8>(&rg.staging)
                    } else {
                        rg.staging_bytes.clear();
                        rg.staging_bytes.reserve(rg.staging.len() * 4);
                        for v in &rg.staging {
                            rg.staging_bytes.extend_from_slice(&v.to_le_bytes());
                        }
                        &rg.staging_bytes[..]
                    };
                    self.device.write_buffer(&rg.vbs[vi], 0, &bytes[..bytes.len().min(max_bytes)]);
                }
            }
        }
    }

    /// Packs and uploads the cutaway uniform (`CutawayUniform`, 544 bytes)
    /// with a stack scratch buffer: no per-frame heap allocation. With no
    /// effective points the packed count is `0` (disabled shader branch).
    fn prepare_cutaway(&mut self) {
        if !crate::cutaway::update_uniform(
            &mut self.cutaway_uploaded,
            &self.cutaway_points,
            &self.cutaway,
            self.cutaway_contacts,
        ) {
            return;
        }
        let mut scratch = [0u8; CUTAWAY_UNIFORM_BYTES as usize];
        write_uniform_f32(&*self.device, &self.cutaway_uniform, &self.cutaway_uploaded, &mut scratch);
    }

    /// Weather effects v2 (`--weather-fx high`): the deterministic lightning
    /// flash of this frame (schedule from the weather `bolt_period` /
    /// `bolt_duration` + the `thunderbolt.ltx` `second_probability`), one
    /// bolt + flare quad list per view uploaded into that view's FX vertex
    /// buffer, and the short environment flash (fog / ambient / sun tint
    /// written to the shared environment uniform and restored when it fades).
    /// `low` mode only clears the per-view quad counts: the frame is identical.
    fn prepare_weather_fx(&mut self, frame_index: u64) {
        let flash = if !self.underground && self.fx.lightning_enabled() {
            flash_at(
                self.anim_time,
                self.fx.bolt_period,
                self.fx.bolt_duration,
                self.fx.thunderbolt.second_probability,
            )
        } else {
            None
        };
        self.fx_flash = flash;
        self.fx_flash_intensity = flash.map_or(0.0, |f| f.intensity.clamp(0.0, 1.0));
        for q in self.fx_gpu.view_quads.iter_mut() {
            *q = 0;
        }
        if !self.underground && self.fx.active() {
            // The flare follows the weather sky sun (direction, colour and
            // the weather `sun_color` luminance scale). Both `SkySettings` and
            // the flare use the direction *towards* the sun (`y > 0` daytime);
            // `Weather::sun_dir_vector` already negates X-Ray's downward
            // `sun_dir` light direction.
            let sample = self.sky_clock.sample().filter(|_| self.clear_weather_sky());
            let sky_sun = sample.and_then(|s| s.sun).unwrap_or(self.sky.sun_dir);
            let sun_dir = if sky_sun == [0.0, 0.0, 0.0] {
                let ep = self.environment.pack();
                [ep[0], ep[1], ep[2]]
            } else {
                sky_sun
            };
            let sun_color = self.sky.sun_color;
            let sun_intensity = if sample.is_some_and(|s| s.night > 0.5) {
                0.0
            } else {
                self.sky.sun_intensity
            };
            let mut staging = std::mem::take(&mut self.fx_gpu.staging);
            let view_count = self.views.len().min(self.fx_gpu.vbs.len());
            for vi in 0..view_count {
                if self.has_optic_views() && !self.view_active_at(vi, frame_index) {
                    self.fx_gpu.view_quads[vi] = 0;
                    continue;
                }
                let view = &self.views[vi];
                let (vw, vh) = view.render_size(self.primary_size);
                let aspect = vw as f32 / vh.max(1) as f32;
                let vp = view.camera.view_proj(aspect);
                let cam = FxCamera::new(
                    view.camera.position.to_array(),
                    view.camera.target.to_array(),
                    view.camera.up.to_array(),
                    view.camera.fov_y_deg,
                    aspect,
                    vp,
                );
                let quads = build_fx_vertices(
                    &mut staging,
                    &cam,
                    flash.as_ref(),
                    sun_dir,
                    sun_color,
                    sun_intensity,
                    &self.fx,
                );
                self.fx_gpu.view_quads[vi] = quads;
                if quads == 0 {
                    continue;
                }
                let mut bytes = std::mem::take(&mut self.fx_gpu.staging_bytes);
                bytes.clear();
                bytes.reserve(staging.len() * 4);
                for v in &staging {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
                let max_bytes = FX_MAX_QUADS * 4 * FX_VERTEX_STRIDE as usize;
                let len = bytes.len().min(max_bytes);
                self.device.write_buffer(&self.fx_gpu.vbs[vi], 0, &bytes[..len]);
                self.fx_gpu.staging_bytes = bytes;
            }
            self.fx_gpu.staging = staging;
        }
        // Environment flash (fog / ambient / sun tint): write the flashed
        // uniform while a flash is active and restore the plain one after.
        let flashed = self.fx_flash_intensity > 0.0;
        if flashed || self.fx_env_flashed {
            let mut env = self.environment;
            if flashed {
                let tb = &self.fx.thunderbolt;
                let f = self.fx_flash_intensity;
                for k in 0..3 {
                    env.fog_color[k] += f * tb.fog_color * 0.8 * BOLT_COLOR[k];
                    env.ambient[k] += f * tb.sky_color * 0.8 * BOLT_COLOR[k];
                    env.sun_color[k] += f * tb.sun_color * 0.35 * BOLT_COLOR[k];
                }
            }
            self.write_env_uniform(env);
        }
        self.fx_env_flashed = flashed;
    }

    /// Builds and uploads this frame's bullet visual FX for every view:
    /// camera-facing tracer ribbons, muzzle flares and impact billboards
    /// from the live CPU pools (`bullet_fx`), one shared vertex buffer +
    /// `BulletFxUniform` per view rendered this frame. Empty pools / disabled settings clear the
    /// per-view quad counts and upload nothing (`0` draw calls, frame
    /// bit-identical). Reuses the staging buffers: no per-frame allocation
    /// after warm-up.
    fn prepare_bullet_fx(&mut self, active_views: &[usize]) {
        let view_count = self.views.len().min(self.bullet_fx_gpu.vbs.len());
        let active = self.bullet_fx.settings().enabled && !self.bullet_fx.is_empty();
        self.bullet_fx_gpu.view_quads.fill(0);
        self.bullet_fx_gpu.dust_quads.fill(0);
        if !active && !self.breath.active() {
            return;
        }
        let (wind, smoke_light) = crate::bullet_fx::smoke_weather(
            &self.environment,
            self.rain.wind_velocity,
            self.rain.wind_direction,
            self.underground,
        );
        let mut staging = std::mem::take(&mut self.bullet_fx_gpu.staging);
        let mut bytes = std::mem::take(&mut self.bullet_fx_gpu.staging_bytes);
        let max_bytes = (BULLET_FX_MAX_QUADS + crate::bullet_fx::MARK_MAX) * 4 * BULLET_FX_VERTEX_STRIDE as usize;
        for &vi in active_views.iter().filter(|&&vi| vi < view_count) {
            let view = &self.views[vi];
            let cam_pos = view.camera.position.to_array();
            let (quads, dust) = crate::bullet_fx::build_batches(
                &mut staging,
                self.bullet_fx.tracers(),
                self.bullet_fx.flashes(),
                self.bullet_fx.impacts(),
                active,
                cam_pos,
                Some((view.camera.target - view.camera.position).to_array()),
                wind,
            );
            if self.underground && dust > 0 && (self.flashlight || !self.indoor_lamps.is_empty()) {
                let torch = self.flashlight.then(|| {
                    let eye = &self.views[0].camera;
                    (eye.position, (eye.target - eye.position).normalize_or_zero())
                });
                let start = (quads - dust) as usize * 4 * crate::bullet_fx::BULLET_FX_VERTEX_FLOATS;
                let blockers = self.world.as_ref().map(|w| &w.blockers)
                    .filter(|b| b.table(&self.indoor_lamps).is_some());
                crate::bullet_fx::light_smoke(
                    &mut staging[start..],
                    &self.indoor_lamps,
                    |i, center| blockers.is_some_and(|b| b.blocked(i, center)),
                    torch,
                );
            }
            let vapour = if vi == PRIMARY_VIEW_INDEX && self.breath.active() {
                self.breath.append(&mut staging, quads, cam_pos, wind, smoke_light)
            } else {
                0
            };
            let (quads, dust) = (quads + vapour, dust + vapour);
            let marks = self.bullet_fx.insert_marks(&mut staging, cam_pos, dust);
            let (quads, dust) = (quads + marks, dust + marks);
            self.bullet_fx_gpu.view_quads[vi] = quads;
            self.bullet_fx_gpu.dust_quads[vi] = dust;
            if quads == 0 {
                continue;
            }
            bytes.clear();
            bytes.reserve(staging.len() * 4);
            for v in &staging {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            let len = bytes.len().min(max_bytes);
            self.device
                .write_buffer(&self.bullet_fx_gpu.vbs[vi], 0, &bytes[..len]);
            // Per-view `BulletFxUniform`: view_proj of this view's camera.
            let (vw, vh) = view.render_size(self.primary_size);
            let aspect = vw as f32 / vh.max(1) as f32;
            let vp = view.camera.view_proj(aspect).to_cols_array();
            let mut data = [0u8; BULLET_FX_UNIFORM_BYTES as usize];
            for i in 0..16 {
                data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
            }
            data[64..68].copy_from_slice(&view.camera.near.to_le_bytes());
            data[68..72].copy_from_slice(&view.camera.far.to_le_bytes());
            data[72..76].copy_from_slice(&smoke_light.to_le_bytes());
            self.device
                .write_buffer(&self.bullet_fx_gpu.uniforms[vi], 0, &data);
        }
        self.bullet_fx_gpu.staging = staging;
        self.bullet_fx_gpu.staging_bytes = bytes;
    }

    /// Builds and uploads the Primary-view laser dot billboard (`laser_dot.rs`,
    /// kind `3` of `bullet_fx.wgsl`) when a dot is set: one camera-facing quad
    /// sized from `radius_m` with the `min_px` / `max_px` clamp for each
    /// view target height and FOV, plus its own `view_proj` uniform.
    /// No dot: `quads = 0`, no buffer writes, no draw call (frame unchanged).
    /// Gameplay optics use their own projection. Never submit to the rear camera.
    fn prepare_laser_dot(&mut self) {
        self.laser_dot_gpu.quads = 0;
        if let Some(lens) = &mut self.lens_dot_gpu {
            lens.quads = 0;
        }
        let Some(dot) = self.laser_dot else { return };
        self.upload_dot(0, dot);
        if self.optic_views.is_some_and(|mask| mask[1]) {
            self.upload_dot(1, dot);
        }
    }

    fn dot_for_view(&self, index: usize) -> Option<&LaserDotGpu> {
        match index {
            0 => Some(&self.laser_dot_gpu),
            1 => self.lens_dot_gpu.as_ref(),
            _ => None,
        }.filter(|gpu| gpu.quads > 0)
    }

    fn upload_dot(&mut self, index: usize, dot: LaserDot) {
        let view = &self.views[index];
        let gpu = if index == 0 {
            &mut self.laser_dot_gpu
        } else {
            let Some(lens) = &mut self.lens_dot_gpu else { return };
            lens
        };
        let cam_pos = view.camera.position.to_array();
        let fov_y_rad = view.camera.fov_y_deg.to_radians();
        let (vw, vh) = view.render_size(self.primary_size);
        let aspect = vw as f32 / vh.max(1) as f32;
        let vp = view.camera.view_proj(aspect).to_cols_array();
        let mut staging = std::mem::take(&mut gpu.staging);
        let quads = build_laser_dot_vertices(&mut staging, Some(dot), cam_pos, fov_y_rad, vh as f32);
        if quads == 0 {
            gpu.staging = staging;
            return;
        }
        let mut bytes = std::mem::take(&mut gpu.staging_bytes);
        bytes.clear();
        bytes.reserve(staging.len() * 4);
        for v in &staging {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let len = bytes.len().min(LASER_DOT_VERTEX_BYTES);
        self.device
            .write_buffer(&gpu.vb, 0, &bytes[..len]);
        let mut data = [0u8; BULLET_FX_UNIFORM_BYTES as usize];
        for i in 0..16 {
            data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
        }
        self.device
            .write_buffer(&gpu.uniform, 0, &data);
        gpu.staging = staging;
        gpu.staging_bytes = bytes;
        gpu.quads = quads;
    }

    // Keep horizon searches out of the default shader module. Compile the
    // extra pair only on first use, including the combined bounce variant.
    /// Exclude a moving vertex range from the next static acceleration structure.
    pub fn set_next_dynamic_vertices(&mut self, range: Option<std::ops::Range<usize>>) {
        self.set_next_dynamic_ranges(range);
    }

    /// Declare private moving vertex spans for the next world upload only.
    pub fn set_next_dynamic_ranges(&mut self, ranges: impl IntoIterator<Item = std::ops::Range<usize>>) {
        self.next_dynamic = ranges.into_iter().collect();
    }

    pub(crate) fn rt_object_triangles(&self) -> (&[[f32; 3]], &[u32]) {
        match &self.world {
            Some(world) => world.dynamic.triangles(),
            None => (&[], &[]),
        }
    }

    fn refresh_ray_lighting(&mut self) {
        self.ray_lighting = None;
        self.ray_history = None;
        let Some((layout, _, range)) = self.world.as_ref().and_then(|w| w.rays.as_ref()) else { return };
        let Some(pipes) = &self.gbuffer_pipelines else { return };
        if self.visual_flags & VISUAL_RT_TEMPORAL != 0 {
            match ray_history::History::new(self) {
                Ok(history) => self.ray_history = Some(history),
                Err(e) => eprintln!("RT temporal disabled: {e}"),
            }
        }
        let build = |r: &Self| r.lighting_variant(&pipes.light_layout, r.gtao, Some((layout, *range)));
        let mut result = build(self);
        if result.is_err() && self.ray_history.take().is_some() {
            eprintln!("RT temporal pipeline failed, retrying without history");
            result = build(self);
        }
        match result {
            Ok(pipeline) => {
                eprintln!("RT local shadows active, range {range} m");
                self.ray_lighting = Some(pipeline);
            }
            Err(e) => eprintln!("RT lighting disabled: {e}"),
        }
    }

    fn build_lighting(&self, layout: &BindGroupLayout, gtao: bool) -> Result<LightingPipelines, RhiError> {
        self.lighting_variant(layout, gtao, None)
    }

    fn lighting_variant(
        &self,
        light_layout: &BindGroupLayout,
        gtao: bool,
        rays: Option<(&BindGroupLayout, u32)>,
    ) -> Result<LightingPipelines, RhiError> {
        let device = &self.device;
        let mut vars = VARS_SHADOW_1.to_vec();
        if gtao {
            vars.push(("gtao", "1"));
        }
        if self.ray_options.material_pbr {
            vars.push(("material_pbr", "1"));
        }
        let mut layouts = vec![light_layout.clone(), self.shadow_sample_layout.clone()];
        if let Some((layout, _)) = rays {
            layouts.push(layout.clone());
            vars.push(("ray_query", "1"));
            let features = self.ray_options.variant(self.visual_flags);
            features.add_defines(&mut vars, self.ray_history.is_some());
            if let Some(history) = &self.ray_history {
                layouts.push(history.layout.clone());
                vars.push(("ray_temporal", "1"));
                if history.reflections {
                    vars.push(("rt_reflection_temporal", "1"));
                }
            }
        }
        let gather = rays.is_some() && self.visual_flags & VISUAL_RT_GI != 0
            && self.ray_options.gather_enabled();
        if gather { vars.push(("reduced_gi", "1")); }
        let source_for = |vars: &[(&str, &str)]| -> Result<rhi::ShaderSource, RhiError> {
            if let Some((_, range)) = rays {
                let src = crate::shader_files::active_resolver().load("lighting.wgsl", self.hdr, vars)
                    .map_err(RhiError::Backend)?;
                return Ok(rhi::ShaderSource::Wgsl(src.replace("RT_RADIUS_METRES", &format!("{range}.0"))));
            }
            shader_source(device.as_ref(), "lighting.wgsl", self.hdr, vars)
        };
        let lighting_shader = device.create_shader(&ShaderDesc {
            label: "lighting.wgsl".to_string(),
            source: source_for(&vars)?,
        })?;
        let scene_color_format = if self.hdr {
            Format::Rgba16Float
        } else {
            OFFSCREEN_COLOR_FORMAT
        };
        let build_light = |shader: &Shader, label: &str, fragment: &str, format: Format| device.create_pipeline(&PipelineDesc {
            label: label.to_string(),
            layout: layouts.clone(),
            vertex: VertexState {
                shader: shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: Vec::new(),
            },
            fragment: Some(FragmentState {
                shader: shader.clone(),
                entry_point: fragment.to_string(),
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
        });
        let lighting = build_light(&lighting_shader, "lighting-pipeline", "fs_main", scene_color_format)?;
        let gather = if gather {
            let pipeline = build_light(&lighting_shader, "rt-gather", "fs_gather", Format::Rgba16Float)?;
            Some(ray_options::Gather::new(self, pipeline)?)
        } else { None };
        // Drivers can retain register pressure from a second entry point
        // in the same module. Compile the gather only in the opt-in variant.
        vars.push(("local_bounce", "1"));
        let source = source_for(&vars)?;
        let has_bounce = match &source {
            rhi::ShaderSource::Wgsl(src) => src.contains("fn fs_bounce("),
            rhi::ShaderSource::SpirV { entry_points, .. } => entry_points.iter().any(|ep| {
                ep.stage == rhi::ShaderStage::Fragment && ep.name == "fs_bounce"
            }),
        };
        let lighting_bounce = if has_bounce {
            let shader = device.create_shader(&ShaderDesc {
                label: "lighting-bounce.wgsl".to_string(),
                source,
            })?;
            Some(build_light(&shader, "lighting-bounce", "fs_bounce", scene_color_format)?)
        } else {
            None
        };
        Ok(LightingPipelines { lighting, lighting_bounce, gather })
    }

    fn gb_targets() -> Vec<ColorTargetState> {
        vec![
            ColorTargetState {
                format: GBUFFER_G0_FORMAT,
                blend: BlendMode::Replace,
            },
            ColorTargetState {
                format: GBUFFER_G1_FORMAT,
                blend: BlendMode::Replace,
            },
            ColorTargetState {
                format: GBUFFER_G2_FORMAT,
                blend: BlendMode::Replace,
            },
        ]
    }

    fn build_world_gbuffer(&self) -> Result<Pipeline, RhiError> {
        let device = &self.device;
        let vars = if self.ray_options.material_pbr {
            &[("material_pbr", "1")][..]
        } else {
            VARS_NONE
        };
        let world_shader = device.create_shader(&ShaderDesc {
            label: "world_gbuffer.wgsl".to_string(),
            source: shader_source(device.as_ref(), "world_gbuffer.wgsl", false, vars)?,
        })?;
        device.create_pipeline(&PipelineDesc {
            label: "world-gbuffer-pipeline".to_string(),
            layout: vec![self.world_layout.clone(), self.world_texture_layout.clone()],
            vertex: VertexState {
                shader: world_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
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
                        VertexAttribute {
                            location: 3,
                            offset: 32,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader: world_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Self::gb_targets(),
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
        })
    }

    // The world pass and lighting share a signed material channel. Build
    // both sides before swapping them, keeping the previous pair on error.
    fn refresh_material_pipelines(&mut self) -> Result<(), RhiError> {
        let Some(pipes) = &self.gbuffer_pipelines else {
            return Ok(());
        };
        let world = self.build_world_gbuffer()?;
        let ordinary = self.build_lighting(&pipes.light_layout, false)?;
        let gtao = self.gtao.then(|| self.build_lighting(&pipes.light_layout, true)).transpose()?;
        let pipes = self.gbuffer_pipelines.as_mut().unwrap();
        pipes.world = world;
        pipes.ordinary = ordinary;
        pipes.gtao = gtao;
        Ok(())
    }

    /// Enables or disables the deferred-lite pipeline (`--deferred`).
    ///
    /// `false` (the default) keeps the forward Scene pass untouched. `true`
    /// allocates (once) the per-view G-buffer targets (G0 albedo + gloss in
    /// `Rgba8UnormSrgb`, G1 world normal + sun factor and G2 static light +
    /// specular factor in `Rgba16Float`, persistent `Depth32Float` depth), the
    /// GBuffer pipelines, the full-screen lighting pipeline and the per-view
    /// lighting uniforms / bind groups. View targets have a fixed size, so
    /// nothing is allocated per frame afterwards. Turning it off releases all
    /// of it and restores the forward path pixel for pixel.
    pub fn set_deferred(&mut self, enabled: bool) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/set_deferred");
        if enabled == self.deferred {
            return Ok(());
        }
        if !enabled {
            self.deferred = false;
            self.gbuffer_pipelines = None;
            self.ray_history = None;
            self.ray_lighting = None;
            self.crowd_hiz.get_mut().unwrap().clear();
            self.gbuffer.clear();
            // `high` water: the depth copy pass must sample the (transient)
            // forward scene depth again instead of the G-buffer depth; the
            // generation change triggers the frame-boundary rebuild.
            self.rebuild_gpu_slots();
            self.publish_status();
            log::info!("renderer: deferred-lite disabled (forward scene pass)");
            return Ok(());
        }
        let device = self.device.clone();
        // --- shaders -------------------------------------------------------
        let scene_shader = device.create_shader(&ShaderDesc {
            label: "scene_gbuffer.wgsl".to_string(),
            source: shader_source(device.as_ref(), "scene_gbuffer.wgsl", false, VARS_NONE)?,
        })?;
        let skin_shader = device.create_shader(&ShaderDesc {
            label: "skinned_gbuffer.wgsl".to_string(),
            source: shader_source(device.as_ref(), "skinned_gbuffer.wgsl", false, VARS_NONE)?,
        })?;
        let skin_batch_shader = device.create_shader(&ShaderDesc {
            label: "skinned_batch_gbuffer.wgsl".to_string(),
            source: shader_source(device.as_ref(), "skinned_batch_gbuffer.wgsl", false, VARS_NONE)?,
        })?;
        // --- lighting group 0 layout ----------------------------------------
        let light_layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
            label: "gbuffer-lighting-layout".to_string(),
            entries: vec![
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::UniformBuffer,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 3,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2D,
                },
                BindGroupLayoutEntry {
                    binding: 5,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture2DDepth,
                },
                BindGroupLayoutEntry { binding: 6, visibility: ShaderStages::FRAGMENT, ty: BindingType::Texture2DDepth },
                BindGroupLayoutEntry { binding: 7, visibility: ShaderStages::FRAGMENT, ty: BindingType::Texture2DDepth },
                BindGroupLayoutEntry { binding: 8, visibility: ShaderStages::FRAGMENT, ty: BindingType::UniformBuffer },
                BindGroupLayoutEntry { binding: 9, visibility: ShaderStages::FRAGMENT, ty: BindingType::Texture2D },
            ],
        })?;
        // --- GBuffer MRT targets + lighting pass pipeline --------------------
        let world_pipeline = self.build_world_gbuffer()?;
        let scene_pipeline = device.create_pipeline(&PipelineDesc {
            label: "scene-gbuffer-pipeline".to_string(),
            layout: vec![self.scene_layout.clone()],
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
                targets: Self::gb_targets(),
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
        let skin_vertex_buffers = || {
            vec![VertexBufferLayout {
                stride: SKIN_VERTEX_STRIDE,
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
                    VertexAttribute {
                        location: 3,
                        offset: 32,
                        format: VertexFormat::Uint32x4,
                    },
                    VertexAttribute {
                        location: 4,
                        offset: 48,
                        format: VertexFormat::Float32x4,
                    },
                ],
            }]
        };
        let skin_pipeline = device.create_pipeline(&PipelineDesc {
            label: "skin-gbuffer-pipeline".to_string(),
            layout: vec![self.scene_layout.clone(), self.skin_layout.clone()],
            vertex: VertexState {
                shader: skin_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: skin_vertex_buffers(),
            },
            fragment: Some(FragmentState {
                shader: skin_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Self::gb_targets(),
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
        let skin_batch_pipeline = device.create_pipeline(&PipelineDesc {
            label: "skin-batch-gbuffer-pipeline".to_string(),
            layout: vec![
                self.skin_batch_layout.clone(),
                self.skin_batch_storage_layout.clone(),
            ],
            vertex: VertexState {
                shader: skin_batch_shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: skin_vertex_buffers(),
            },
            fragment: Some(FragmentState {
                shader: skin_batch_shader.clone(),
                entry_point: "fs_main".to_string(),
                targets: Self::gb_targets(),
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
        let ordinary = self.build_lighting(&light_layout, false)?;
        // --- per-view G-buffer targets + lighting group 0 --------------------
        // Plan 94 D2: the G-buffer targets are validated against the real
        // device limits (size, checked products, copy budget) before any of
        // them is allocated; an over-limit set is a named error.
        {
            let caps = device.capabilities();
            for (vi, target) in self.view_targets.iter().enumerate() {
                let (w, h) = (target.width.max(1), target.height.max(1));
                for (suffix, format) in [
                    ("g0", Format::Rgba8UnormSrgb),
                    ("g1", Format::Rgba16Float),
                    ("g2", Format::Rgba16Float),
                    ("depth", DEPTH_FORMAT),
                ] {
                    let label = format!("gbuffer-v{vi}-{suffix}");
                    caps.check_texture_size(&label, w, h, 1, 1)
                        .and_then(|_| caps.check_copy_staging(&label, w, h, format))
                        .map_err(|e| {
                            RhiError::Unsupported(format!("deferred-lite: {e}"))
                        })?;
                }
            }
        }
        let mut gbuffer: Vec<GbTargetGpu> = Vec::with_capacity(self.view_targets.len());
        let mut total_bytes = 0u64;
        let gb_usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING;
        for (vi, target) in self.view_targets.iter().enumerate() {
            let (w, h) = (target.width.max(1), target.height.max(1));
            let g0 = device.create_texture(&TextureDesc::new(
                &format!("gbuffer-v{vi}-g0"),
                w,
                h,
                GBUFFER_G0_FORMAT,
                gb_usage,
            ))?;
            let g1 = device.create_texture(&TextureDesc::new(
                &format!("gbuffer-v{vi}-g1"),
                w,
                h,
                GBUFFER_G1_FORMAT,
                gb_usage,
            ))?;
            let g2 = device.create_texture(&TextureDesc::new(
                &format!("gbuffer-v{vi}-g2"),
                w,
                h,
                GBUFFER_G2_FORMAT,
                gb_usage,
            ))?;
            let depth = device.create_texture(&TextureDesc::new(
                &format!("gbuffer-v{vi}-depth"),
                w,
                h,
                DEPTH_FORMAT,
                gb_usage,
            ))?;
            let light_uniform = device.create_buffer(&BufferDesc::new(
                &format!("gbuffer-light-v{vi}"),
                LIGHT_UNIFORM_BYTES,
                BufferUsage::UNIFORM | BufferUsage::COPY_DST,
            ))?;
            device.write_buffer(&light_uniform, 0, &[0u8; LIGHT_UNIFORM_BYTES as usize]);
            let local = local_maps::Maps::new(self, vi == PRIMARY_VIEW_INDEX)?;
            let light_desc = BindGroupDesc {
                label: format!("gbuffer-light-bg-{vi}"),
                layout: light_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: light_uniform.clone(),
                            offset: 0,
                            size: LIGHT_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.env_buffer.clone(),
                            offset: 0,
                            size: ENV_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Texture(g0.clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Texture(g1.clone()),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Texture(g2.clone()),
                    },
                    BindGroupEntry {
                        binding: 5,
                        resource: BindingResource::Texture(depth.clone()),
                    },
                    BindGroupEntry { binding: 6, resource: BindingResource::Texture(local.depth[0].clone()) },
                    BindGroupEntry { binding: 7, resource: BindingResource::Texture(local.depth[1].clone()) },
                    BindGroupEntry { binding: 8, resource: BindingResource::UniformBuffer {
                        buffer: local.params.clone(), offset: 0, size: local_maps::PARAM_BYTES,
                    }},
                    // The gather pass must never sample its own render target.
                    BindGroupEntry { binding: 9, resource: BindingResource::Texture(g0.clone()) },
                ],
            };
            let light_bind_group = device.create_bind_group(&light_desc)?;
            let entry = GbTargetGpu {
                width: w,
                height: h,
                g0,
                g1,
                g2,
                depth,
                light_uniform,
                light_bind_group,
                light_desc,
                local,
            };
            total_bytes += entry.bytes();
            gbuffer.push(entry);
        }
        let view_count = gbuffer.len();
        self.deferred = true;
        self.gbuffer_pipelines = Some(GbPipelines {
            world: world_pipeline,
            scene: scene_pipeline,
            skin: skin_pipeline,
            skin_batch: skin_batch_pipeline,
            ordinary,
            light_layout,
            gtao: None,
        });
        self.set_gtao(self.gtao);
        self.crowd_hiz.get_mut().unwrap().clear();
        self.gbuffer = gbuffer;
        self.refresh_ray_lighting();
        self.upload_lamp_blockers();
        // A deferred → forward → deferred roundtrip can finish between
        // frames. Dimensions and flags match, but the sampled depth view
        // now refers to a different allocation. Advance only after commit.
        self.water_bindings_gen = self.water_bindings_gen.wrapping_add(1);
        // `high` water: the generation (deferred flag / G-buffer depth source)
        // changed; the frame-boundary step rebuilds the complete set.
        self.rebuild_gpu_slots();
        self.publish_status();
        log::info!(
            "renderer: deferred-lite enabled ({} views, G-buffer {:.2} MB: G0 Rgba8UnormSrgb + G1/G2 Rgba16Float + Depth32Float)",
            view_count,
            total_bytes as f64 / (1024.0 * 1024.0)
        );
        Ok(())
    }

    /// `true` when the deferred-lite pipeline is active.
    pub fn deferred(&self) -> bool {
        self.deferred
    }

    /// Total GPU bytes of the deferred G-buffer targets (G0/G1/G2 colour +
    /// persistent depth) of all views; `0` in forward mode.
    pub fn gbuffer_bytes(&self) -> u64 {
        self.gbuffer.iter().map(|g| g.bytes()).sum()
    }

    /// Shadow counters of the last encoded frame (see [`ShadowFrameStat`]).
    pub fn shadow_frame_stat(&self) -> ShadowFrameStat {
        self.shadow_last
    }

    /// Selects the procedural test-scene draw mode (plan 52 §4.2): `Auto`
    /// (default) draws the test cubes only while no world geometry is loaded;
    /// `On` forces them on top of a loaded level; `Off` never draws them.
    pub fn set_test_scene_mode(&mut self, mode: TestSceneMode) {
        self.test_scene = mode;
    }

    /// Current test-scene draw mode.
    pub fn test_scene_mode(&self) -> TestSceneMode {
        self.test_scene
    }

    /// `true` when the procedural test scene is selected for drawing in the
    /// current frame: explicit `On`, or `Auto` while no world is loaded.
    pub fn test_scene_active(&self) -> bool {
        match self.test_scene {
            TestSceneMode::On => true,
            TestSceneMode::Off => false,
            TestSceneMode::Auto => self.world.is_none(),
        }
    }

    /// CPU counters of the procedural test scene of the last encoded frame
    /// (plan 52 §4.2): zero draws / uniform writes with a loaded level in
    /// `Auto` mode.
    pub fn test_scene_frame_stat(&self) -> TestSceneFrameStat {
        TestSceneFrameStat {
            active: self.last_test_scene_active,
            scene_uniform_writes: self.test_scene_uniform_writes.load(Ordering::Relaxed),
            shadow_uniform_writes: self.test_scene_shadow_uniform_writes.load(Ordering::Relaxed),
            scene_draws: self.test_scene_scene_draws.load(Ordering::Relaxed),
            shadow_draws: self.test_scene_shadow_draws.load(Ordering::Relaxed),
        }
    }

    /// Allocates (or reallocates) the per-view cascade depth maps and rebuilds
    /// the per-view sampling bind groups. Called only from `set_shadows`.
    fn rebuild_shadow_textures(&mut self, resolution: u32, cascades: u32) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/shadow_alloc");
        let n = cascades.clamp(1, MAX_SHADOW_CASCADES) as usize;
        let res = resolution.max(1);
        // Plan 94 D2: the cascade depth maps are validated against the real
        // device limits before they are allocated.
        {
            let caps = self.device.capabilities();
            caps.check_texture_size("shadow", res, res, 1, 1)
                .and_then(|_| caps.check_copy_staging("shadow", res, res, DEPTH_FORMAT))
                .map_err(|e| RhiError::Unsupported(format!("shadow maps: {e}")))?;
        }
        let views = self.views.len();
        let mut textures: Vec<Vec<TextureResource>> = Vec::with_capacity(views);
        let usage = TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING;
        #[cfg(feature = "visibility-tests")]
        let usage = usage | TextureUsage::COPY_SRC;
        for vi in 0..views {
            let mut list = Vec::with_capacity(n);
            for c in 0..n {
                let tex = self.device.create_texture(&TextureDesc::new(
                    &format!("shadow-v{vi}-c{c}"),
                    res,
                    res,
                    DEPTH_FORMAT,
                    usage,
                ))?;
                list.push(tex);
            }
            textures.push(list);
        }
        let mut bgs = Vec::with_capacity(views);
        for vi in 0..views {
            let list = &textures[vi];
            let last = list.last().expect("at least one cascade map");
            let pick = |c: usize| if c < list.len() { &list[c] } else { last };
            let bg = self.device.create_bind_group(&BindGroupDesc {
                label: format!("shadow-sample-bg-{vi}"),
                layout: self.shadow_sample_layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.shadow_gpu.sample_uniforms[vi].clone(),
                            offset: 0,
                            size: SHADOW_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(pick(0).clone()),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::Texture(pick(1).clone()),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::Texture(pick(2).clone()),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::Texture(pick(3).clone()),
                    },
                    BindGroupEntry {
                        binding: 5,
                        resource: BindingResource::UniformBuffer {
                            buffer: self.clouds_gpu.uniforms[vi].clone(),
                            offset: 0,
                            size: CLOUD_UNIFORM_BYTES,
                        },
                    },
                    BindGroupEntry {
                        binding: 6,
                        resource: BindingResource::Texture(self.clouds_gpu.noise.clone()),
                    },
                    BindGroupEntry {
                        binding: 7,
                        resource: BindingResource::Sampler(self.world_sampler.clone()),
                    },
                ],
            })?;
            bgs.push(bg);
        }
        log::info!(
            "renderer: shadow maps allocated: {} views x {} cascades at {}x{} ({:.1} MB depth)",
            views,
            n,
            res,
            res,
            (views * n * res as usize * res as usize * 4) as f64 / (1024.0 * 1024.0)
        );
        self.shadow_gpu.cascade_textures = textures;
        self.shadow_gpu.sample_bind_groups = bgs;
        self.shadow_gpu.alloc = Some((resolution, cascades.clamp(1, MAX_SHADOW_CASCADES)));
        Ok(())
    }

    /// Extracts the backend pipeline cache blob and hands it to the
    /// background writer (`pipeline_cache.bin` is written off the frame
    /// thread). The renderer keeps no hash of its own: the writer
    /// deduplicates against the snapshot it has *confirmed* on disk (and the
    /// one queued, in flight or waiting for a retry), so a blob identical to
    /// the last written one is skipped while a failed write never blocks an
    /// identical retry. Returns the blob size for the startup log; never
    /// performs file I/O on the caller's thread.
    fn submit_pipeline_cache_snapshot(&mut self) -> usize {
        let Some(writer) = self.pipeline_cache_writer.as_mut() else {
            return 0;
        };
        let Some(blob) = self.device.pipeline_cache_data() else {
            return 0;
        };
        let len = blob.len();
        writer.submit(blob);
        len
    }

    /// Takes a pipeline cache snapshot at most every
    /// [`PIPELINE_CACHE_SAVE_INTERVAL`]; the file write itself runs on the
    /// background writer thread, so the frame only copies the blob.
    fn maybe_persist_pipeline_cache(&mut self) {
        if self.pipeline_cache_writer.is_none() {
            return;
        }
        self.maybe_persist_pipeline_cache_at(std::time::Instant::now());
    }

    /// Testable variant of [`Self::maybe_persist_pipeline_cache`] with an
    /// explicit clock reading.
    fn maybe_persist_pipeline_cache_at(&mut self, now: std::time::Instant) {
        if !crate::shader_cache::pipeline_cache_save_due(
            self.last_pipeline_cache_save,
            now,
            PIPELINE_CACHE_SAVE_INTERVAL,
        ) {
            return;
        }
        self.last_pipeline_cache_save = now;
        let _ = self.submit_pipeline_cache_snapshot();
    }

    /// Rebuilds the GPU timestamp slot table for the current settings
    /// (shadow passes add `cascades` marks per view before the scene; the
    /// deferred pipeline splits the scene into GBuffer / Lighting / Sky /
    /// Transparent passes) and drops the in-flight mask queue encoded for the
    /// previous layout.
    fn rebuild_gpu_slots(&mut self) {
        let s = if self.shadow_settings.enabled {
            self.shadow_settings.cascades.clamp(1, MAX_SHADOW_CASCADES)
        } else {
            0
        };
        let deferred = self.deferred;
        // `high` water adds the linear depth copy pass (and, in forward mode,
        // the separate water surface pass).
        let water_high = self.water_high_active();
        let mut slots: Vec<MarkSlot> = Vec::with_capacity(self.views.len() * 8 + 1);
        for (i, view) in self.views.iter().enumerate() {
            let base = i as u32 * GPU_SLOTS_PER_VIEW;
            let mut mark = base;
            let split = self.shared_scope_csm && i == PRIMARY_VIEW_INDEX;
            let mut push = |slots: &mut Vec<MarkSlot>, pass: &'static str, marks: u32| {
                if marks == 0 {
                    return;
                }
                slots.push(MarkSlot {
                    view: view.name.clone(),
                    pass,
                    start_mark: mark,
                    end_mark: mark + marks,
                    mask_slot: i,
                    // `Ui` is encoded only when the UI layer has draws.
                    optional: pass == "Ui",
                });
                mark += marks;
                if split && pass == "Shadow" {
                    mark += 1;
                }
            };
            // One mark per shadow cascade (all cascades form the Shadow span).
            if self.shadow_source(i) == i {
                push(&mut slots, "Shadow", s);
            }
            if deferred {
                // Every deferred pass emits exactly one timestamp mark.
                push(&mut slots, "GBuffer", 1);
                push(&mut slots, "Lighting", 1);
                push(&mut slots, "Sky", 1);
                if water_high {
                    push(&mut slots, "WaterDepth", 1);
                }
                push(&mut slots, "Transparent", 1);
            } else {
                push(&mut slots, "Scene", 1);
                if water_high {
                    push(&mut slots, "WaterDepth", 1);
                    push(&mut slots, "Water", 1);
                }
            }
            if i == 0 {
                push(&mut slots, "Composite", 1);
                push(&mut slots, "Ui", 1);
            }
            debug_assert!(mark < base + GPU_SLOTS_PER_VIEW);
        }
        slots.push(MarkSlot {
            view: "Present".to_string(),
            pass: "PresentBlit",
            start_mark: self.present_mark_base,
            end_mark: self.present_mark_base + 1,
            mask_slot: self.views.len(),
            optional: false,
        });
        self.gpu_marks.set_slots(slots);
    }

    /// Enables/disables parallel encoding of active views (default: enabled
    /// when the device reports `parallel_encoding`). Exposed for benchmarks
    /// and deterministic debugging.
    pub fn set_parallel_encoding(&mut self, enabled: bool) {
        self.parallel_encode = enabled;
    }

    fn build_ui_texture(
        &mut self,
        i: usize,
        t: &WorldTexture,
    ) -> Result<(UiTextureGpu, BindGroup), RhiError> {
        let tex = self.startup_writes.texture(&*self.device, &format!("ui-texture-{i}"), t)?;
        let bind_group = self.device.create_bind_group(&BindGroupDesc {
            label: format!("ui-texture-bg-{i}"),
            layout: self.quad_layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: self.ui_uniform.clone(),
                        offset: 0,
                        size: 16,
                    },
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Texture(tex.clone()),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::Sampler(self.sampler.clone()),
                },
            ],
        })?;
        Ok((UiTextureGpu { texture: tex }, bind_group))
    }

    fn bump_ui_texture_revision(&mut self) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.ui.texture_revision = NEXT.fetch_add(1, Ordering::Relaxed);
    }

    /// Identity of the currently installed UI texture set across renderer instances.
    pub fn ui_texture_revision(&self) -> u64 {
        self.ui.texture_revision
    }

    /// Atomically replace sorted, distinct slots. False requests a full upload
    /// because the set changed owners or the supplied layout is incompatible.
    pub fn patch_ui_textures(
        &mut self,
        revision: u64,
        updates: &[(usize, WorldTexture)],
    ) -> Result<bool, RhiError> {
        if revision != self.ui.texture_revision || updates.is_empty()
            || updates.windows(2).any(|w| w[0].0 >= w[1].0)
            || updates.iter().any(|(i, t)| *i >= self.ui.textures.len() || !t.is_valid())
        {
            return Ok(false);
        }
        let mut pending = Vec::with_capacity(updates.len());
        for (i, t) in updates {
            pending.push(self.build_ui_texture(*i, t)?);
        }
        for ((i, _), (gpu, bind)) in updates.iter().zip(pending) {
            self.ui.textures[*i] = gpu;
            self.ui.texture_bind_groups[*i] = bind;
        }
        self.bump_ui_texture_revision();
        Ok(true)
    }

    /// Uploads the UI texture set (RGBA8, same layout as world textures).
    /// [`UiBatch::texture`] indexes into this list. Replaces any previously
    /// uploaded UI textures; the current UI frame is dropped if it referenced
    /// textures that no longer exist. An empty list clears them.
    pub fn set_ui_textures(&mut self, textures: Vec<WorldTexture>) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/ui_upload");
        for (i, t) in textures.iter().enumerate() {
            if !t.is_valid() {
                return Err(RhiError::Backend(format!(
                    "ui texture {i} is invalid: {}x{} {} with {} mips and {} bytes",
                    t.width,
                    t.height,
                    t.format.name(),
                    t.mips,
                    t.data.len()
                )));
            }
        }
        let mut gpus: Vec<UiTextureGpu> = Vec::with_capacity(textures.len());
        let mut bind_groups: Vec<BindGroup> = Vec::with_capacity(textures.len());
        for (i, t) in textures.iter().enumerate() {
            let (gpu, bind_group) = self.build_ui_texture(i, t)?;
            gpus.push(gpu);
            bind_groups.push(bind_group);
        }
        let tex_count = gpus.len();
        self.ui.textures = gpus;
        self.ui.texture_bind_groups = bind_groups;
        self.bump_ui_texture_revision();
        if let Some(frame) = &self.ui.frame {
            let max_tex = frame
                .cmds
                .iter()
                .map(|c| c.texture as usize + 1)
                .max()
                .unwrap_or(0);
            if max_tex > tex_count {
                self.ui.frame = None;
            }
        }
        Ok(())
    }

    /// Sets (or clears with `None`) the UI overlay drawn over the Primary
    /// view in the current frame, after the scene/composite and before the
    /// present blit. Vertices are physical pixels of the primary target
    /// (origin top-left, +Y down); validation errors clear the frame and are
    /// reported as `RhiError::Backend`.
    ///
    /// The vertex/index buffers are persistent and only reallocated when the
    /// payload grows past their capacity; the resolved draw list is stored so
    /// `frame()` replays it without per-frame allocations.
    pub fn set_ui_frame(&mut self, frame: Option<UiFrame>) -> Result<(), RhiError> {
        let _z = gwe_profiler::zone!("render/ui_frame");
        self.ui.frame = None;
        let Some(frame) = frame else {
            return Ok(());
        };
        if frame.is_empty() {
            return Ok(());
        }
        frame
            .validate(self.ui.textures.len())
            .map_err(RhiError::Backend)?;
        let cmds = frame.plan_draws(self.primary_size.0, self.primary_size.1);
        if cmds.is_empty() {
            return Ok(());
        }
        let vertex_count = frame.vertices.len() as u32;
        let index_count = frame.indices.len() as u32;

        // Pack vertex / index data into the reusable staging buffers.
        self.ui.vb_staging.clear();
        self.ui
            .vb_staging
            .reserve(frame.vertices.len() * UI_VERTEX_STRIDE as usize);
        for v in &frame.vertices {
            for c in v.pos {
                self.ui.vb_staging.extend_from_slice(&c.to_le_bytes());
            }
            for c in v.uv {
                self.ui.vb_staging.extend_from_slice(&c.to_le_bytes());
            }
            for c in v.color {
                self.ui.vb_staging.extend_from_slice(&c.to_le_bytes());
            }
            // SDF rounded rect: corner radius (pixels) + draw mode.
            self.ui.vb_staging.extend_from_slice(&v.radius.to_le_bytes());
            self.ui.vb_staging.extend_from_slice(&v.mode.to_le_bytes());
        }
        self.ui.ib_staging.clear();
        self.ui.ib_staging.reserve(frame.indices.len() * 4);
        for &idx in &frame.indices {
            self.ui.ib_staging.extend_from_slice(&idx.to_le_bytes());
        }

        let vb_need = self.ui.vb_staging.len() as u64;
        if self.ui.vb.is_none() || self.ui.vb_cap < vb_need {
            let cap = grow_capacity(vb_need, self.ui.vb_cap);
            self.ui.vb = Some(self.device.create_buffer(&BufferDesc::new(
                "ui-vb",
                cap,
                BufferUsage::VERTEX | BufferUsage::COPY_DST,
            ))?);
            self.ui.vb_cap = cap;
        }
        let ib_need = self.ui.ib_staging.len() as u64;
        if self.ui.ib.is_none() || self.ui.ib_cap < ib_need {
            let cap = grow_capacity(ib_need, self.ui.ib_cap);
            self.ui.ib = Some(self.device.create_buffer(&BufferDesc::new(
                "ui-ib",
                cap,
                BufferUsage::INDEX | BufferUsage::COPY_DST,
            ))?);
            self.ui.ib_cap = cap;
        }
        self.startup_writes.buffer(
            &*self.device, self.ui.vb.as_ref().unwrap(), &self.ui.vb_staging,
        )?;
        self.startup_writes.buffer(
            &*self.device, self.ui.ib.as_ref().unwrap(), &self.ui.ib_staging,
        )?;
        let sdf_vertices = frame.vertices.iter().filter(|v| v.is_sdf()).count() as u32;
        log::debug!(
            "ui frame uploaded: {vertex_count} vertices ({sdf_vertices} SDF), {index_count} indices, {} draw cmds",
            cmds.len()
        );
        self.ui.frame = Some(UiGpuFrame {
            vertex_count,
            index_count,
            sdf_vertices,
            cmds,
        });
        Ok(())
    }

    /// Drops the UI frame and all uploaded UI textures.
    pub fn clear_ui(&mut self) {
        self.ui = UiGpu::new();
    }

    fn make_quad_pipeline(
        device: &dyn Device,
        layout: &BindGroupLayout,
        shader: &Shader,
        format: Format,
        label: &str,
        fragment: &str,
        blend: BlendMode,
    ) -> Result<Pipeline, RhiError> {
        device.create_pipeline(&PipelineDesc {
            label: label.to_string(),
            layout: vec![layout.clone()],
            vertex: VertexState {
                shader: shader.clone(),
                entry_point: "vs_main".to_string(),
                buffers: Vec::new(),
            },
            fragment: Some(FragmentState {
                shader: shader.clone(),
                entry_point: fragment.to_string(),
                targets: vec![ColorTargetState {
                    format,
                    blend,
                }],
            }),
            primitive: PrimitiveDesc {
                topology: rhi::PrimitiveTopology::TriangleList,
                cull: CullMode::None,
                front_face: rhi::FrontFace::Ccw,
            },
            depth: None,
        })
    }

    /// Install a fixed scope mask for the current weapon. No render target
    /// or extra camera is required. Only the Primary composite uses it.
    pub fn set_optic_mask(&mut self, mask: &WorldTexture) -> Result<(), RhiError> {
        self.optic_visible = false;
        self.optic = None;
        let device = self.device.as_ref();
        let scale = optic_scale(mask)
            .ok_or_else(|| RhiError::Backend("invalid standalone scope aperture".into()))?;
        let texture = self.startup_writes.texture(device, "optic-mask", mask)?;
        let shader = device.create_shader(&ShaderDesc {
            label: "quad-optic".into(),
            source: shader_source(device, "quad.wgsl", false, &[("optic", "1")])?,
        })?;
        let pipeline = Self::make_quad_pipeline(
            device, &self.quad_layout, &shader, OFFSCREEN_COLOR_FORMAT, "optic-mask",
            "fs_optic", BlendMode::AlphaBlend,
        )?;
        let quad = Self::make_quad(
            device, &self.quad_layout, &self.sampler, &texture, scale,
        )?.ok_or_else(|| RhiError::Backend("missing optic quad".into()))?;
        self.optic = Some(OpticGpu { pipeline, quad, texture_bytes: mask.data.len() as u64 });
        Ok(())
    }

    /// Returns whether an uploaded optic can cover the current view.
    pub fn show_optic(&mut self, visible: bool) -> bool {
        self.optic_visible = visible && self.optic.is_some();
        self.optic_visible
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

    /// Creates one tone mapping quad of the HDR Composite pass: a 32-byte
    /// `TonemapQuadUniform` (`rect` + `{ exposure, mode, 0, 0 }`), the sampled
    /// HDR view texture and the shared sampler. The returned [`QuadGpu`]
    /// carries the 32-byte uniform (`set_tonemap` rewrites its exposure /
    /// mode slots).
    fn make_tonemap_quad(
        device: &dyn Device,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        texture: &TextureResource,
        rect: [f32; 4],
        tonemap: &TonemapSettings,
    ) -> Result<QuadGpu, RhiError> {
        let uniform = device.create_buffer(&BufferDesc::new(
            "tonemap-quad-uniform",
            TONEMAP_QUAD_UNIFORM_BYTES,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let t = tonemap.sanitized();
        let values = [
            rect[0],
            rect[1],
            rect[2],
            rect[3],
            t.exposure,
            t.mode.code(),
            0.0,
            0.0,
        ];
        device.write_buffer(&uniform, 0, &f32_bytes(&values));
        let bind_group = device.create_bind_group(&BindGroupDesc {
            label: "tonemap-quad-bg".to_string(),
            layout: layout.clone(),
            entries: vec![
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::UniformBuffer {
                        buffer: uniform.clone(),
                        offset: 0,
                        size: TONEMAP_QUAD_UNIFORM_BYTES,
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
        Ok(QuadGpu {
            rect,
            uniform,
            bind_group,
        })
    }

    /// Mutable access to the view list (app animates cameras here).
    pub fn views_mut(&mut self) -> &mut [RenderView] {
        &mut self.views
    }

    pub fn views(&self) -> &[RenderView] {
        &self.views
    }

    /// Draw ranges captured in metrics mode on the last submitted frame.
    pub fn submitted_geometry(&self) -> &[PassGeometry] {
        &self.submitted
    }

    pub fn primary_size(&self) -> (u32, u32) {
        self.primary_size
    }

    /// Primary view color target (final composited image, RGBA8).
    /// Primary view output (final composited LDR image, RGBA8): in HDR mode
    /// the tone mapping pass destination, otherwise the Primary scene target.
    pub fn primary_texture(&self) -> &gwe_rhi::Texture {
        self.ldr_target.texture.texture()
    }
    /// Renders one frame: builds FrameGraphs for all due views, encodes them
    /// in parallel (rayon) into separate command encoders, submits everything
    /// from this thread and presents the swapchain frame if provided.
    pub fn frame(&mut self, surface_frame: Option<SurfaceFrame>) -> Result<FrameReport, RhiError> {
        self.submit_stamp = None;
        let _zframe = gwe_profiler::zone!("render/frame");
        let frame_start = Instant::now();
        let frame_index = self.frame_index;
        let prepare = gwe_profiler::zone!("render/prepare");
        self.maybe_persist_pipeline_cache();
        self.frame_index += 1;
        // Test-scene selection + per-frame counters (plan 52 §4.2).
        self.last_test_scene_active = self.test_scene_active();
        self.test_scene_uniform_writes.store(0, Ordering::Relaxed);
        self.test_scene_shadow_uniform_writes.store(0, Ordering::Relaxed);
        self.test_scene_scene_draws.store(0, Ordering::Relaxed);
        self.test_scene_shadow_draws.store(0, Ordering::Relaxed);
        // Wave 20B: upload the shared water uniform and this frame's CPU rain
        // streak vertices before the views are encoded (both are view
        // independent; the per-view uniforms are written in `encode_view`).
        self.prepare_frame_weather(frame_index);
        self.prepare_snow_mesh();
        self.prepare_laser_dot();
        self.prepare_cutaway();
        // `high` water: frame-boundary commit / rebuild / retry of the
        // complete set for the current view / deferred / binding generation;
        // a recoverable failure falls back to `xray` with the reason recorded
        // instead of failing the frame.
        self.water_frame_boundary();
        // Reused active-view scratch: `take` leaves an empty Vec in the field
        // so `self` can be borrowed immutably by `encode_view` below; the
        // buffer is put back (with its capacity) before this function returns.
        let mut active = std::mem::take(&mut self.scratch_active);
        active.clear();
        active.extend((0..self.views.len()).filter(|&i| self.view_active_at(i, frame_index)));
        self.prepare_cloud_history(active.contains(&PRIMARY_VIEW_INDEX))?;
        if let Some(history) = &mut self.ray_history {
            let t = &self.view_targets[PRIMARY_VIEW_INDEX];
            let budget = if active.contains(&PRIMARY_VIEW_INDEX) && self.ray_lighting.is_some() {
                self.ray_budget
            } else {
                0.0
            };
            history.prepare(
                self.device.as_ref(),
                self.views[PRIMARY_VIEW_INDEX].camera,
                t.width as f32 / t.height.max(1) as f32,
                budget,
                ray_history::Lighting {
                    env: self.environment,
                    torch: self.flashlight,
                    underground: self.underground,
                    flash: self.fx_flash_intensity,
                },
                if self.ray_options.motion_vectors && self.skinned.as_ref().is_some_and(|s| s.batch_instances_count > 0) {
                    &self.crowd_actors
                } else {
                    &[]
                },
                self.skinned.as_ref().map_or(&[][..], |s| s.batch_palettes_staging.as_slice()),
                &self.ray_actors,
                self.world.as_mut().map(|world| &mut world.dynamic),
                self.ray_options.motion_vectors && self.ray_options.dynamic_objects,
            );
        }
        if let Some(world) = &mut self.world {
            world.refresh_views.fill(false);
        }

        if self.shadow_settings.enabled && active.contains(&1) {
            let shared = self.uses_primary_shadows(1);
            if self.shared_scope_csm != shared {
                self.shared_scope_csm = shared;
                self.rebuild_gpu_slots();
            }
        }
        if self.ray_budget > 0.0
            && self.ray_lighting.is_some()
            && self.deferred
        {
            if let Some((_, scene, range)) = self.world.as_ref().and_then(|w| w.rays.as_ref()) {
                let actors = if self.visual_flags & VISUAL_RT_NPC != 0 && self.skinned.as_ref().is_some_and(|s| s.batch_instances_count > 0) {
                    self.crowd_actors.as_slice()
                } else { &[] };
                self.ray_actors.select(actors, self.views[PRIMARY_VIEW_INDEX].camera.position,
                    *range as f32 * self.ray_budget);
                let palettes = self.skinned.as_ref()
                    .map_or(&[][..], |s| s.batch_palettes_staging.as_slice());
                let limit = if self.ray_options.npc_geometry { self.device.ray_triangle_limit() } else { 0 };
                self.ray_actors.skin(palettes, actors, self.ray_options.npc_distance, limit,
                    self.ray_npc_detail, self.ray_budget);
                self.ray_actors.animate(palettes, actors, self.ray_npc_detail, *range, self.ray_budget);
                let objects = if self.ray_options.dynamic_objects {
                    self.rt_object_triangles()
                } else { (&[][..], &[][..]) };
                self.device.update_ray_geometry(scene, &self.ray_actors.boxes,
                    self.ray_actors.triangles(), objects);
            }
        }
        self.prepare_crowd(&active);
        self.prepare_bullet_fx(&active);

        // Parallel CPU encoding: one FrameGraph + CommandEncoder per view.
        // The dedicated pool is sized to the view count, so at most N views
        // are encoded concurrently (never one worker per core); each view
        // keeps its own `render/view/<Name>/build|encode` profiler zones.
        // Adaptive: parallel encoding wakes the pool (~30-50 us/view), so it
        // only pays off once the recorded frame is heavy. Light scenes (a few
        // hundred draw calls) stay sequential; from ~700 draw calls on the
        // views are encoded concurrently on the dedicated pool.
        const PARALLEL_ENCODE_MIN_DRAW_CALLS: u32 = 700;
        // Reused results buffer (`clear()` keeps the capacity): a steady frame
        // allocates nothing for the per-view encode results.
        let mut results = std::mem::take(&mut self.scratch_results);
        results.clear();
        drop(prepare);
        let encode_pool = self.encode_pool.as_ref().filter(|_| {
            self.parallel_encode
                && active.len() > 1
                && self.last_draw_hint >= PARALLEL_ENCODE_MIN_DRAW_CALLS
        });
        let mut primary = None;
        if let Some(pool) = encode_pool {
            use rayon::prelude::*;
            let me: &Renderer = self;
            let _z = gwe_profiler::zone!("render/parallel_views");
            let mut workers = |views: &[usize]| {
                views.par_iter()
                    .map(|&vi| {
                        let _task = gwe_profiler::tracy_zone!(rayon, "worker/render/view");
                        me.encode_view(vi)
                    })
                    .collect_into_vec(&mut results);
            };
            // Avoid queuing the longest view behind a worker wakeup. Keep
            // the old concurrency ceiling and submit order, including when
            // an interval skips the primary camera.
            if self.visual_flags & VISUAL_ENCODE_PRIMARY != 0
                && active.first() == Some(&PRIMARY_VIEW_INDEX)
                && active.len() <= pool.current_num_threads()
            {
                let secondary = &active[1..];
                primary = Some(pool.in_place_scope(|scope| {
                    scope.spawn(move |_| workers(secondary));
                    me.encode_view(PRIMARY_VIEW_INDEX)
                }));
            } else {
                pool.install(|| workers(&active));
            }
        } else {
            let _z = gwe_profiler::zone!("render/serial_views");
            for &vi in &active {
                results.push(self.encode_view(vi));
            }
        }

        // Per-view command buffers indexed by view index: they are pushed
        // into `commands` in `view_submit_order` below (secondary views
        // before Primary), not in the encode/active order.
        let gather = gwe_profiler::zone!("render/gather_commands");
        let mut shadow_prefix = None;
        let mut pending: Vec<Option<gwe_rhi::FinishedCommands>> =
            (0..self.views.len()).map(|_| None).collect();
        let mut view_stats: Vec<ViewFrameStat> = Vec::with_capacity(self.views.len());
        let mut encode_cpu_ms = 0.0f64;
        let mut draw_calls: u32 = 0;
        let mut shadow_draw_calls: u32 = 0;
        let mut shadow_triangles: u64 = 0;
        let mut submitted = Vec::new();
        for result in primary.into_iter().chain(results.drain(..)) {
            let encoded = result?;
            submitted.extend(encoded.submitted);
            encode_cpu_ms = encode_cpu_ms.max(encoded.encode_ms + encoded.build_ms);
            draw_calls = draw_calls.saturating_add(encoded.draw_calls);
            shadow_draw_calls = shadow_draw_calls.saturating_add(encoded.shadow_draw_calls);
            shadow_triangles += encoded.shadow_triangles;
            // The view name comes from the renderer's view list (the encoded
            // result carries only its index instead of cloning the name).
            let name = self
                .views
                .get(encoded.view_index)
                .map(|v| v.name.clone())
                .unwrap_or_default();
            view_stats.push(ViewFrameStat {
                id: encoded.id,
                name,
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
            if let Some(prefix) = encoded.shadow_prefix {
                shadow_prefix = Some(prefix);
            }
            pending[encoded.view_index] = Some(encoded.commands);
        }
        self.scratch_results = results;
        self.last_draw_hint = draw_calls;
        // Single ordered submit: the secondary views execute before Primary
        // so its Composite pass reads the colour targets written in this
        // same frame (a view skipped by its `frame_interval` keeps its last
        // published image). View indices, uniforms and GPU mark slots do not
        // change; the present blit is appended after all views below.
        // The lens reads this frame's maps. Primary in turn samples the
        // completed lens. Keep all three command buffers in a single submit.
        let mut commands = Vec::with_capacity(active.len() + 1 + usize::from(shadow_prefix.is_some()));
        commands.extend(shadow_prefix);
        for vi in view_submit_order(&active) {
            if let Some(cmd) = pending.get_mut(vi).and_then(Option::take) {
                commands.push(cmd);
            }
        }
        // Shadow depth-pass counters of this frame (active views x cascades),
        // taken from the single statistics walk of each encoded view (plan 92
        // R3: no second pass recounts the shadow commands; skipped views
        // record nothing and are not counted).
        self.shadow_last = if self.shadow_settings.enabled && self.shadow_gpu.alloc.is_some() {
            let casc = self.shadow_settings.cascades.clamp(1, MAX_SHADOW_CASCADES);
            ShadowFrameStat {
                enabled: true,
                cascades: casc,
                resolution: self.shadow_settings.resolution,
                passes: casc.saturating_mul(active.iter().filter(|&&i| self.shadow_source(i) == i).count() as u32),
                draw_calls: shadow_draw_calls,
                triangles: shadow_triangles,
            }
        } else {
            ShadowFrameStat {
                enabled: false,
                cascades: 0,
                resolution: self.shadow_settings.resolution,
                passes: 0,
                draw_calls: 0,
                triangles: 0,
            }
        };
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

        // Skipped views write no marks; the harvested frame is matched against
        // the active-view mask recorded when it was rendered.

        // Present blit: primary offscreen target -> swapchain frame.
        if let Some(frame) = surface_frame.as_ref() {
            // The present graph has a fixed one-pass shape: build it once and
            // keep it cached, swapping only its imported texture for the
            // acquired swapchain view every frame (no per-frame graph/pass
            // allocation). A different surface format rebuilds it.
            if self.present_fg.is_none() || self.present_format != Some(frame.format) {
                let mut fg: FrameGraph<ViewPass> = FrameGraph::new("present");
                let dst = fg.import_texture(frame.view.clone());
                fg.add_pass(PassNode {
                    name: "present_blit".to_string(),
                    color: Some(PassAttachment {
                        resource: dst,
                        load: AttachmentLoad::ClearColor([0.0, 0.0, 0.0, 1.0]),
                        store: PassStore::Store,
                    }),
                    extra_colors: Vec::new(),
                    depth: None,
                    depth_write: false,
                    reads: Vec::new(),
                    writes: vec![dst],
                    payload: ViewPass::Present {
                        format: frame.format,
                    },
                });
                self.present_dst = dst;
                self.present_format = Some(frame.format);
                self.present_fg = Some(fg);
            } else if let Some(fg) = self.present_fg.as_mut() {
                fg.set_imported_view(self.present_dst, frame.view.clone());
            }
            let p_start = Instant::now();
            let present_base = if self.gpu_timers.is_some() {
                Some(self.present_mark_base)
            } else {
                None
            };
            // Take the cached graph out while `execute_graph(&self)` runs so
            // the immutable renderer borrow and the graph field do not alias;
            // put it back right after (rebuilt on the next frame on error).
            let mut fg = self.present_fg.take().expect("present graph built above");
            let mut encoder = self.device.begin_encoder("present")?;
            let result = self.execute_graph(&fg, &mut *encoder, present_base);
            fg.detach_import(self.present_dst);
            self.present_fg = Some(fg);
            submitted.extend(result?);
            let cmd = encoder.finish()?;
            commands.push(cmd);
            log::debug!("present encode {:.3} ms", p_start.elapsed().as_secs_f64() * 1000.0);
        }

        drop(gather);
        let submit_start = Instant::now();
        {
            let _zsubmit = gwe_profiler::zone!("render/submit");
            self.device.submit(commands)?;
            if let Some(set) = &mut self.water_high {
                set.submitted_once = true;
            }
            self.submitted = submitted;
        }
        let submit_ms = submit_start.elapsed().as_secs_f64() * 1000.0;
        if gwe_profiler::mode().collects_metrics() {
            self.submit_stamp = Some((frame_index, submit_start, None));
        }

        let had_surface = surface_frame.is_some();
        // Present the acquired swapchain frame after submission. The present
        // duration is measured only while metrics are collected (telemetry);
        // the default path does not read the clock here.
        let mut present_ms = 0.0f64;
        if let Some(frame) = surface_frame {
            let _zpresent = gwe_profiler::zone!("render/present");
            let t_present = if gwe_profiler::mode().collects_metrics() {
                Some(Instant::now())
            } else {
                None
            };
            self.device.present(frame)?;
            if let Some(t) = t_present {
                present_ms = t.elapsed().as_secs_f64() * 1000.0;
            }
        }

        // GPU timestamps: resolve the marks of the frame that was just
        // submitted and read back the frame resolved `gpu_lag` frames earlier
        // (non-blocking; a still-pending mapping is skipped, not waited for).
        // The accounting attributes every harvested mark to its originating
        // frame index and active views and counts missing marks as coverage.
        let gpu_frame_ms = if let Some(timers) = self.gpu_timers.clone() {
            let _zgpu = gwe_profiler::zone!("render/gpu_timers");
            if let Err(e) = self.device.resolve_gpu_timers(&timers) {
                log::warn!("gpu timer resolve failed: {e}");
            }
            let marks = self.device.poll_gpu_frame(&timers);
            let outcome = self.gpu_marks.harvest(frame_index, &marks.marks_ms);
            if self.ray_lighting.is_some() && self.world.as_ref().is_some_and(|w| w.rays.is_some()) {
                let lighting = self.gpu_marks.last_measured()
                    .find(|&(view, pass, _)| view == "Primary" && pass == "Lighting")
                    .map(|(_, _, ms)| ms);
                self.ray_controller.observe_lighting(
                    &outcome, &mut self.ray_budget, lighting, self.frame_index,
                );
            }
            if let Some(stamp) = &mut self.submit_stamp {
                stamp.2 = outcome.frame_index;
            }
            // Record this frame's originating index + mask: which views were
            // rendered and whether the present blit was encoded.
            let mut this_mask = ActiveMask::new();
            for vi in &active {
                this_mask.set(*vi);
            }
            if had_surface {
                this_mask.set(self.views.len());
            }
            self.gpu_marks.submit(frame_index, this_mask, had_surface);
            if outcome.frame_index.is_some() {
                // Marks were harvested for their originating frame: refresh
                // the profiler GPU table and the overlay pass list.
                self.last_gpu_passes.clear();
                for (view, pass, ms) in self.gpu_marks.last_measured() {
                    gwe_profiler::gpu_plot(view, pass, ms);
                    self.last_gpu_passes.push((pass, ms as f32));
                }
            }
            if outcome.measured_ms > 0.0 {
                gwe_profiler::plot("gpu/frame_total", outcome.measured_ms);
            }
            outcome.measured_ms
        } else {
            0.0
        };

        let cpu_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
        if had_surface {
            // The present blit is one full-screen quad.
            draw_calls = draw_calls.saturating_add(1);
        }
        self.acc.frames += 1;
        self.acc.cpu_ms_sum += cpu_ms;
        self.acc.encode_ms_sum += encode_cpu_ms;
        self.acc.submit_ms_sum += submit_ms;
        self.acc.draw_calls_sum += draw_calls as u64;

        let ui_draw_calls = if active.contains(&0) {
            self.ui.frame.as_ref().map_or(0, |f| f.cmds.len() as u32)
        } else {
            0
        };
        if let Some(m) = self.scope_materials.as_mut() {
            if active.contains(&2) {
                m.reflection = Some((frame_index, self.views[2].camera));
            }
        }
        // Reuse the per-frame active list scratch next frame.
        self.scratch_active = active;
        let report = FrameReport {
            frame_index,
            cpu_ms,
            encode_cpu_ms,
            submit_ms,
            present_ms,
            views: view_stats,
            gpu_frame_ms,
            draw_calls,
            ui_draw_calls,
        };
        log::debug!(
            "frame {}: cpu {:.3} ms (max view chain {:.3} ms), submit {:.3} ms, {} draw calls",
            frame_index,
            report.cpu_ms,
            report.encode_cpu_ms,
            report.submit_ms,
            report.draw_calls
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
            avg_draw_calls: self.acc.draw_calls_sum as f64 / frames as f64,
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


    /// GPU pass timing statistics accumulated since [`Renderer::new`]
    /// (empty unless GPU timestamps are active).
    pub fn gpu_stats(&self) -> Vec<GpuPassStat> {
        self.gpu_marks.stats()
    }

    /// Individual cascades within each GPU Shadow span. Already included
    /// in `gpu_stats`; missing intermediate timestamps reduce sample counts.
    pub fn gpu_cascade_stats(&self) -> Vec<GpuPassStat> {
        self.gpu_marks.cascade_stats()
    }

    /// Cumulative coverage / timing report of the deferred GPU marks
    /// (`None` while GPU timestamps are off). Every harvested mark is tied to
    /// its originating frame index and active view; the measured pass sum is
    /// reported per harvested frame and is not the OS present interval.
    pub fn gpu_marks_report(&self) -> Option<GpuMarksReport> {
        if self.gpu_timers.is_some() {
            Some(self.gpu_marks.report())
        } else {
            None
        }
    }

    /// `true` when GPU timestamp marks are active for this renderer.
    pub fn gpu_timers_enabled(&self) -> bool {
        self.gpu_timers.is_some()
    }

    /// Per-pass GPU durations (pass name, ms) of the last harvested
    /// timestamped frame; empty while GPU timings are off (the statistics
    /// overlay fills its pass table from this).
    pub fn last_gpu_passes(&self) -> &[(&'static str, f32)] {
        &self.last_gpu_passes
    }

    /// Tracked GPU payload of the uploaded meshes and textures in MB
    /// `(textures_mb, geometry_mb)` for the statistics overlay: world material
    /// textures + skinned textures + `high` water targets, world / skinned geometry and batch storage
    /// (by their uploaded counts and vertex strides).
    pub fn tracked_memory_mb(&self) -> (f32, f32) {
        const MB: f64 = 1024.0 * 1024.0;
        let mut textures = self.water_high_bytes() as f64;
        if let Some(optic) = &self.optic {
            textures += optic.texture_bytes as f64;
        }
        let mut geometry = 0u64;
        if let Some(materials) = &self.scope_materials {
            textures += materials.texture_bytes as f64;
            geometry += materials.geometry_bytes;
        }
        for g in self.resident_geometry() {
            geometry += g.geometry_bytes;
            textures += g.texture_bytes as f64;
        }
        // Laser dot glow: single-quad vertex buffer + its 80-byte uniform.
        geometry += (LASER_DOT_VERTEX_BYTES as u64) + BULLET_FX_UNIFORM_BYTES;
        ((textures / MB) as f32, (geometry as f64 / MB) as f32)
    }

    /// GPU allocator usage of the device (`Device::allocator_report`): `None`
    /// when the backend cannot report it. Polled by the statistics overlay at
    /// its own throttle (a few times a second).
    pub fn allocator_report(&self) -> Option<gwe_rhi::MemoryReport> {
        self.device.allocator_report()
    }

    /// Device adapter description (overlay / diagnostics).
    pub fn adapter_info(&self) -> gwe_rhi::AdapterInfo {
        self.device.adapter_info()
    }

    /// Builds the FrameGraph of one view, records its encoder and returns
    /// finished commands. Runs on a rayon worker thread.
    fn encode_view(&self, view_index: usize) -> Result<ViewEncoded, RhiError> {
        let _zbuild = gwe_profiler::zone!(self.view_build_zones[view_index]);
        let t0 = Instant::now();
        let view = &self.views[view_index];
        let target = &self.view_targets[view_index];
        let (w, h) = (target.width, target.height);
        let aspect = w as f32 / h.max(1) as f32;
        let view_proj = view.camera.view_proj(aspect);

        // --- CSM: compute this view's cascades + upload shadow uniforms ------
        let shadow_cascade_count = match (self.shadow_settings.enabled, self.shadow_gpu.alloc) {
            (true, Some((_, casc))) => casc.clamp(1, MAX_SHADOW_CASCADES),
            _ => 0,
        };
        let shadow_source = self.shadow_source(view_index);
        if shadow_cascade_count > 0 && shadow_source == view_index {
            let sun = Vec3::from_array(self.celestial_light(self.environment).0.sun_dir);
            let shadow_cascades =
                compute_shadow_cascades(&view.camera, aspect, sun, self.shadow_settings);
            let packed = pack_shadow_uniform(&shadow_cascades, &self.shadow_settings);
            let mut scratch = [0u8; SHADOW_UNIFORM_BYTES as usize];
            write_uniform_f32(
                &*self.device,
                &self.shadow_gpu.sample_uniforms[view_index],
                &packed,
                &mut scratch,
            );
            let identity = Mat4::IDENTITY;
            for c in 0..shadow_cascade_count as usize {
                let light = shadow_cascades.cascades[c].view_proj;
                write_mat_pair(
                    &*self.device,
                    &self.shadow_gpu.world_pass_uniforms[view_index][c],
                    &light,
                    &identity,
                );
                write_mat_pair(
                    &*self.device,
                    &self.shadow_gpu.skin_pass_uniforms[view_index][c],
                    &light,
                    &identity,
                );
                if self.test_scene_active() {
                    if let Some(objs) = self.shadow_gpu.object_pass_uniforms[view_index].get(c) {
                        let mut written = 0u32;
                        for (oi, model) in self.object_models.iter().enumerate() {
                            if let Some(buf) = objs.get(oi) {
                                write_mat_pair(&*self.device, buf, &light, model);
                                written += 1;
                            }
                        }
                        self.test_scene_shadow_uniform_writes
                            .fetch_add(written, Ordering::Relaxed);
                    }
                }
                if let Some(skin) = &self.skinned {
                    if let Some(buf) = self.shadow_gpu.batch_pass_uniforms[view_index].get(c) {
                        let data = batch_pass_uniform_bytes(&light, skin.bones);
                        self.device.write_buffer(buf, 0, &data);
                    }
                }
            }
        }

        // --- sky pass: per-view inverse view-projection + camera position --
        // The wave 20B sky uniform also carries the cloud time, the sky /
        // clouds texture flags and the rotation / cloud tint of the weather.
        let mut sky_sun = None;
        if self.sky.enabled && !self.underground {
            if let Some(buf) = self.sky_gpu.uniforms.get(view_index) {
                let inv = view_proj.inverse().to_cols_array();
                let mut packed = pack_sky_uniform_ex(
                    &self.sky_for_background(),
                    &self.environment,
                    &inv,
                    view.camera.position.to_array(),
                    self.anim_time,
                    self.sky_cube_bound,
                    self.clouds_bound && self.clouds_legacy && !self.authored_sky,
                );
                // Lightning flash: brighten the sky / sun / clouds briefly.
                self.apply_sky_flash(&mut packed);
                sky_sun = Some([packed[20], packed[21], packed[22], packed[23]]);
                let clear = self.clear_weather_sky();
                packed[39] = self.sky_background_mode(clear);
                packed[51] = self.sky_horizon_mode();
                if let Some(event) = self.event_sky_params() {
                    packed[41] = 2.; // Event atlas, separate from ordinary weather cubes.
                    packed[44..48].copy_from_slice(&event);
                }
                let sample = self.sky_clock.sample().filter(|_| clear);
                if clear {
                    crate::sky::pack_atmosphere(
                        &mut packed[28..36], self.sky_clock.controls, sample.map_or(0., |s| s.night),
                    );
                }
                if let Some(sample) = sample {
                    let controls = self.sky_clock.controls;
                    // Reuse inactive legacy texture parameters in gradient mode.
                    packed[19] = sample.hour + 1.;
                    packed[27] = controls.stars;
                    packed[40] = sample.sidereal;
                    packed[41] = controls.milky;
                    packed[44] = controls.moon;
                    packed[45] = sample.phase;
                    packed[46] = self.sky_clock.palette(1. - self.sky_open(), self.rain.density);
                    packed[47] = sample.twilight(controls.twilight);
                    packed[51] = controls.twinkle;
                }
                self.device.write_buffer(buf, 0, &f32_bytes(&packed));
            }
        }
        // --- clouds: per-view `CloudUniform` (`clouds.rs`): the sky pass and
        // the cloud shadow of the scene shaders read the same values (mode,
        // layers, wind drift, time, shadow strength).
        if let Some(buf) = self.clouds_gpu.uniforms.get(view_index) {
            let weather = CloudWeather::from_weather(
                self.rain.wind_velocity,
                self.rain.wind_direction,
            );
            let mut packed = crate::clouds_profile::pack_cloud_view(
                &self.clouds,
                &self.cloud_profile,
                weather,
                self.anim_time,
                self.visual_flags & VISUAL_CLOUD_RELIEF != 0,
                self.visual_flags & VISUAL_CLOUD_VOLUME != 0,
            );
            if let Some(sun) = sky_sun {
                if self.authored_sky && self.sky_cube_bound {
                    packed[2] = 0.0;
                    packed[16] = 0.0;
                }
                self.cloud_convection.apply(&mut packed, sun);
                crate::cloud_motion::apply(&mut packed, self.cloud_profile.kind, self.sky_clock.controls);
                let lunar = self.sky_clock.sample().is_some_and(|s| s.night > 0.5);
                crate::cloud_motion::apply_lunar(&mut packed, self.sky_clock.controls.moon_shadow, lunar);
                if self.underground { packed[57] = 0.0; }
            } else {
                // A hidden sky must not leave moving cloud shadows or water reflections.
                packed[2] = 0.0;
                packed[16] = 0.0;
            }
            for channel in &mut packed[12..15] {
                *channel *= self.cloud_brightness;
            }
            self.device.write_buffer(buf, 0, &f32_bytes(&packed));
        }
        // --- rain: per-view `RainUniform` (view_proj + unused params) --------
        if self.rain_gpu.quads > 0 {
            if let Some(buf) = self.rain_gpu.uniforms.get(view_index) {
                let vp = view_proj.to_cols_array();
                let mut data = [0u8; RAIN_UNIFORM_BYTES as usize];
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                }
                self.device.write_buffer(buf, 0, &data);
            }
        }

        // --- weather effects v2: per-view FX uniform (view_proj + params) ----
        if let Some(buf) = self.fx_gpu.uniforms.get(view_index) {
            let vp = view_proj.to_cols_array();
            let mut data = [0u8; FX_UNIFORM_BYTES as usize];
            for i in 0..16 {
                data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
            }
            self.device.write_buffer(buf, 0, &data);
        }
        // --- deferred lighting: per-view LightUniform ------------------------
        if self.deferred {
            if let Some(gb) = self.gbuffer.get(view_index) {
                let inv = view_proj.inverse().to_cols_array();
                let view_mat = glam::camera::rh::view::look_at_mat4(
                    view.camera.position,
                    view.camera.target,
                    view.camera.up,
                )
                .to_cols_array();
                let cam = view.camera.position.to_array();
                let mut data = [0u8; 176];
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&inv[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&view_mat[i].to_le_bytes());
                }
                for k in 0..3 {
                    data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam[k].to_le_bytes());
                }
                for k in 0..4 {
                    data[144 + k * 4..144 + k * 4 + 4]
                        .copy_from_slice(&(self.background()[k] as f32).to_le_bytes());
                }
                data[160..164].copy_from_slice(&(w as f32).to_le_bytes());
                data[164..168].copy_from_slice(&(h as f32).to_le_bytes());
                if view_index == PRIMARY_VIEW_INDEX && (self.contact_ao || self.gtao) {
                    data[168..172].copy_from_slice(&1.0_f32.to_le_bytes());
                }
                if view_index == PRIMARY_VIEW_INDEX && self.contact_shadows {
                    data[172..176].copy_from_slice(&1.0_f32.to_le_bytes());
                    // Reuse the last static lamp slot only when unoccupied.
                    // Preserve the deployed uniform layout for other clients.
                    const START: usize = 176 + 31 * 8 * 48;
                    let blockers = self.world.as_ref().map(|w| &w.blockers);
                    if !self.local_casters.is_empty() && (self.flashlight || self.underground)
                        && blockers.is_none_or(|b| b.upload_bytes().len() <= START - 176)
                    {
                        let valid = blockers.filter(|b| b.table(&self.indoor_lamps).is_some());
                        let mut pairs = [[0.0f32; 4]; 24];
                        for (i, &feet) in self.local_casters.iter().enumerate() {
                            pairs[2*i] = feet;
                            pairs[2*i+1] = local_casters::source(feet, &self.indoor_lamps, valid);
                        }
                        let n = self.local_casters.len();
                        data[140..144].copy_from_slice(&(n as f32).to_le_bytes());
                        self.device.write_buffer(&gb.light_uniform, START as u64, bytemuck::cast_slice(&pairs[..2*n]));
                    }
                    if self.underground && self.world.as_ref().is_some_and(|world| {
                        world.blockers.table(&self.indoor_lamps).is_some()
                    }) {
                        data[172..176].copy_from_slice(&2.0_f32.to_le_bytes());
                    }
                }
                self.device.write_buffer(&gb.light_uniform, 0, &data);
            }
        }

        // `high` water: per-view depth-copy uniform (`view_proj` + inverse).
        let water_high = self.water_high_active();
        if water_high {
            if let Some(buf) = self
                .water_high
                .as_ref()
                .and_then(|wh| wh.depth_copy_uniforms.get(view_index))
            {
                let vp = view_proj.to_cols_array();
                let inv = view_proj.inverse().to_cols_array();
                let mut data = [0u8; WATER_DEPTH_UNIFORM_BYTES as usize];
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&inv[i].to_le_bytes());
                }
                self.device.write_buffer(buf, 0, &data);
            }
        }

        // --- FrameGraph for this view ---------------------------------------
        let mut fg: FrameGraph<ViewPass> = FrameGraph::new(view.name.clone());
        let depth = if self.deferred {
            // Deferred-lite renders the depth into the persistent per-view
            // G-buffer depth target: the lighting pass samples it and the sky
            // / transparent passes depth-test against it (imported, not a
            // transient of the pool).
            fg.import_texture(self.gbuffer[view_index].depth.view().clone())
        } else if water_high {
            // Forward + `high` water: the persistent sampleable depth copy
            // (the transient pool depth is render-attachment only).
            let tex = self
                .water_high
                .as_ref()
                .and_then(|wh| wh.forward_depths.get(view_index))
                .and_then(|d| d.as_ref())
                .ok_or_else(|| {
                    RhiError::Backend(format!(
                        "water high: forward depth target of view {view_index} is missing"
                    ))
                })?;
            fg.import_texture(tex.view().clone())
        } else {
            fg.create_depth_target(w, h, DEPTH_FORMAT)
        };
        let color = fg.import_texture(target.texture.view().clone());
        // `high` water: linear scene depth copy (`R32Float`) the surface
        // shader reads; imported so the bind group never changes per frame.
        let water_depth_copy = if water_high {
            self.water_high
                .as_ref()
                .and_then(|wh| wh.depth_copies.get(view_index))
                .map(|t| fg.import_texture(t.view().clone()))
        } else {
            None
        };
        // Shared depth maps are imported into both scene graphs. Their only
        // writer is a short prefix executed before either scene. The prefix
        // needs no transient textures and shares the normal encoder at hip.
        let mut shadow_graph = (self.shared_scope_csm && view_index == PRIMARY_VIEW_INDEX
            && shadow_cascade_count > 0).then(|| FrameGraph::new("primary-cascades"));
        let mut shadow_ids: Vec<crate::framegraph::ResourceId> =
            Vec::with_capacity(shadow_cascade_count as usize);
        if shadow_cascade_count > 0 {
            if let Some(maps) = self.shadow_gpu.cascade_textures.get(shadow_source) {
                let n = (shadow_cascade_count as usize).min(maps.len());
                for c in 0..n {
                    let id = fg.import_texture(maps[c].view().clone());
                    shadow_ids.push(id);
                    if shadow_source != view_index {
                        continue;
                    }
                    let (writer, id) = if let Some(graph) = &mut shadow_graph {
                        let map = graph.import_texture(maps[c].view().clone());
                        (graph, map)
                    } else {
                        (&mut fg, id)
                    };
                    writer.add_pass(PassNode {
                        name: format!("{}-shadow-{c}", view.name),
                        color: None,
                        extra_colors: Vec::new(),
                        depth: Some(PassAttachment {
                            resource: id,
                            load: AttachmentLoad::ClearDepth(1.0),
                            store: PassStore::Store,
                        }),
                        depth_write: true,
                        reads: Vec::new(),
                        writes: vec![id],
                        payload: ViewPass::Shadow {
                            view_index,
                            cascade: c as u32,
                        },
                    });
                }
            }
        }
        if self.deferred {
            let gb = &self.gbuffer[view_index];
            let g0 = fg.import_texture(gb.g0.view().clone());
            let g1 = fg.import_texture(gb.g1.view().clone());
            let g2 = fg.import_texture(gb.g2.view().clone());
            // Only visible water in the primary view needs a second HDR target.
            let snapshot = self
                .water_ssr_for_view(view_index)
                .map(|ssr| fg.import_texture(ssr.opaque.view().clone()));
            let opaque = snapshot.unwrap_or(color);
            // 1. GBuffer (`deffer`): opaque + alpha-test world batches, test
            //    objects and skinned instances write G0/G1/G2 + depth (MRT).
            fg.add_pass(PassNode {
                name: format!("{}-gbuffer", view.name),
                color: Some(PassAttachment {
                    resource: g0,
                    load: AttachmentLoad::ClearColor([0.0; 4]),
                    store: PassStore::Store,
                }),
                extra_colors: vec![
                    PassAttachment {
                        resource: g1,
                        load: AttachmentLoad::ClearColor([0.0; 4]),
                        store: PassStore::Store,
                    },
                    PassAttachment {
                        resource: g2,
                        load: AttachmentLoad::ClearColor([0.0; 4]),
                        store: PassStore::Store,
                    },
                ],
                depth: Some(PassAttachment {
                    resource: depth,
                    load: AttachmentLoad::ClearDepth(1.0),
                    store: PassStore::Store,
                }),
                depth_write: true,
                reads: Vec::new(),
                writes: vec![g0, g1, g2, depth],
                payload: ViewPass::GBuffer { view_index },
            });
            // 2. Lighting (`accum`): one full-screen triangle reads the
            //    G-buffer + depth + shadow maps and writes the HDR colour.
            let mut lighting_reads = vec![g0, g1, g2, depth];
            lighting_reads.extend_from_slice(&shadow_ids);
            fg.add_pass(PassNode {
                name: format!("{}-lighting", view.name),
                color: Some(PassAttachment {
                    resource: opaque,
                    load: AttachmentLoad::ClearColor(self.background()),
                    store: PassStore::Store,
                }),
                extra_colors: Vec::new(),
                depth: None,
                depth_write: false,
                reads: lighting_reads,
                writes: vec![opaque],
                payload: ViewPass::Lighting { view_index },
            });
            // 3. Sky: drawn over the lit HDR target (far-plane depth test).
            // The same physical depth is loaded from GBuffer (D0). A
            // distinct graph id (D1) models the version after grass writes;
            // otherwise the scheduler could place Lighting after this pass.
            let after_details = fg.import_texture(self.gbuffer[view_index].depth.view().clone());
            let mut sky_reads = shadow_ids.clone();
            sky_reads.push(depth);
            fg.add_pass(PassNode {
                name: format!("{}-sky", view.name),
                color: Some(PassAttachment {
                    resource: opaque,
                    load: AttachmentLoad::Load,
                    store: PassStore::Store,
                }),
                extra_colors: Vec::new(),
                depth: Some(PassAttachment {
                    resource: after_details,
                    load: AttachmentLoad::Load,
                    store: PassStore::Store,
                }),
                depth_write: true,
                reads: sky_reads,
                writes: vec![opaque],
                payload: ViewPass::Sky { view_index },
            });
            // Sample depth after the details pass, restoring HDR in the
            // same pass if the water reflection uses the opaque snapshot.
            let mut transparent_reads = shadow_ids;
            if let (true, Some(copy_id)) = (water_high, water_depth_copy) {
                let mut extra_colors = Vec::new();
                transparent_reads.push(copy_id);
                let mut reads = vec![after_details];
                let mut writes = vec![copy_id];
                if let Some(hdr) = snapshot {
                    reads.push(hdr);
                    writes.push(color);
                    extra_colors.push(PassAttachment {
                        resource: color,
                        load: AttachmentLoad::ClearColor(self.background()),
                        store: PassStore::Store,
                    });
                    transparent_reads.extend([hdr, g1]);
                }
                fg.add_pass(PassNode {
                    name: format!("{}-water-depth", view.name),
                    color: Some(PassAttachment {
                        resource: copy_id,
                        load: AttachmentLoad::ClearColor([0.0; 4]),
                        store: PassStore::Store,
                    }),
                    extra_colors,
                    depth: None,
                    depth_write: false,
                    reads,
                    writes,
                    payload: ViewPass::WaterDepth { view_index },
                });
            }
            // 4. Transparent forward world (alpha blend / additive) over the
            //    lit HDR target, depth read-only against the G-buffer depth.
            //    `high` water draws its surface here as well.
            fg.add_pass(PassNode {
                name: format!("{}-transparent", view.name),
                color: Some(PassAttachment {
                    resource: color,
                    load: AttachmentLoad::Load,
                    store: PassStore::Store,
                }),
                extra_colors: Vec::new(),
                depth: Some(PassAttachment {
                    resource: after_details,
                    load: AttachmentLoad::Load,
                    store: PassStore::Discard,
                }),
                depth_write: false,
                reads: transparent_reads,
                writes: vec![color],
                payload: ViewPass::Transparent { view_index },
            });
        } else {
            // Forward Scene pass; with `high` water the persistent scene
            // depth is kept (Store) so the depth copy pass can sample it.
            fg.add_pass(PassNode {
                name: format!("{}-scene", view.name),
                color: Some(PassAttachment {
                    resource: color,
                    load: AttachmentLoad::ClearColor(self.background()),
                    store: PassStore::Store,
                }),
                extra_colors: Vec::new(),
                depth: Some(PassAttachment {
                    resource: depth,
                    load: AttachmentLoad::ClearDepth(1.0),
                    store: if water_high {
                        PassStore::Store
                    } else {
                        PassStore::Discard
                    },
                }),
                depth_write: true,
                reads: shadow_ids,
                writes: vec![color, depth],
                payload: ViewPass::Scene { view_index },
            });
            if let (true, Some(copy_id)) = (water_high, water_depth_copy) {
                // 2. Depth copy (same full-screen pass as in deferred mode).
                fg.add_pass(PassNode {
                    name: format!("{}-water-depth", view.name),
                    color: Some(PassAttachment {
                        resource: copy_id,
                        load: AttachmentLoad::ClearColor([0.0; 4]),
                        store: PassStore::Store,
                    }),
                    extra_colors: Vec::new(),
                    depth: None,
                    depth_write: false,
                    reads: vec![depth],
                    writes: vec![copy_id],
                    payload: ViewPass::WaterDepth { view_index },
                });
                // 3. Water surface only (`effects\water` ranges), blended over
                //    the finished scene, depth-tested against the scene depth.
                fg.add_pass(PassNode {
                    name: format!("{}-water", view.name),
                    color: Some(PassAttachment {
                        resource: color,
                        load: AttachmentLoad::Load,
                        store: PassStore::Store,
                    }),
                    extra_colors: Vec::new(),
                    depth: Some(PassAttachment {
                        resource: depth,
                        load: AttachmentLoad::Load,
                        store: PassStore::Discard,
                    }),
                    depth_write: false,
                    reads: vec![copy_id],
                    writes: vec![color],
                    payload: ViewPass::Water { view_index },
                });
            }
        }
        if view_index == 0 {
            // Primary: HDR tone map + composite of the secondary views into
            // the LDR output target (`ldr` == the Primary scene target in
            // legacy mode, where the quads are copied over it).
            let ldr = if self.hdr {
                fg.import_texture(self.ldr_target.texture.view().clone())
            } else {
                color
            };
            fg.add_pass(PassNode {
                name: "primary-composite".to_string(),
                color: Some(PassAttachment {
                    resource: ldr,
                    load: if self.hdr {
                        AttachmentLoad::ClearColor([0.0, 0.0, 0.0, 1.0])
                    } else {
                        AttachmentLoad::Load
                    },
                    store: PassStore::Store,
                }),
                extra_colors: Vec::new(),
                depth: None,
                depth_write: false,
                reads: vec![color],
                writes: vec![ldr],
                payload: ViewPass::Composite {
                    format: OFFSCREEN_COLOR_FORMAT,
                },
            });
            // Primary: UI overlay drawn on top of the composited LDR image.
            if self.ui.frame.is_some() {
                fg.add_pass(PassNode {
                    name: "primary-ui".to_string(),
                    color: Some(PassAttachment {
                        resource: ldr,
                        load: AttachmentLoad::Load,
                        store: PassStore::Store,
                    }),
                    extra_colors: Vec::new(),
                    depth: None,
                    depth_write: false,
                    reads: Vec::new(),
                    writes: vec![ldr],
                    payload: ViewPass::Ui {
                        format: OFFSCREEN_COLOR_FORMAT,
                    },
                });
            }
        }
        let sched = fg.schedule();
        let build_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Upload per-object uniforms for this view (this view's own buffers)
        // only while the test scene is selected (plan 52 §4.2): a loaded
        // level replaces the test geometry in every pass and its uniform
        // writes.
        let vp = view_proj.to_cols_array();
        let cam_pos = self.views[view_index].camera.position.to_array();
        if self.test_scene_active() {
            for (oi, model) in self.object_models.iter().enumerate() {
                let m = model.to_cols_array();
                let mut data = [0u8; 144];
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&m[i].to_le_bytes());
                }
                // Camera position for height fog (`scene.wgsl` ObjectUniform
                // `cam_pos` at byte 128).
                for k in 0..3 {
                    data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam_pos[k].to_le_bytes());
                }
                self.device
                    .write_buffer(&self.view_objects[view_index][oi].uniform, 0, &data);
            }
            self.test_scene_uniform_writes
                .fetch_add(self.object_models.len() as u32, Ordering::Relaxed);
        }
        // World mesh: world-space vertices, so the model matrix is identity.
        if let Some(world) = &self.world {
            if let Some(uniform) = world.uniforms.get(view_index) {
                let mut data = [0u8; 144];
                let id = Mat4::IDENTITY.to_cols_array();
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&id[i].to_le_bytes());
                }
                // Camera position (PBR-lite specular view vector): world
                // uniform tail `cam_pos: vec4<f32>` at byte 128.
                let cam = self.views[view_index].camera.position.to_array();
                for k in 0..3 {
                    data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam[k].to_le_bytes());
                }
                // World-only cam_pos.w gates the shared Primary cut points.
                let primary = self.views[view_index].id == ViewId::PRIMARY;
                let mode = world_camera_mode(primary, self.visual_flags);
                data[140..144].copy_from_slice(&mode.to_le_bytes());
                self.device.write_buffer(uniform, 0, &data);
            }
        }
        // Detail objects (X-Ray `level.details`): per-view `WorldUniform`
        // with the wind time in `cam_pos.w` and a travelling gust phase.
        let period = self.weather_visual.wind_gust_period;
        let heading = self.rain.wind_direction.to_radians();
        let gust = if heading.is_finite() && self.anim_time.is_finite() {
            let (z, x) = heading.sin_cos();
            [x, z, self.weather_visual.wind_gust_factor, self.anim_time.rem_euclid(period) / period]
        } else {
            [0.0; 4]
        };
        self.details.write_view_uniform(
            &*self.device,
            view_index,
            &view_proj,
            view.camera.position,
            self.anim_time,
            gust,
        );
        // Skinned mesh: per-view view_proj (the instance model matrix lives in
        // the per-instance group 1 uniform).
        for skin in self.skinned.iter().chain(&self.skin_parts) {
            if let Some(uniform) = skin.view_uniforms.get(view_index) {
                let mut data = [0u8; 144];
                let id = Mat4::IDENTITY.to_cols_array();
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                    data[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&id[i].to_le_bytes());
                }
                // Camera position for height fog (`skinned.wgsl`
                // `SceneUniform.cam_pos` at byte 128).
                for k in 0..3 {
                    data[128 + k * 4..128 + k * 4 + 4].copy_from_slice(&cam_pos[k].to_le_bytes());
                }
                self.device.write_buffer(uniform, 0, &data);
            }
            if let Some(uniform) = skin.batch_uniforms.get(view_index) {
                let mut data = [0u8; SKIN_BATCH_UNIFORM_BYTES as usize];
                for i in 0..16 {
                    data[i * 4..i * 4 + 4].copy_from_slice(&vp[i].to_le_bytes());
                }
                data[64..68].copy_from_slice(&skin.bones.to_le_bytes());
                // Camera position for height fog (`skinned_batch.wgsl`
                // `BatchSceneUniform.cam_pos` at byte 80).
                for k in 0..3 {
                    data[80 + k * 4..80 + k * 4 + 4].copy_from_slice(&cam_pos[k].to_le_bytes());
                }
                self.device.write_buffer(uniform, 0, &data);
            }
        }
        // HUD-skinned layers (weapon / body): drawn in the Primary view only,
        // so only its scene uniform is refreshed — and only for slots that
        // have an uploaded instance (an empty layer writes nothing).
        if view_index == 0 && !self.optic_visible && self.hud_skinned.scene_draw_calls() > 0 {
            let equipment = self.equipment_camera(view.camera).view_proj(aspect);
            self.hud_skinned
                .write_primary_scene_uniform(&*self.device, &view_proj, &equipment, cam_pos);
        }

        // --- Record commands for this view ----------------------------------
        // The build zone covers the FrameGraph construction and the uniform
        // uploads; the encode zone covers command recording.
        drop(_zbuild);
        let enc_start = Instant::now();
        let _zencode = gwe_profiler::zone!(self.view_encode_zones[view_index]);
        let mut encoder = self.device.begin_encoder(&view.name)?;
        if self.deferred && view_index == PRIMARY_VIEW_INDEX {
            self.record_local_maps(&mut *encoder);
        }
        let gpu_base = if self.gpu_timers.is_some() {
            Some(view_index as u32 * GPU_SLOTS_PER_VIEW)
        } else {
            None
        };
        let mut submitted = Vec::new();
        let mut shadow_prefix = None;
        let mut scene_base = gpu_base;
        if let Some(graph) = shadow_graph {
            if self.view_active(1) {
                let mut prefix = self.device.begin_encoder("primary-cascades")?;
                submitted = self.execute_graph(&graph, &mut *prefix, gpu_base)?;
                shadow_prefix = Some(prefix.finish()?);
            } else {
                submitted = self.execute_graph(&graph, &mut *encoder, gpu_base)?;
            }
            scene_base = gpu_base.map(|base| base + shadow_cascade_count + 1);
        }
        // Opaque draws and Hi-Z depend on each other on the GPU only. Encode
        // them concurrently, then submit both buffers in dependency order.
        // Restrict this to one view and imported MRTs: no transient or scope
        // texture can cross this split. Keep one timestamp interval for both.
        let pool = self.encode_pool.as_ref().filter(|_| {
            self.parallel_encode && self.crowd_hiz_enabled && self.views.len() == 1
                && self.last_draw_hint >= 256 && shadow_prefix.is_none()
                && sched.order.first().is_some_and(|&i| {
                    let pass = &fg.passes()[i];
                    matches!(pass.payload, ViewPass::GBuffer { .. })
                        && pass.writes.iter().all(|&id| fg.imported_view(id).is_some())
                })
                && self.use_crowd_hiz(view_index)
        });
        let (scene, commands) = if let Some(pool) = pool {
            let (prefix, tail) = pool.install(|| rayon::join(
                || -> Result<_, RhiError> {
                    let stats = self.execute_graph_with_schedule(
                        &fg, &sched, &mut *encoder, scene_base, Recording::OpaquePrefix,
                    )?;
                    Ok((stats, encoder.finish()?))
                },
                || -> Result<_, RhiError> {
                    let mut tail = self.device.begin_encoder("crowd-and-lighting")?;
                    let stats = self.execute_graph_with_schedule(
                        &fg, &sched, &mut *tail, scene_base, Recording::AfterOpaque,
                    )?;
                    Ok((stats, tail.finish()?))
                },
            ));
            let (mut stats, prefix) = prefix?;
            let (rest, commands) = tail?;
            shadow_prefix = Some(prefix);
            stats.extend(rest);
            (stats, commands)
        } else {
            let stats = self.execute_graph_with_schedule(&fg, &sched, &mut *encoder, scene_base, Recording::Full)?;
            (stats, encoder.finish()?)
        };
        if submitted.is_empty() {
            submitted = scene;
        } else {
            submitted.extend(scene);
        }
        let counts = if submitted.is_empty() {
            self.count_view_draws(view_index)
        } else {
            let mut counts = ViewDrawCounts::default();
            for pass in &submitted {
                pass.accumulate(&mut counts);
            }
            counts
        };
        let encode_ms = enc_start.elapsed().as_secs_f64() * 1000.0;

        Ok(ViewEncoded {
            submitted,
            view_index,
            id: view.id,
            commands,
            shadow_prefix,
            build_ms,
            encode_ms,
            draw_calls: counts.total,
            shadow_draw_calls: counts.shadow_draw_calls,
            shadow_triangles: counts.shadow_triangles,
        })
    }

    /// Number of draw calls one view records: test-scene objects, world
    /// material batches, skinned instances, shadow depth passes (when
    /// enabled) and (Primary only) the composite quads of the secondary views.
    #[cfg(test)]
    fn count_view_draw_calls(&self, view_index: usize) -> u32 {
        self.count_view_draws(view_index).total
    }

    /// Single-pass draw statistics of one view: scene / compositing draws plus
    /// the per-cascade shadow draw calls and triangles from the same walk over
    /// the prepared lists (plan 92 R3: the shadow commands are not recounted
    /// in a second pass and the opaque filter is not recomputed per cascade).
    fn count_view_draws(&self, view_index: usize) -> ViewDrawCounts {
        let mut n = if self.test_scene_active() {
            self.view_objects
                .get(view_index)
                .map_or(0, |v| v.len() as u32)
        } else {
            0
        };
        if let Some(world) = &self.world {
            if world.view_bind_groups.get(view_index).is_some() {
                // Culled views draw only their visible ranges (possibly none);
                // a list of a stale world generation falls back to all batches.
                let draws = match self.world_view_list(view_index) {
                    Some(list) => list.len() as u32,
                    None => world.batches.len() as u32,
                };
                n = n.saturating_add(draws + u32::from(self.snow_mesh.draws(view_index)));
            }
        }
        n = n.saturating_add(self.details.draw_calls(view_index));
        for skin in self.skinned.iter().chain(&self.skin_parts) {
            if skin.view_bind_groups.get(view_index).is_some() {
                n = n.saturating_add(skin.instance_bind_groups.len() as u32);
            }
            if self
                .skinned
                .as_ref()
                .is_some_and(|s| s.batch_instances_count > 0)
            {
                n = n.saturating_add(skin.geometry.draws(view_index, 0).len() as u32);
            }
        }
        if view_index == 0 {
            n = n.saturating_add(self.insert_quads.len() as u32);
            // HUD-skinned layers: one draw call per layer with an instance.
            n = n.saturating_add(if self.optic_visible {
                1 // The fixed reticle replaces the HUD geometry.
            } else {
                self.hud_skinned.scene_draw_calls() + self.lens_draws()
            });
            if self.hdr {
                // One tone mapping quad per insert quad of the HDR Primary
                // scene (full screen + secondary view insets).
                n = n.saturating_add(self.tonemap_quads.len() as u32);
            }
            if let Some(ui) = &self.ui.frame {
                n = n.saturating_add(ui.cmds.len() as u32);
            }
        }
        if self.sky.enabled && !self.underground {
            // Procedural sky triangle at the end of the Scene pass.
            n = n.saturating_add(1);
        }
        if self.rain_gpu.quads > 0 && self.rain_gpu.bind_groups.get(view_index).is_some() {
            // Rain streaks: one indexed draw call in the transparent pass.
            n = n.saturating_add(1);
        }
        if self.fx_gpu.view_quads.get(view_index).copied().unwrap_or(0) > 0 {
            // Weather effects (bolt / flares): one additive indexed draw call.
            n = n.saturating_add(1);
        }
        if let Some(&quads) = self.bullet_fx_gpu.view_quads.get(view_index) {
            let dust = self.bullet_fx_gpu.dust_quads[view_index];
            n = n.saturating_add(u32::from(quads > dust) + u32::from(dust > 0));
        }
        if self.dot_for_view(view_index).is_some() {
            // Laser dot glow: one additive indexed draw call in the Primary
            // Scene / Transparent pass (Primary only).
            n = n.saturating_add(1);
        }
        if self.deferred {
            // Deferred-lite: the full-screen lighting pass is one extra draw
            // call per view (the scene geometry / sky draw calls are the same
            // as in forward mode: opaque and transparent batches are split
            // across the GBuffer and Transparent passes).
            n = n.saturating_add(1);
        }
        let (shadow_draw_calls, shadow_triangles) =
            if self.shadow_settings.enabled && self.shadow_gpu.alloc.is_some()
                && self.shadow_source(view_index) == view_index {
                self.view_shadow_counts(view_index)
            } else {
                (0, 0)
            };
        ViewDrawCounts {
            total: n.saturating_add(shadow_draw_calls),
            shadow_draw_calls,
            shadow_triangles,
        }
    }

    /// Visible range list of `view_index`, only when resolved against the
    /// current world generation (a stale list is treated as absent).
    fn world_view_list(&self, view_index: usize) -> Option<&ResolvedList> {
        let world = self.world.as_ref()?;
        let list = world.view_ranges.get(view_index)?.as_ref()?;
        list.is_current(&world.resolver).then_some(list)
    }

    /// World caster range list of one cascade of `view_index`, when the app
    /// supplied a per-cascade list for the current world generation
    /// (`set_world_shadow_ranges` / `set_world_shadow_cascades`).
    fn world_shadow_ranges(
        &self,
        view_index: usize,
        cascade: usize,
    ) -> Option<&ResolvedList> {
        let world = self.world.as_ref()?;
        let list = world
            .shadow_ranges
            .get(view_index)?
            .get(cascade)?
            .as_ref()?;
        list.is_current(&world.resolver).then_some(list)
    }

    /// Shadow draw calls and triangles (rasterized twice: cull is off) the
    /// shadow passes of `view_index` process over all cascades in one walk:
    /// test-scene objects, the opaque world ranges of each cascade (the
    /// per-cascade caster list when set, else the conservative fallback of all
    /// opaque world batches), skinned instances, the batched skinned mesh and
    /// the opt-in HUD-skinned casters.
    fn view_shadow_counts(&self, view_index: usize) -> (u32, u64) {
        let cascades = if self.shadow_settings.enabled {
            self.shadow_settings.cascades.clamp(1, MAX_SHADOW_CASCADES)
        } else {
            0
        };
        if cascades == 0 {
            return (0, 0);
        }
        let objects = if self.test_scene_active() {
            self.view_objects
                .get(view_index)
                .map_or(0, |v| v.len() as u32)
        } else {
            0
        };
        let object_tris = objects as u64 * (self.index_count as u64 / 3);
        // HUD-skinned shadow casters: opt-in per layer, Primary cascades only.
        let hud_casters = if view_index == 0 {
            self.hud_skinned.shadow_draw_calls()
        } else {
            0
        };
        let hud_tris = if view_index == 0 {
            self.hud_skinned.shadow_triangles()
        } else {
            0
        };
        let mut total_draws = 0u32;
        let mut total_tris = 0u64;
        for c in 0..cascades {
            let (world_draws, world_tris) = self
                .world
                .as_ref()
                .filter(|w| w.view_bind_groups.get(view_index).is_some())
                .map_or((0u32, 0u64), |w| {
                    match self.world_shadow_ranges(view_index, c as usize) {
                        Some(list) => (
                            list.opaque_count() as u32,
                            list.opaque_indices_total() / 3,
                        ),
                        None => {
                            // Conservative fallback: all opaque world batches
                            // (a caster outside the camera view still casts).
                            let mut draws = 0u32;
                            let mut tris = 0u64;
                            for b in &w.batches {
                                if w.materials
                                    .get(b.material as usize)
                                    .is_some_and(|m| !m.blend.is_transparent())
                                {
                                    draws += 1;
                                    tris += b.index_count as u64 / 3;
                                }
                            }
                            (draws, tris)
                        }
                    }
                });
            let mut skin_draws = 0;
            let mut skin_tris = 0;
            for skin in self.skinned.iter().chain(&self.skin_parts) {
                skin_draws += skin.instance_bind_groups.len() as u32;
                skin_tris += skin.instance_bind_groups.len() as u64 * (skin.index_count as u64 / 3);
                if self
                    .skinned
                    .as_ref()
                    .is_some_and(|s| s.batch_instances_count > 0)
                {
                    for d in skin.geometry.draws(view_index, c as usize + 1) {
                        skin_draws += 1;
                        skin_tris += (d.indices.len() / 3) as u64 * d.instances.len() as u64;
                    }
                }
            }
            total_draws =
                total_draws.saturating_add(objects + world_draws + skin_draws + hud_casters);
            total_tris += object_tris + world_tris + skin_tris + hud_tris;
        }
        (total_draws, total_tris)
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
        gpu_base: Option<u32>,
    ) -> Result<Vec<PassGeometry>, RhiError> {
        let sched = fg.schedule();
        self.execute_graph_with_schedule(fg, &sched, encoder, gpu_base, Recording::Full)
    }

    /// Executes a scheduled graph. When `gpu_base` is `Some(base)` and GPU
    /// timers exist, a timestamp mark is written at `base` before the first
    /// pass and at `base + 1 + pass_index` after every pass, so each pass `i`
    /// spans marks `base + i` .. `base + i + 1`.
    fn execute_graph_with_schedule(
        &self,
        fg: &FrameGraph<ViewPass>,
        sched: &crate::framegraph::Schedule,
        encoder: &mut dyn CommandEncoder,
        gpu_base: Option<u32>,
        recording: Recording,
    ) -> Result<Vec<PassGeometry>, RhiError> {
        let gpu_base = gpu_base.filter(|&base| {
            let capacity = if base == self.present_mark_base {
                GPU_PRESENT_SLOTS
            } else {
                GPU_SLOTS_PER_VIEW
            };
            // Never overwrite another view's start mark, even in release.
            let offset = if base == self.present_mark_base { 0 } else { base % GPU_SLOTS_PER_VIEW };
            self.gpu_timers.is_some() && sched.order.len() < (capacity - offset) as usize
        });
        if let (Some(base), Some(timers)) = (gpu_base, self.gpu_timers.as_ref()) {
            if recording != Recording::AfterOpaque { encoder.write_timestamp(timers, base); }
        }
        let measure = gwe_profiler::mode().collects_metrics();
        let mut submitted = if measure {
            Vec::with_capacity(sched.order.len())
        } else {
            Vec::new()
        };
        let mut transients: HashMap<u32, TextureResource> = HashMap::new();
        for (order_idx, &pass_idx) in sched.order.iter().enumerate() {
            let pass = &fg.passes()[pass_idx];
            // Charge the volume prepass and its composite to the same GPU
            // interval, including when opaque work uses a separate encoder.
            if matches!(pass.payload, ViewPass::Scene { view_index: PRIMARY_VIEW_INDEX }
                | ViewPass::Sky { view_index: PRIMARY_VIEW_INDEX })
            {
                if let Some(history) = &self.cloud_history {
                    history.record(encoder, &self.sky_gpu.bind_groups[PRIMARY_VIEW_INDEX]);
                }
            }
            let dust_view = match pass.payload {
                ViewPass::Scene { view_index } | ViewPass::Transparent { view_index }
                    if self.bullet_fx_gpu.dust_quads[view_index] > 0 => Some(view_index),
                _ => None,
            };
            // Acquire transient resources whose lifetime starts here.
            for rid in 0..fg.resource_count() {
                if let Some((first, _)) = sched.lifetimes[rid] {
                    if first == order_idx {
                        let kind = fg.resource_kind(crate::framegraph::ResourceId(rid as u32));
                        if matches!(kind, ResourceKind::TransientColor { .. } | ResourceKind::TransientDepth { .. }) {
                            let tex = self.pool.acquire_for_pass(
                                &*self.device, kind, dust_view.is_some(),
                            )?;
                            transients.insert(rid as u32, tex);
                        }
                    }
                }
            }

            let color_view = match &pass.color {
                Some(att) => Some(self.resolve_view(fg, &transients, att.resource).ok_or_else(
                    || RhiError::Backend(format!("pass '{}': color resource is not available", pass.name)),
                )?),
                None => None,
            };
            let extra_views: Vec<TextureView> = {
                let mut views = Vec::with_capacity(pass.extra_colors.len());
                for att in &pass.extra_colors {
                    let view = self.resolve_view(fg, &transients, att.resource).ok_or_else(|| {
                        RhiError::Backend(format!(
                            "pass '{}': extra colour resource is not available",
                            pass.name
                        ))
                    })?;
                    views.push(view);
                }
                views
            };
            let depth_view = match &pass.depth {
                Some(att) => Some(self.resolve_view(fg, &transients, att.resource).ok_or_else(
                    || RhiError::Backend(format!("pass '{}': depth resource is not available", pass.name)),
                )?),
                None => None,
            };
            let color_load = |load: AttachmentLoad| -> LoadOpColor {
                match load {
                    AttachmentLoad::Load => LoadOpColor::Load,
                    AttachmentLoad::ClearColor(c) => LoadOpColor::Clear(rhi::Color {
                        r: c[0],
                        g: c[1],
                        b: c[2],
                        a: c[3],
                    }),
                    AttachmentLoad::ClearDepth(_) => LoadOpColor::Load,
                }
            };
            let to_store = |store: PassStore| -> StoreOp {
                match store {
                    PassStore::Store => StoreOp::Store,
                    PassStore::Discard => StoreOp::Discard,
                }
            };

            let mut desc = RenderPassDesc {
                label: pass.name.as_str(),
                colors: Vec::new(),
                depth: None,
            };
            if let (Some(att), Some(view)) = (&pass.color, &color_view) {
                desc.colors.push(ColorAttachment {
                    view,
                    load: color_load(att.load),
                    store: to_store(att.store),
                });
            }
            // MRT: extra colour attachments follow the primary one in order.
            for (att, view) in pass.extra_colors.iter().zip(extra_views.iter()) {
                desc.colors.push(ColorAttachment {
                    view,
                    load: color_load(att.load),
                    store: to_store(att.store),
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
                    store: if dust_view.is_some() { StoreOp::Store } else { to_store(att.store) },
                });
            }

            if matches!(&pass.payload, ViewPass::Lighting { view_index } if *view_index == PRIMARY_VIEW_INDEX) {
                self.record_ray_gather(encoder);
            }
            let mut begin = |record: &mut dyn FnMut(&mut dyn RenderPassEncoder)| {
                if measure {
                    let mut stats = PassGeometry::new(&pass.payload);
                    encoder.begin_render_pass(&desc, &mut |inner| {
                        record(&mut submission::MeasuredPass {
                            renderer: self, inner, stats: &mut stats, category: 5,
                        });
                    });
                    submitted.push(stats);
                } else {
                    encoder.begin_render_pass(&desc, record);
                }
            };
            match &pass.payload {
                ViewPass::Shadow {
                    view_index: vi,
                    cascade,
                } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/shadow");
                    let (vi, cascade) = (*vi, *cascade as usize);
                    begin(&mut |pe| {
                        self.record_shadow(pe, vi, cascade)
                    });
                }
                ViewPass::Scene { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/scene");
                    let vi = *vi;
                    begin(&mut |pe| self.record_scene(pe, vi));
                }
                ViewPass::GBuffer { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/gbuffer");
                    let vi = *vi;
                    let split = self.crowd_hiz_enabled && self.use_crowd_hiz(vi);
                    if recording != Recording::AfterOpaque {
                        begin(&mut |pe| {
                            self.record_gbuffer(pe, vi);
                            if !split { self.record_crowd_gbuffer(pe, vi, None); }
                        });
                        if recording == Recording::OpaquePrefix { return Ok(submitted); }
                    }
                    if split {
                        drop(begin);
                        let args = self.crowd_indirect(vi, encoder)?;
                        for color in &mut desc.colors { color.load = LoadOpColor::Load; }
                        if let Some(depth) = &mut desc.depth { depth.load = LoadOpDepth::Load; }
                        encoder.begin_render_pass(&desc, &mut |pe| self.record_crowd_gbuffer(pe, vi, args.as_ref()));
                    }
                }
                ViewPass::Lighting { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/lighting");
                    let vi = *vi;
                    begin(&mut |pe| self.record_lighting(pe, vi));
                }
                ViewPass::Sky { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/sky");
                    let vi = *vi;
                    begin(&mut |pe| self.record_sky(pe, vi));
                }
                ViewPass::Transparent { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/transparent");
                    let vi = *vi;
                    begin(&mut |pe| self.record_transparent(pe, vi));
                }
                ViewPass::WaterDepth { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/water_depth");
                    let vi = *vi;
                    begin(&mut |pe| self.record_water_depth(pe, vi));
                }
                ViewPass::Water { view_index: vi } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/water");
                    let vi = *vi;
                    begin(&mut |pe| self.record_water(pe, vi));
                }
                ViewPass::Composite { format } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/composite");
                    let format = *format;
                    begin(&mut |pe| self.record_insert_quads(pe, format));
                }
                ViewPass::Present { format } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/present");
                    let format = *format;
                    begin(&mut |pe| self.record_present(pe, format));
                }
                ViewPass::Ui { format: _ } => {
                    let _z = gwe_profiler::tracy_zone!("render/pass/ui");
                    begin(&mut |pe| self.record_ui(pe));
                }
            }

            // Finish the same logical scene/transparent node before releasing its
            // attachments. The RHI cannot sample an attached depth texture.
            if let Some(vi) = dust_view {
                let depth = depth_view.as_ref().expect("scene and transparent passes require depth");
                let bg = self.device.create_bind_group(&BindGroupDesc {
                    label: "dust-depth".to_string(),
                    layout: self.dust_depth_layout.clone(),
                    entries: vec![BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(depth.clone()),
                    }],
                })?;
                let dust_desc = RenderPassDesc {
                    label: "bullet-dust",
                    colors: vec![ColorAttachment {
                        view: color_view.as_ref().expect("scene color"),
                        load: LoadOpColor::Load,
                        store: StoreOp::Store,
                    }],
                    depth: None,
                };
                encoder.begin_render_pass(&dust_desc, &mut |inner| {
                    if let Some(stats) = submitted.last_mut() {
                        self.record_dust(&mut submission::MeasuredPass {
                            renderer: self, inner, stats, category: 5,
                        }, vi, &bg);
                    } else {
                        self.record_dust(inner, vi, &bg);
                    }
                });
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

            // End mark of this pass: `base + 1 + order_idx`.
            if let (Some(base), Some(timers)) = (gpu_base, self.gpu_timers.as_ref()) {
                encoder.write_timestamp(timers, base + 1 + order_idx as u32);
            }
        }
        Ok(submitted)
    }

    /// Draws one world material range of the scene pass: switches the
    /// pipeline (opaque / alpha blend / additive) and the material bind group
    /// only when they change, and skips range whose material belongs to the
    /// other pass (opaque vs transparent).
    #[allow(clippy::too_many_arguments)]
    fn draw_world_range(
        &self,
        pe: &mut dyn RenderPassEncoder,
        world: &WorldGpu,
        view_index: usize,
        transparent_pass: bool,
        bound_pipeline: &mut u8,
        bound_material: &mut u32,
        index_start: u32,
        index_count: u32,
        material: u32,
    ) {
        let Some(m) = world.materials.get(material as usize) else {
            return;
        };
        if m.blend.is_transparent() != transparent_pass {
            return;
        }
        // 3 = X-Ray water shader (`--water xray`, wave 20B), 4 = GWE water
        // v2 (`--water high`); otherwise the blend mode decides.
        let code: u8 = match m.blend {
            WorldBlendMode::Opaque | WorldBlendMode::AlphaTest => 0,
            WorldBlendMode::AlphaBlend if m.water && self.water_enabled => {
                if self.water_high_active() {
                    if !self.deferred {
                        // Forward: the `high` water surface is drawn in its
                        // own pass (`record_water`) after the depth copy.
                        return;
                    }
                    4
                } else {
                    3
                }
            }
            WorldBlendMode::AlphaBlend => 1,
            WorldBlendMode::Additive => 2,
        };
        if code != *bound_pipeline {
            // Use the live lighting group. Budget changes select an existing
            // pipeline without reallocating either the snapshot or the TLAS.
            let ray = if code == 4 && self.ray_budget > 0. && self.water_rt_requested() {
                self.water_ssr_for_view(view_index).and_then(|ssr| ssr.ray.as_ref())
                    .zip(world.rays.as_ref())
            } else { None };
            let pipeline = match code {
                0 => &self.world_pipeline,
                1 => &self.world_blend_pipeline,
                3 => &self.water_pipeline,
                4 => match self.water_high.as_ref() {
                    Some(wh) => match ray {
                        Some((rt, _)) => &rt.pipeline,
                        None => self.water_ssr_for_view(view_index)
                            .map_or(&wh.pipeline, |ssr| &ssr.pipelines.pipeline),
                    },
                    None => return,
                },
                _ => &self.world_additive_pipeline,
            };
            pe.set_pipeline(pipeline);
            if *bound_pipeline == 4 && self.water_ssr_for_view(view_index).is_some() {
                if let Some(bg) = self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index)) {
                    pe.set_bind_group(2, bg, &[]);
                }
            }
            if code == 3 {
                // Water group: uniform + sky atlas + `water_normal`.
                pe.set_bind_group(3, &self.water_bind_group, &[]);
            } else if code == 4 {
                // `high` water group: uniform + sky + normal + depth copy.
                match self
                    .water_high
                    .as_ref()
                    .and_then(|wh| wh.water_bind_groups.get(view_index))
                {
                    Some(bg) => {
                        let group = if let Some((rt, (_, scene, _))) = ray {
                            pe.set_bind_group(2, scene, &[]);
                            &rt.group
                        } else if let Some(ssr) = self.water_ssr_for_view(view_index) {
                            pe.set_bind_group(2, &ssr.clouds, &[]);
                            &ssr.water_group
                        } else { bg };
                        pe.set_bind_group(3, group, &[]);
                    }
                    None => return,
                }
            }
            *bound_pipeline = code;
        }
        if material != *bound_material {
            pe.set_bind_group(1, &m.bind_group, &[]);
            *bound_material = material;
        }
        if code == 4 {
            self.draw_water_range(pe, world, index_start, index_count);
        } else {
            pe.draw_indexed(index_start..index_start + index_count, 0, 0..1);
        }
    }

    /// Records one world pass of the scene for `view_index`: opaque
    /// (`transparent_pass == false`: opaque + alpha-test, depth write) or
    /// transparent (alpha blend / additive, no depth write). Bound buffers and
    /// bind groups are set here, so both passes can be interleaved with the
    /// skinned object pass (opaque world → skinned → transparent world).
    fn record_world_pass(
        &self,
        pe: &mut dyn RenderPassEncoder,
        view_index: usize,
        transparent_pass: bool,
    ) {
        let Some(world) = &self.world else {
            return;
        };
        let Some(bg0) = world.view_bind_groups.get(view_index) else {
            return;
        };
        pe.set_bind_group(0, bg0, &[]);
        if let Some(sbg) = self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index)) {
            pe.set_bind_group(2, sbg, &[]);
        }
        if !transparent_pass {
            self.snow_mesh.record(pe, view_index, bg0);
        }
        pe.set_vertex_buffer(0, &world.vb, 0);
        pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
        // A view with a culled range list draws exactly its pass-partitioned
        // ranges (in the order the app sorted them); a view without one draws
        // every material batch. The pass partition was computed once when the
        // list was set (plan 92 R2).
        let mut bound_pipeline = u8::MAX;
        let mut bound_material = u32::MAX;
        if let Some(list) = self.world_view_list(view_index) {
            let ids = if transparent_pass {
                list.transparent_indices()
            } else {
                list.opaque_indices()
            };
            for &i in ids {
                let r = &list.ranges()[i as usize];
                self.draw_world_range(
                    pe,
                    world,
                    view_index,
                    transparent_pass,
                    &mut bound_pipeline,
                    &mut bound_material,
                    r.index_start,
                    r.index_count,
                    r.material,
                );
            }
        } else {
            for batch in &world.batches {
                self.draw_world_range(
                    pe,
                    world,
                    view_index,
                    transparent_pass,
                    &mut bound_pipeline,
                    &mut bound_material,
                    batch.index_start,
                    batch.index_count,
                    batch.material,
                );
            }
        }
    }

    fn record_scene(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let shadow_bg = self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index));
        if self.test_scene_active() {
            pe.set_pipeline(&self.scene_pipeline);
            pe.set_vertex_buffer(0, &self.mesh_vb, 0);
            pe.set_index_buffer(&self.mesh_ib, IndexFormat::Uint32, 0);
            let objects = &self.view_objects[view_index];
            for obj in objects.iter() {
                pe.set_bind_group(0, &obj.bind_group, &[]);
                if let Some(sbg) = shadow_bg {
                    pe.set_bind_group(1, sbg, &[]);
                }
                pe.draw_indexed(0..self.index_count, 0, 0..1);
            }
            self.test_scene_scene_draws
                .fetch_add(objects.len() as u32, Ordering::Relaxed);
        }
        // Opaque world (opaque + alpha-test) first; transparent world
        // materials are recorded after the skinned objects below so water /
        // glass blend over them too.
        self.record_world_pass(pe, view_index, false);
        // Detail objects (grass / clutter): opaque alpha-tested instances with
        // depth test + write, drawn after the opaque world batches.
        self.details.record(pe, view_index, shadow_bg);
        // Skinned instances: GPU vertex skinning, one bind group per instance
        // (group 0 = this view, group 1 = instance transform + bone palette).
        for skin in self.skinned.iter().chain(&self.skin_parts) {
            if let Some(bg0) = skin.view_bind_groups.get(view_index) {
                if !skin.instance_bind_groups.is_empty() {
                    pe.set_pipeline(&self.skin_pipeline);
                    pe.set_vertex_buffer(0, &skin.vb, 0);
                    pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, bg0, &[]);
                    if let Some(sbg) = shadow_bg {
                        pe.set_bind_group(2, sbg, &[]);
                    }
                    for bg1 in &skin.instance_bind_groups {
                        pe.set_bind_group(1, bg1, &[]);
                        pe.draw_indexed(0..skin.index_count, 0, 0..1);
                    }
                }
                let draws = skin.geometry.draws(view_index, 0);
                if !draws.is_empty()
                    && self
                        .skinned
                        .as_ref()
                        .is_some_and(|s| s.batch_instances_count > 0)
                {
                    if let (Some(bg0), Some(bg1)) = (
                        skin.batch_view_bind_groups.get(view_index),
                        self.skinned
                            .as_ref()
                            .and_then(|s| s.batch_bind_group.as_ref()),
                    ) {
                        pe.set_pipeline(&self.skin_batch_pipeline);
                        pe.set_vertex_buffer(0, &skin.vb, 0);
                        pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                        pe.set_bind_group(0, bg0, &[]);
                        pe.set_bind_group(1, bg1, &[]);
                        if let Some(sbg) = shadow_bg {
                            pe.set_bind_group(2, sbg, &[]);
                        }
                        // One draw per nonempty LOD.
                        for d in draws {
                            pe.draw_indexed(d.indices.clone(), 0, d.instances.clone());
                        }
                    }
                }
            }
        }
        // HUD-skinned layers (weapon viewmodel / player body): Primary view
        // only, after the regular skinned objects and before the transparent
        // world materials, through the same `skin_pipeline` / `skinned.wgsl`
        // (group 0 = layer albedo + env, group 1 = instance, group 2 = CSM).
        if view_index == 0 && !self.optic_visible {
            self.hud_skinned
                .record_scene(pe, &self.skin_pipeline, shadow_bg);
        }
        // Transparent world materials (alpha blend / additive, no depth
        // write) blend over the finished opaque world and skinned objects.
        self.record_world_pass(pe, view_index, true);
        // Procedural sky last: z = 1.0 with a LessEqual depth test and no
        // depth write reaches only pixels that keep the cleared far depth, so
        // geometry always covers it and closed levels stay unaffected.
        if self.sky.enabled && !self.underground {
            if let Some(bg) = self.sky_gpu.bind_groups.get(view_index) {
                self.bind_sky_pipeline(pe, view_index);
                pe.set_bind_group(0, bg, &[]);
                pe.draw(0..3, 0..1);
            }
        }
        // Rain + weather effects last: drawn after the sky so the far-plane
        // sky triangle does not overwrite the streaks blended over it; the
        // lightning bolt / flares blend additively on top.
        self.record_rain(pe, view_index);
        self.record_weather_fx(pe, view_index);
        // Bullet visual FX (tracers, muzzle flashes, impacts) last, additive
        // over the finished scene, depth-tested (no depth write).
        self.record_bullet_fx(pe, view_index);
        // Laser dot glow (Primary and gameplay lens): one more additive draw call after
        // the bullet FX, same pipeline / depth test.
        self.record_laser_dot(pe, view_index);
        self.record_scope_material(pe, view_index);
    }

    /// Records the deferred-lite GBuffer pass (`deffer`) of `view_index`:
    /// test-scene objects, opaque + alpha-test world batches and skinned
    /// instances write G0/G1/G2 and the depth buffer. Transparent world
    /// materials are not drawn here (they stay in the forward Transparent
    /// pass).
    fn record_gbuffer(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let Some(pipes) = &self.gbuffer_pipelines else {
            return;
        };
        // Test-scene objects (no shadow bind group: the G-buffer has no
        // shadow sampling); only while the test scene is selected (plan 52
        // §4.2 — a loaded level replaces it in the deferred pass too).
        if self.test_scene_active() {
            pe.set_pipeline(&pipes.scene);
            pe.set_vertex_buffer(0, &self.mesh_vb, 0);
            pe.set_index_buffer(&self.mesh_ib, IndexFormat::Uint32, 0);
            if let Some(objects) = self.view_objects.get(view_index) {
                for obj in objects {
                    pe.set_bind_group(0, &obj.bind_group, &[]);
                    pe.draw_indexed(0..self.index_count, 0, 0..1);
                }
                self.test_scene_scene_draws
                    .fetch_add(objects.len() as u32, Ordering::Relaxed);
            }
        }
        // Opaque + alpha-test world batches (same range order as forward).
        self.record_world_pass_gbuffer(pe, view_index);
    }

    fn record_crowd_gbuffer(&self, pe: &mut dyn RenderPassEncoder, view_index: usize, args: Option<&(Buffer, BindGroup)>) {
        let Some(pipes) = &self.gbuffer_pipelines else { return; };
        let mut offset = 0;
        // Skinned instances, same draw order as the forward scene pass.
        for skin in self.skinned.iter().chain(&self.skin_parts) {
            if let Some(bg0) = skin.view_bind_groups.get(view_index) {
                if !skin.instance_bind_groups.is_empty() {
                    pe.set_pipeline(&pipes.skin);
                    pe.set_vertex_buffer(0, &skin.vb, 0);
                    pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, bg0, &[]);
                    for bg1 in &skin.instance_bind_groups {
                        pe.set_bind_group(1, bg1, &[]);
                        pe.draw_indexed(0..skin.index_count, 0, 0..1);
                    }
                }
            }
            let draws = skin.geometry.draws(view_index, 0);
            if !draws.is_empty()
                && self
                    .skinned
                    .as_ref()
                    .is_some_and(|s| s.batch_instances_count > 0)
            {
                if let (Some(bg0), Some(bg1)) = (
                    skin.batch_view_bind_groups.get(view_index),
                    self.skinned
                        .as_ref()
                        .and_then(|s| s.batch_bind_group.as_ref()),
                ) {
                    pe.set_pipeline(&pipes.skin_batch);
                    pe.set_vertex_buffer(0, &skin.vb, 0);
                    pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, bg0, &[]);
                    let compact = args.map_or(bg1, |(_, group)| group);
                    pe.set_bind_group(1, compact, &[]);
                    for d in draws {
                        if let Some((args, _)) = args {
                            for index in d.instances.clone().step_by(64) {
                                let count = (d.instances.end - index).min(64);
                                if pe.draw_indexed_indirect(args, offset).is_err() {
                                    pe.set_bind_group(1, bg1, &[]);
                                    pe.draw_indexed(d.indices.clone(), 0, index..index+count);
                                    pe.set_bind_group(1, compact, &[]);
                                }
                                offset += 44 * u64::from(count);
                            }
                        } else {
                            pe.draw_indexed(d.indices.clone(), 0, d.instances.clone());
                        }
                    }
                }
            }
        }
        // HUD-skinned layers: Primary only, after the regular skinned objects.
        // The G-buffer pipeline has no CSM group (group 2); the deferred
        // lighting pass shades the written G-buffer with the world's
        // environment, weather and shadows like any other opaque object.
        if view_index == 0 && !self.optic_visible {
            self.hud_skinned.record_scene(pe, &pipes.skin, None);
        }
    }

    /// Draws the opaque + alpha-test world batches of `view_index` through the
    /// GBuffer pipeline; transparent materials are skipped (they belong to the
    /// forward Transparent pass).
    fn record_world_pass_gbuffer(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let Some(world) = &self.world else {
            return;
        };
        let Some(pipes) = &self.gbuffer_pipelines else {
            return;
        };
        let Some(bg0) = world.view_bind_groups.get(view_index) else {
            return;
        };
        self.snow_mesh.record(pe, view_index, bg0);
        pe.set_pipeline(&pipes.world);
        pe.set_vertex_buffer(0, &world.vb, 0);
        pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
        pe.set_bind_group(0, bg0, &[]);
        let mut bound_material = u32::MAX;
        let list = self.world_view_list(view_index);
        if let Some(list) = list {
            for i in 0..list.opaque_count() {
                let r = list.opaque_range(i);
                let Some(m) = world.materials.get(r.material as usize) else {
                    continue;
                };
                if r.material != bound_material {
                    pe.set_bind_group(1, &m.bind_group, &[]);
                    bound_material = r.material;
                }
                pe.draw_indexed(r.index_start..r.index_start + r.index_count, 0, 0..1);
            }
        } else {
            for b in &world.batches {
                let Some(m) = world.materials.get(b.material as usize) else {
                    continue;
                };
                if m.blend.is_transparent() {
                    continue;
                }
                if b.material != bound_material {
                    pe.set_bind_group(1, &m.bind_group, &[]);
                    bound_material = b.material;
                }
                pe.draw_indexed(b.index_start..b.index_start + b.index_count, 0, 0..1);
            }
        }
    }

    fn local_bounce_active(&self, view_index: usize) -> bool {
        if view_index != PRIMARY_VIEW_INDEX {
            return false;
        }
        if self.visual_flags & (VISUAL_SSGI | VISUAL_RT_GI) != 0 {
            return true;
        }
        // Legacy local bounce only affects visible skinned receivers.
        if !self.local_bounce {
            return false;
        }
        let batched = self.skinned.as_ref().is_some_and(|s| s.batch_instances_count > 0);
        self.test_scene_active()
            || self.hud_skinned.scene_draw_calls() > 0
            || self.skinned.iter().chain(&self.skin_parts).any(|s| {
                !s.instance_bind_groups.is_empty()
                    || (batched && !s.geometry.draws(view_index, 0).is_empty())
            })
    }

    /// Records the deferred-lite full-screen lighting pass (`accum`): one
    /// triangle over the whole view, reading the G-buffer + depth (group 0)
    /// and the per-view shadow maps (group 1).
    fn record_lighting(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let Some(pipes) = &self.gbuffer_pipelines else {
            return;
        };
        let Some(gb) = self.gbuffer.get(view_index) else {
            return;
        };
        let rays = self.world.as_ref().and_then(|w| w.rays.as_ref())
            .zip(self.ray_lighting.as_ref())
            .filter(|_| view_index == PRIMARY_VIEW_INDEX && self.ray_budget > 0.0);
        let pipes = if let Some((_, pipeline)) = rays { pipeline }
        else if view_index == PRIMARY_VIEW_INDEX && self.gtao {
            pipes.gtao.as_ref().unwrap_or(&pipes.ordinary)
        } else {
            &pipes.ordinary
        };
        let pipeline = if self.local_bounce_active(view_index) {
            pipes.lighting_bounce.as_ref().unwrap_or(&pipes.lighting)
        } else {
            &pipes.lighting
        };
        pe.set_pipeline(pipeline);
        let lighting_inputs = pipes.gather.as_ref().map_or(&gb.light_bind_group, |g| &g.inputs);
        pe.set_bind_group(0, lighting_inputs, &[]);
        if let Some(((_, bg, _), _)) = rays {
            pe.set_bind_group(2, bg, &[]);
            if let Some(history) = &self.ray_history {
                pe.set_bind_group(3, history.group(), &[]);
            }
        }
        if let Some(sbg) = self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index)) {
            pe.set_bind_group(1, sbg, &[]);
        }
        pe.draw(0..3, 0..1);
    }

    /// Records the deferred-lite sky pass: the procedural sky triangle at the
    /// far plane over the loaded HDR target (only pixels keeping the cleared
    /// depth pass the `LessEqual` test).
    fn record_sky(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        // Forward-shaded cutouts write depth before WaterDepth. Drawing
        // them before sky also works with the procedural sky disabled.
        self.details.record(pe, view_index, self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index)));
        if !self.sky.enabled || self.underground {
            return;
        }
        if let Some(bg) = self.sky_gpu.bind_groups.get(view_index) {
            self.bind_sky_pipeline(pe, view_index);
            pe.set_bind_group(0, bg, &[]);
            pe.draw(0..3, 0..1);
        }
    }

    /// Records the deferred-lite Transparent pass: forward alpha-blend /
    /// additive world materials over the lit HDR target (depth test against
    /// the G-buffer depth, no depth write).
    fn record_transparent(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        self.record_world_pass(pe, view_index, true);
        // Rain streaks + weather effects over the lit HDR target (after sky,
        // before Composite); bullet FX blend additively on top of both.
        self.record_rain(pe, view_index);
        self.record_weather_fx(pe, view_index);
        self.record_bullet_fx(pe, view_index);
        self.record_laser_dot(pe, view_index);
        self.record_scope_material(pe, view_index);
    }

    /// Records the full-screen linear depth copy pass of the `high` water:
    /// reads the scene `Depth32Float` and writes the view depth in metres
    /// into the persistent `R32Float` copy (no depth attachment in this
    /// pass, so the depth texture can be sampled).
    fn record_water_depth(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let Some(wh) = self.water_high.as_ref() else {
            return;
        };
        let Some(bg) = wh.depth_copy_bind_groups.get(view_index) else {
            return;
        };
        if let Some(ssr) = self.water_ssr_for_view(view_index) {
            pe.set_pipeline(&ssr.pipelines.depth_copy_pipeline);
            pe.set_bind_group(0, &ssr.depth_group, &[]);
        } else {
            pe.set_pipeline(&wh.depth_copy_pipeline);
            pe.set_bind_group(0, bg, &[]);
        }
        pe.draw(0..3, 0..1);
    }

    fn draw_water_range(
        &self,
        pe: &mut dyn RenderPassEncoder,
        world: &WorldGpu,
        start: u32,
        count: u32,
    ) {
        if self.sky_clock.controls.water_displacement > 0. {
            if let Some(surface) = world.water_mesh.gpu() {
                if let Some(range) = surface.range(start, count) {
                    pe.set_vertex_buffer(0, &surface.vb, 0);
                    pe.set_index_buffer(&surface.ib, IndexFormat::Uint32, 0);
                    // Instance 1 identifies the refined vertex payload in vs_main.
                    pe.draw_indexed(range, 0, 1..2);
                    pe.set_vertex_buffer(0, &world.vb, 0);
                    pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
                    return;
                }
            }
        }
        pe.draw_indexed(start..start + count, 0, 0..1);
    }

    /// Records the forward `high` water pass: only the flagged water
    /// materials (`effects\water`), alpha blended over the finished scene
    /// with the `high` water pipeline (depth test against the scene depth,
    /// no depth write). Deferred mode draws them inside `Transparent`.
    fn record_water(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let (Some(world), Some(wh)) = (self.world.as_ref(), self.water_high.as_ref()) else {
            return;
        };
        let Some(bg0) = world.view_bind_groups.get(view_index) else {
            return;
        };
        let Some(wbg) = wh.water_bind_groups.get(view_index) else {
            return;
        };
        pe.set_pipeline(&wh.pipeline);
        pe.set_vertex_buffer(0, &world.vb, 0);
        pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
        pe.set_bind_group(0, bg0, &[]);
        pe.set_bind_group(3, wbg, &[]);
        if let Some(sbg) = self.shadow_gpu.sample_bind_groups.get(self.shadow_source(view_index)) {
            pe.set_bind_group(2, sbg, &[]);
        }
        let ranges = self.world_view_list(view_index);
        let mut bound_material = u32::MAX;
        if let Some(list) = ranges {
            for &i in list.water_indices() {
                let r = &list.ranges()[i as usize];
                let Some(m) = world.materials.get(r.material as usize) else {
                    continue;
                };
                if r.material != bound_material {
                    pe.set_bind_group(1, &m.bind_group, &[]);
                    bound_material = r.material;
                }
                self.draw_water_range(pe, world, r.index_start, r.index_count);
            }
        } else {
            for b in &world.batches {
                let Some(m) = world.materials.get(b.material as usize) else {
                    continue;
                };
                if !(m.water && matches!(m.blend, WorldBlendMode::AlphaBlend)) {
                    continue;
                }
                if b.material != bound_material {
                    pe.set_bind_group(1, &m.bind_group, &[]);
                    bound_material = b.material;
                }
                self.draw_water_range(pe, world, b.index_start, b.index_count);
            }
        }
    }


    /// Draws the frame's rain streaks (wave 20B): `rain_gpu.quads`
    /// camera-facing alpha-blended quads (`effects\rain`), depth tested
    /// against the scene (no depth write, no shadows). `0` quads = no draw.
    fn record_rain(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let quads = self.rain_gpu.quads;
        if quads == 0 {
            return;
        }
        let Some(bg) = self.rain_gpu.bind_groups.get(view_index) else {
            return;
        };
        // Projection and cover bindings remain per-view even for a shared VB.
        let Some(vb) = self.rain_gpu.sources.get(view_index)
            .and_then(|&owner| self.rain_gpu.vbs.get(owner)) else {
            return;
        };
        pe.set_pipeline(&self.rain_pipeline);
        pe.set_bind_group(0, bg, &[]);
        let cover = self.world.as_ref().map_or(&self.rain_cover_fallback, |world| &world.rain_cover_group);
        pe.set_bind_group(1, cover, &[]);
        pe.set_vertex_buffer(0, vb, 0);
        pe.set_index_buffer(&self.rain_gpu.ib, IndexFormat::Uint32, 0);
        pe.draw_indexed(0..quads * 6, 0, 0..1);
    }
    /// Draws the frame's weather-effect quads (plan 38 §2): the procedural
    /// lightning bolt and the sun / moon lens flare of this view as additive
    /// world-space quads (`lightning.wgsl`), one indexed draw call. A view
    /// that built no quads (`0`) records nothing.
    fn record_weather_fx(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let quads = self.fx_gpu.view_quads.get(view_index).copied().unwrap_or(0);
        if quads == 0 {
            return;
        }
        let (Some(bg), Some(vb)) = (
            self.fx_gpu.bind_groups.get(view_index),
            self.fx_gpu.vbs.get(view_index),
        ) else {
            return;
        };
        pe.set_pipeline(&self.fx_pipeline);
        pe.set_bind_group(0, bg, &[]);
        pe.set_vertex_buffer(0, vb, 0);
        pe.set_index_buffer(&self.fx_gpu.ib, IndexFormat::Uint32, 0);
        pe.draw_indexed(0..quads * 6, 0, 0..1);
    }
    /// Draw additive lights first, then absorb the background with dust.
    /// Both batches share depth testing, bindings and a single vertex upload.
    fn record_bullet_fx(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let quads = self
            .bullet_fx_gpu
            .view_quads
            .get(view_index)
            .copied()
            .unwrap_or(0);
        if quads == 0 {
            return;
        }
        let (Some(bg), Some(vb)) = (
            self.bullet_fx_gpu.bind_groups.get(view_index),
            self.bullet_fx_gpu.vbs.get(view_index),
        ) else {
            return;
        };
        let split = (quads - self.bullet_fx_gpu.dust_quads[view_index]) * 6;
        if split > 0 {
            pe.set_pipeline(&self.bullet_fx_pipeline);
            pe.set_bind_group(0, bg, &[]);
            pe.set_vertex_buffer(0, vb, 0);
            pe.set_index_buffer(&self.bullet_fx_gpu.ib, IndexFormat::Uint32, 0);
            pe.draw_indexed(0..split, 0, 0..1);
        }
    }

    fn record_dust(&self, pe: &mut dyn RenderPassEncoder, vi: usize, depth: &BindGroup) {
        let gpu = &self.bullet_fx_gpu;
        let end = gpu.view_quads[vi] * 6;
        pe.set_pipeline(&self.bullet_dust_pipeline);
        pe.set_bind_group(0, &gpu.bind_groups[vi], &[]);
        pe.set_bind_group(1, depth, &[]);
        pe.set_vertex_buffer(0, &gpu.vbs[vi], 0);
        pe.set_index_buffer(&gpu.ib, IndexFormat::Uint32, 0);
        pe.draw_indexed(end - gpu.dust_quads[vi] * 6..end, 0, 0..1);
    }

    /// Draws the frame's laser dot glow: one additive indexed draw call of the
    /// single camera-facing quad through `bullet_fx_pipeline` / `bullet_fx.wgsl`
    /// (kind `3`). Primary and active gameplay lens only.
    /// Rear and demo views skip it. `0` quads (no dot) records nothing.
    fn record_laser_dot(&self, pe: &mut dyn RenderPassEncoder, view_index: usize) {
        let Some(gpu) = self.dot_for_view(view_index) else { return };
        pe.set_pipeline(&self.bullet_fx_pipeline);
        pe.set_bind_group(0, &gpu.bind_group, &[]);
        pe.set_vertex_buffer(0, &gpu.vb, 0);
        pe.set_index_buffer(&self.bullet_fx_gpu.ib, IndexFormat::Uint32, 0);
        pe.draw_indexed(0..gpu.quads * 6, 0, 0..1);
    }
    /// Records one depth-only shadow pass of `cascade` for `view_index`: the
    /// test-scene cubes, the world mesh ranges visible in this view, skinned
    /// instances and the batched skinned mesh. World opaque/alpha-test and
    /// opaque skinned casters have no fragment stage; world AlphaTest and
    /// skinned alpha-test casters (`SkinnedMaterial::alpha_test`) sample their
    /// base texture and discard cut-out texels. No color target.
    /// Shadow-caster classification of a world material blend mode:
    /// Shadow-caster classification of a world material blend mode:
    /// `Some(true)` = alpha-tested caster (`WorldBlendMode::AlphaTest`,
    /// `shadow_world_alpha_pipeline`), `Some(false)` = plain opaque caster
    /// (`shadow_world_pipeline`), `None` = not a shadow caster at all
    /// (transparent modes: `AlphaBlend` / `Additive`).
    fn shadow_caster_alpha_test(blend: WorldBlendMode) -> Option<bool> {
        if blend.is_transparent() {
            None
        } else {
            Some(blend == WorldBlendMode::AlphaTest)
        }
    }

    /// Draws one world shadow-caster range of `world` with the pipeline
    /// matching its material blend mode: transparent materials are skipped,
    /// alpha-test materials bind their material group (base texture +
    /// sampler) at group 1 and use the alpha-tested pipeline, everything
    /// else uses the depth-only pipeline.
    #[allow(clippy::too_many_arguments)]
    fn draw_world_shadow_range(
        &self,
        pe: &mut dyn RenderPassEncoder,
        world: &WorldGpu,
        index_start: u32,
        index_count: u32,
        material: u32,
        alpha_bound: &mut Option<bool>,
        material_bound: &mut u32,
    ) {
        let Some(m) = world.materials.get(material as usize) else {
            return;
        };
        let Some(alpha) = Self::shadow_caster_alpha_test(m.blend) else {
            return;
        };
        if *alpha_bound != Some(alpha) {
            let pipeline = if alpha {
                &self.shadow_world_alpha_pipeline
            } else {
                &self.shadow_world_pipeline
            };
            pe.set_pipeline(pipeline);
            *alpha_bound = Some(alpha);
        }
        if alpha && material != *material_bound {
            pe.set_bind_group(1, &m.bind_group, &[]);
            *material_bound = material;
        }
        pe.draw_indexed(index_start..index_start + index_count, 0, 0..1);
    }

    fn record_shadow(&self, pe: &mut dyn RenderPassEncoder, view_index: usize, cascade: usize) {
        // Test-scene objects (cube mesh) with per-object light*model uniforms;
        // only while the test scene is selected (plan 52 §4.2: a loaded level
        // replaces the test cubes in the shadow passes too).
        if self.test_scene_active() {
            if let Some(obj_bgs) = self
                .shadow_gpu
                .object_pass_bgs
                .get(view_index)
                .and_then(|c| c.get(cascade))
            {
                if !obj_bgs.is_empty() {
                    pe.set_pipeline(&self.shadow_pipeline);
                    pe.set_vertex_buffer(0, &self.mesh_vb, 0);
                    pe.set_index_buffer(&self.mesh_ib, IndexFormat::Uint32, 0);
                    for bg in obj_bgs {
                        pe.set_bind_group(0, bg, &[]);
                        pe.draw_indexed(0..self.index_count, 0, 0..1);
                    }
                    self.test_scene_shadow_draws
                        .fetch_add(obj_bgs.len() as u32, Ordering::Relaxed);
                }
            }
        }
        // World mesh: per-cascade culled caster ranges
        // (`set_world_shadow_cascades` / `set_world_shadow_ranges`); without
        // them the cascade falls back to the conservative caster set of the
        // current world (all opaque world batches), never to the camera's
        // visible ranges — a caster outside the camera frustum still casts
        // its shadow into the view. Transparent materials (alpha blend /
        // additive) do not cast shadows; alpha-test batches switch to the
        // alpha-tested pipeline with their material bind group in group 1.
        if let Some(world) = &self.world {
            if world.view_bind_groups.get(view_index).is_some() {
                if let Some(pass_bg) = self
                    .shadow_gpu
                    .world_pass_bgs
                    .get(view_index)
                    .and_then(|c| c.get(cascade))
                {
                    pe.set_vertex_buffer(0, &world.vb, 0);
                    pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, pass_bg, &[]);
                    let mut alpha_bound = None;
                    let mut material_bound = u32::MAX;
                    match self.world_shadow_ranges(view_index, cascade) {
                        Some(list) => {
                            for i in 0..list.opaque_count() {
                                let r = list.opaque_range(i);
                                self.draw_world_shadow_range(
                                    pe,
                                    world,
                                    r.index_start,
                                    r.index_count,
                                    r.material,
                                    &mut alpha_bound,
                                    &mut material_bound,
                                );
                            }
                        }
                        None => {
                            for batch in &world.batches {
                                self.draw_world_shadow_range(
                                    pe,
                                    world,
                                    batch.index_start,
                                    batch.index_count,
                                    batch.material,
                                    &mut alpha_bound,
                                    &mut material_bound,
                                );
                            }
                        }
                    }
                }
            }
        }
        // Skinned casters: group 1 = per-instance model + palette (or the
        // batch storage buffers). Opaque material (`alpha_test = false`, the
        // default) stays on the depth-only pipelines; alpha-tested material
        // routes to the cutout pipelines and binds the skinned albedo
        // texture + sampler in group 2.
        for skin in self.skinned.iter().chain(&self.skin_parts) {
            let alpha_test = skin.material.alpha_test;
            if !skin.instance_bind_groups.is_empty() {
                if let Some(bg0) = self
                    .shadow_gpu
                    .skin_pass_bgs
                    .get(view_index)
                    .and_then(|c| c.get(cascade))
                {
                    let pipeline = if alpha_test {
                        &self.shadow_skin_alpha_pipeline
                    } else {
                        &self.shadow_skin_pipeline
                    };
                    pe.set_pipeline(pipeline);
                    pe.set_vertex_buffer(0, &skin.vb, 0);
                    pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, bg0, &[]);
                    if alpha_test {
                        pe.set_bind_group(2, &skin.alpha_bind_group, &[]);
                    }
                    for bg1 in &skin.instance_bind_groups {
                        pe.set_bind_group(1, bg1, &[]);
                        pe.draw_indexed(0..skin.index_count, 0, 0..1);
                    }
                }
            }
            let draws = skin.geometry.draws(view_index, cascade + 1);
            if !draws.is_empty()
                && self
                    .skinned
                    .as_ref()
                    .is_some_and(|s| s.batch_instances_count > 0)
            {
                if let (Some(bg0), Some(bg1)) = (
                    self.shadow_gpu
                        .batch_pass_bgs
                        .get(view_index)
                        .and_then(|c| c.get(cascade)),
                    self.skinned
                        .as_ref()
                        .and_then(|s| s.batch_bind_group.as_ref()),
                ) {
                    let pipeline = if alpha_test {
                        &self.shadow_skin_batch_alpha_pipeline
                    } else {
                        &self.shadow_skin_batch_pipeline
                    };
                    pe.set_pipeline(pipeline);
                    pe.set_vertex_buffer(0, &skin.vb, 0);
                    pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                    pe.set_bind_group(0, bg0, &[]);
                    pe.set_bind_group(1, bg1, &[]);
                    if alpha_test {
                        pe.set_bind_group(2, &skin.alpha_bind_group, &[]);
                    }
                    for d in draws {
                        pe.draw_indexed(d.indices.clone(), 0, d.instances.clone());
                    }
                }
            }
        }
        // HUD-skinned shadow casters (opt-in per layer, receiver-only by
        // default): Primary cascades only, through the existing per-instance
        // skinned shadow pipeline — group 0 = this cascade's light uniform,
        // group 1 = the layer instance (world transform + palette). No extra
        // shadow map or shadow pass.
        if view_index == 0 && self.hud_skinned.shadow_draw_calls() > 0 {
            if let Some(bg0) = self
                .shadow_gpu
                .skin_pass_bgs
                .get(view_index)
                .and_then(|c| c.get(cascade))
            {
                self.hud_skinned
                    .record_shadow(pe, &self.shadow_skin_pipeline, bg0);
            }
        }
    }

    /// Records the UI overlay pass: one draw per resolved batch/clip piece,
    /// switching the group 0 bind group only when the texture changes and
    /// applying the scissor rectangle for clipped pieces.
    fn record_ui(&self, pe: &mut dyn RenderPassEncoder) {
        let Some(frame) = self.ui.frame.as_ref() else {
            return;
        };
        let (Some(vb), Some(ib)) = (self.ui.vb.as_ref(), self.ui.ib.as_ref()) else {
            return;
        };
        pe.set_pipeline(&self.ui_pipeline);
        pe.set_vertex_buffer(0, vb, 0);
        pe.set_index_buffer(ib, IndexFormat::Uint32, 0);
        let full = [0u32, 0u32, self.primary_size.0, self.primary_size.1];
        let mut bound_texture = u32::MAX;
        let mut bound_scissor = full;
        for cmd in &frame.cmds {
            let Some(bg) = self.ui.texture_bind_groups.get(cmd.texture as usize) else {
                continue;
            };
            if cmd.texture != bound_texture {
                pe.set_bind_group(0, bg, &[]);
                bound_texture = cmd.texture;
            }
            let want = cmd.scissor.unwrap_or(full);
            if want != bound_scissor {
                pe.set_scissor_rect(want[0], want[1], want[2], want[3]);
                bound_scissor = want;
            }
            pe.draw_indexed(
                cmd.index_start..cmd.index_start + cmd.index_count,
                0,
                0..1,
            );
        }
    }

    /// Records the Primary Composite pass: HDR mode runs the tone mapping
    /// quads (full-screen Primary scene target first, then the secondary view
    /// insets) through the shared tone mapping pipeline; legacy mode copies
    /// the secondary view textures as plain quads over the Primary scene.
    fn record_insert_quads(&self, pe: &mut dyn RenderPassEncoder, format: Format) {
        self.record_scene_quads(pe, format);
        if self.optic_visible {
            if let Some(optic) = &self.optic {
                pe.set_pipeline(&optic.pipeline);
                pe.set_bind_group(0, &optic.quad.bind_group, &[]);
                pe.draw(0..6, 0..1);
            }
        }
    }

    fn record_scene_quads(&self, pe: &mut dyn RenderPassEncoder, format: Format) {
        if self.hdr {
            let Some(pipeline) = self.tonemap_pipeline.as_ref() else {
                log::warn!("composite: HDR tone mapping pipeline missing");
                return;
            };
            pe.set_pipeline(pipeline);
            for quad in &self.tonemap_quads {
                pe.set_bind_group(0, &quad.bind_group, &[]);
                pe.draw(0..6, 0..1);
            }
            return;
        }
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

impl Drop for Renderer {
    fn drop(&mut self) {
        // Queue the final snapshot (off-thread write) and wait for it with a
        // bounded timeout; the previous `pipeline_cache.bin` stays intact
        // when the write fails. Write failures are counted and reported by
        // the writer, and the final error/drop totals are logged here.
        if self.pipeline_cache_writer.is_some() {
            let _ = self.submit_pipeline_cache_snapshot();
            if let Some(writer) = self.pipeline_cache_writer.as_mut() {
                writer.shutdown(crate::shader_cache::PIPELINE_CACHE_SHUTDOWN_WAIT);
                let errors = writer.errors();
                if errors > 0 {
                    log::warn!(
                        "pipeline cache: {errors} failed write(s), {} snapshot(s) dropped; last error: {}",
                        writer.dropped(),
                        writer.last_error().unwrap_or_else(|| "unknown".to_string())
                    );
                }
            }
        }
    }
}


#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::shadow::TonemapMode;
    use crate::details_render::DetailModelRange;
    use crate::ui::UiVertex;
    use gwe_rhi::{DeviceDesc, RhiInstance};
    use gwe_rhi_wgpu::WgpuInstance;

    /// Serializes tests that create or use a GPU device.
    ///
    /// Parallel wgpu/Vulkan device creation and use under the Rust test
    /// runner has been observed to deadlock on this machine (24 test
    /// threads against one GPU), so every GPU test holds this lock for its
    /// whole body.
    pub(crate) fn gpu_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn test_device() -> Option<Arc<dyn Device>> {
        let inst = WgpuInstance::new().ok()?;
        let dev = inst.open_device(None, &DeviceDesc::default()).ok()?;
        Some(Arc::from(dev))
    }

    fn solid_texture(rgba: [u8; 4]) -> WorldTexture {
        let mut data = Vec::with_capacity(2 * 2 * 4);
        for _ in 0..4 {
            data.extend_from_slice(&rgba);
        }
        WorldTexture::rgba8(2, 2, data)
    }

    /// Two quads in front of the default cameras, one material batch each:
    /// quad A (`indices 0..6`, red, texture 0) and quad B (`indices 6..12`,
    /// blue, texture 1).
    pub(super) fn test_world() -> (WorldMesh, Vec<WorldTexture>, Vec<MaterialBatch>) {
        // pos(3) uv(2) normal(3) lm_uv(2) = 10 floats per vertex.
        let mut vertices: Vec<f32> = Vec::new();
        for (x0, x1) in [(-3.0f32, -1.0f32), (1.0, 3.0)] {
            let quad: [[f32; 3]; 4] = [
                [x0, 0.0, 0.0],
                [x1, 0.0, 0.0],
                [x1, 2.0, 0.0],
                [x0, 2.0, 0.0],
            ];
            for p in quad {
                vertices.extend_from_slice(&[
                    p[0], p[1], p[2], 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                ]);
            }
        }
        let indices = vec![
            0, 1, 2, 0, 2, 3, // quad A
            4, 5, 6, 4, 6, 7, // quad B
        ];
        let textures = vec![
            solid_texture([255, 0, 0, 255]),
            solid_texture([0, 0, 255, 255]),
        ];
        let batches = vec![
            MaterialBatch {
                index_start: 0,
                index_count: 6,
                texture: 0,
                ..Default::default()
            },
            MaterialBatch {
                index_start: 6,
                index_count: 6,
                texture: 1,
                ..Default::default()
            },
        ];
        (WorldMesh { vertices, indices }, textures, batches)
    }

    fn test_renderer() -> Option<(Arc<dyn Device>, Renderer)> {
        let device = test_device()?;
        let renderer = Renderer::new(
            device.clone(),
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr: true,
            },
        )
        .ok()?;
        Some((device, renderer))
    }

    #[test]
    fn tree_wind_moves_only_authored_canopies_in_both_world_passes() {
        if !crate::shader_files::canonical_shader_dir().join("tree_wind.wgsl").is_file() {
            return;
        }
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new(
            device.clone(),
            RendererConfig { width: 128, height: 72, surface_format: None, hdr: true },
        ).unwrap();
        r.set_shadows(ShadowSettings::default());
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 4.), Vec3::Y, 60.);
        let (mesh, _, mut batches) = test_world();
        let textures = [solid_texture([72, 152, 40, 255])];
        for batch in &mut batches {
            batch.texture = 0;
            batch.blend = WorldBlendMode::AlphaTest;
        }
        batches[0].tree_wind = true;
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_rain(RainSettings { wind_velocity: 20., wind_direction: 0., ..Default::default() });
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.set_tree_wind(0.);
            r.set_time(3.);
            let rest = render_bytes(&mut r, &device, 2);
            r.set_tree_wind(1.);
            r.set_time(0.);
            let first = render_bytes(&mut r, &device, 2);
            r.set_time(3.);
            let second = render_bytes(&mut r, &device, 2);
            let mut changed = 0;
            for (i, (a, b)) in first.chunks_exact(4).zip(second.chunks_exact(4)).enumerate() {
                if a != b {
                    assert!(i % 128 < 64, "another cutout moved, deferred={deferred}");
                    changed += 1;
                }
            }
            assert!(changed > 32, "tree wind absent, deferred={deferred}");
            r.set_tree_wind(0.);
            let disabled = render_bytes(&mut r, &device, 2);
            assert_eq!(disabled, rest, "zero strength must restore the original silhouette");
        }
    }

    #[test]
    fn seasonal_leaves_change_only_profiled_cutouts_in_both_world_passes() {
        if !crate::shader_files::canonical_shader_dir().join("seasonal_leaves.wgsl").is_file() {
            return;
        }
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_shadows(ShadowSettings::default());
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 4.), Vec3::Y, 60.);
        let (mesh, _, mut batches) = test_world();
        let textures = [solid_texture([72, 152, 40, 255])];
        for batch in &mut batches {
            batch.texture = 0;
            batch.blend = WorldBlendMode::AlphaTest;
        }
        batches[0].seasonal_leaves = true;
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            // Keep the full mesh and both batch ranges. A single batch can
            // use the whole-mesh fast path, which also draws the left quad.
            let mut reference = batches.clone();
            reference[0].texture = 1;
            let transparent = [solid_texture([72, 152, 40, 255]), solid_texture([0, 0, 0, 0])];
            r.set_world_batches(&mesh, &transparent, &reference).unwrap();
            let bare = render_bytes(&mut r, &device, 2);
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_seasonal_leaves([0., 0., 1., 0.], 1.);
            let summer = render_bytes(&mut r, &device, 2);
            r.set_seasonal_leaves([0., 0., 0., 1.], 1.);
            let autumn = render_bytes(&mut r, &device, 2);
            let mut changed = 0;
            for (i, (a, b)) in summer.chunks_exact(4).zip(autumn.chunks_exact(4)).enumerate() {
                if a != b {
                    assert!(i % 128 < 64, "unprofiled cutout changed");
                    changed += 1;
                }
            }
            assert!(changed > 32, "seasonal colour absent, deferred={deferred}");

            r.set_seasonal_leaves([1., 0., 0., 0.], 1.);
            let winter = render_bytes(&mut r, &device, 2);
            let restored_background = |frame: &[u8]| {
                summer.chunks_exact(4)
                    .zip(bare.chunks_exact(4))
                    .zip(frame.chunks_exact(4))
                    .filter(|((summer, bare), seasonal)| summer != bare && bare == seasonal)
                    .count()
            };
            let autumn_gaps = restored_background(&autumn);
            let winter_gaps = restored_background(&winter);
            // Measure the fraction of the actual leaf silhouette. Its pixel
            // area depends on view layout and rasterization.
            let coverage = restored_background(&bare);
            assert!(autumn_gaps * 10 > coverage && autumn_gaps * 2 < coverage,
                "unexpected autumn coverage {autumn_gaps}/{coverage}, deferred={deferred}");
            assert!(winter_gaps * 2 > coverage, "winter should shed most leaves");
            assert!(winter_gaps > autumn_gaps, "winter should reveal more background");

            r.set_seasonal_leaves([0., 0., 0., 1.], 0.);
            let disabled = render_bytes(&mut r, &device, 2);
            assert!(disabled == summer, "zero strength must restore the summer cutout");
        }
    }

    #[test]
    fn terrain_modes_preserve_primary_cutaway_and_legacy_detail() {
        let detail = VISUAL_TERRAIN_DETAIL;
        let variation = VISUAL_TERRAIN_VARIATION;
        for (flags, primary, auxiliary) in [
            (0, 2.0, -1.0),
            (variation, 2.0, -1.0),
            (detail, 1.0, 0.0),
            (detail | variation, 0.75, 0.25),
        ] {
            assert_eq!(world_camera_mode(true, flags), primary);
            assert_eq!(world_camera_mode(false, flags), auxiliary);
        }
    }

    #[test]
    fn terrain_variation_only_changes_terrain_in_both_world_passes() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(
            device.clone(),
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr: true,
            },
        )
        .unwrap();
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 4.), Vec3::Y, 60.);
        let (mut mesh, mut textures, mut batches) = test_world();
        for v in mesh.vertices.chunks_exact_mut(WORLD_VERTEX_FLOATS) {
            v[3] = v[0];
            v[4] = v[1];
        }
        // Keep the receiver inside the tonemapper's range. A saturated
        // primary colour clips highlights and conceals changes in grain.
        textures[0] = solid_texture([105, 95, 85, 255]);
        textures[1] = textures[0].clone();
        textures.push(solid_texture([64, 64, 64, 255]));
        let pattern = [80, 176, 176, 80].into_iter().flat_map(|x| [x, x, x, 255]).collect();
        textures.push(WorldTexture::rgba8(2, 2, pattern));
        for batch in &mut batches {
            batch.lightmap = 2;
            batch.detail = 3;
        }
        // Only the left quad shares its lightmap UV with the base map.
        batches[0].lightmap_base_uv = true;
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            let base = render_bytes(&mut r, &device, 2);
            r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_TERRAIN_VARIATION, 60);
            let varied = render_bytes(&mut r, &device, 1);
            assert!(varied == render_bytes(&mut r, &device, 1), "unstable terrain");
            let mut changed = 0;
            for (i, (a, b)) in base.chunks_exact(4).zip(varied.chunks_exact(4)).enumerate() {
                if a != b {
                    assert!(i % 128 < 64, "ordinary detail material changed");
                    changed += 1;
                }
            }
            for (stochastic, relief) in [(1., 0.), (0., 1.), (1., 1.)] {
                r.set_sky_controls(crate::celestial::SkyControls {
                    terrain_stochastic: stochastic, terrain_relief: relief, ..Default::default()
                });
                let detail = render_bytes(&mut r, &device, 1);
                assert!(detail == render_bytes(&mut r, &device, 1), "unstable patch blend");
                let diffs = detail.chunks_exact(4).zip(varied.chunks_exact(4))
                    .enumerate().filter(|(_, (a, b))| a != b);
                assert!(diffs.clone().all(|(i, _)| i % 128 < 64));
                assert!(diffs.count() > 32, "missing detail {stochastic}/{relief}");
            }
            r.set_sky_controls(Default::default());
            assert!(changed > 32, "terrain variation missing, deferred={deferred}, changed {changed}, luminance {} -> {}",
                mean_lum(&base), mean_lum(&varied));
            r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
            assert!(base == render_bytes(&mut r, &device, 1));
        }
    }

    #[test]
    fn rigid_vertex_update_moves_only_the_selected_shadow_caster() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, mut batches) = test_world();
        batches.reverse();
        r.views_mut()[0].camera.position = Vec3::new(0.0, 1.0, 5.0);
        r.views_mut()[0].camera.target = Vec3::Y;
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let before = render_bytes(&mut r, &device, 4);
        let original = &mesh.vertices[4 * WORLD_VERTEX_FLOATS..];
        let mut moved = original.to_vec();
        for v in moved.chunks_exact_mut(WORLD_VERTEX_FLOATS) {
            v[0] += 20.0;
        }
        assert!(r.update_world_vertices(&moved, 4..9, 0..1).is_err());
        assert!(r.update_world_vertices(&moved, 4..8, 2..3).is_err());
        r.update_world_vertices(&moved, 4..8, 0..1).unwrap();
        let draws = &r.world.as_ref().unwrap().batches;
        assert_eq!(draws[0].bounds[0], -2.0);
        assert_eq!(draws[1].bounds[0], 22.0);
        assert_ne!(before, render_bytes(&mut r, &device, 4));
        r.update_world_vertices(original, 4..8, 0..0).unwrap();
        assert_eq!(before, render_bytes(&mut r, &device, 4));
    }

    #[test]
    fn contact_ao_is_local_and_reversible() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mut mesh, textures, batches) = test_world();
        r.views_mut()[0].camera.position = glam::Vec3::new(0.0, 1.0, 2.0);
        // Adjoining parallel panels, with a 10 cm step toward the camera.
        for (i, vertex) in mesh.vertices.chunks_exact_mut(10).enumerate() {
            vertex[0] += if i < 4 { 1.0 } else { -1.0 };
            if i >= 4 {
                vertex[2] = 0.1;
            }
        }
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_deferred(true).unwrap();
        let baseline = render_bytes(&mut r, &device, 4);
        r.set_contact_ao(true);
        let shaded = render_bytes(&mut r, &device, 4);
        let changed = shaded.chunks_exact(4).zip(baseline.chunks_exact(4))
            .filter(|(a, b)| a != b).count();
        assert!(changed > 0 && changed < 128 * 72 / 8, "changed {changed} pixels");
        assert!(mean_lum(&shaded) < mean_lum(&baseline));
        r.set_contact_ao(false);
        assert_eq!(render_bytes(&mut r, &device, 4), baseline);

        r.set_contact_shadows(true);
        assert!(mean_lum(&render_bytes(&mut r, &device, 4)) < mean_lum(&baseline));
        r.set_environment(Environment {
            sun_intensity: 0.0,
            ..Environment::default()
        });
        let unlit = render_bytes(&mut r, &device, 4);
        r.set_contact_shadows(false);
        assert_eq!(render_bytes(&mut r, &device, 4), unlit);
    }

    #[test]
    fn gtao_shades_only_the_inside_corner_and_restores_the_selected_ao() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        r.views_mut()[0].camera.position = Vec3::new(0.0, 1.0, 2.0);
        r.set_environment(Environment { sun_intensity: 0.0, ..Environment::default() });

        // A 90 degree recess, with open sky above and below the panels.
        let (mut mesh, mut textures, mut batches) = test_world();
        for (i, v) in mesh.vertices.chunks_exact_mut(10).enumerate() {
            let side = if i < 4 { -1.0 } else { 1.0 };
            v[0] = (v[0] - side) * 0.6;
            v[1] = 0.5 + v[1] * 0.5;
            v[2] = v[0].abs();
            v[5] = -side;
        }
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let forward = render_bytes(&mut r, &device, 2);
        r.set_gtao(true);
        assert!(render_bytes(&mut r, &device, 2) == forward);
        r.set_gtao(false);
        r.set_deferred(true).unwrap();
        let bytes = r.gbuffer_bytes();
        let baseline = render_bytes(&mut r, &device, 2);
        assert!(r.gbuffer_pipelines.as_ref().unwrap().gtao.is_none());
        r.set_gtao(true);
        let shaded = render_bytes(&mut r, &device, 2);
        assert_eq!(r.gbuffer_bytes(), bytes);
        let mut changed = [0; 2];
        for (i, (a, b)) in baseline.chunks_exact(4).zip(shaded.chunks_exact(4)).enumerate() {
            if a != b {
                let (x, y) = (i % 128, i / 128);
                assert!((48..80).contains(&x) && (12..60).contains(&y), "halo at {x},{y}");
                assert!(b.iter().zip(a).all(|(after, before)| after <= before));
                changed[(x >= 64) as usize] += 1;
            }
        }
        assert!(changed.iter().all(|&count| count > 0), "unshaded corner: {changed:?}");
        r.set_contact_ao(true);
        assert!(render_bytes(&mut r, &device, 2) == shaded);
        r.set_gtao(false);
        let spiral = render_bytes(&mut r, &device, 2);
        assert!(spiral != shaded && spiral != baseline);
        r.set_contact_ao(false);
        assert!(render_bytes(&mut r, &device, 2) == baseline);

        // G2 still contains a lightmap and the sun is on. With no ambient
        // energy, neither contribution may be attenuated by horizon AO.
        textures.push(solid_texture([96, 96, 96, 255]));
        for batch in &mut batches {
            batch.lightmap = 2;
            batch.hemi = 2;
        }
        r.set_environment(Environment { ambient: [0.0; 3], ..Environment::default() });
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let baked = render_bytes(&mut r, &device, 2);
        r.set_gtao(true);
        assert!(render_bytes(&mut r, &device, 2) == baked);
    }

    #[test]
    fn gtao_skips_depth_discontinuities_and_secondary_views() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let mut camera = r.views()[0].camera;
        camera.position = Vec3::new(0.0, 1.0, 2.0);
        for view in r.views_mut() {
            view.camera = camera;
        }
        let (mut mesh, textures, batches) = test_world();
        for (i, v) in mesh.vertices.chunks_exact_mut(10).enumerate() {
            v[0] += if i < 4 { 1.0 } else { -1.0 };
        }
        r.set_gtao(true);
        r.set_deferred(true).unwrap();
        assert!(r.gbuffer_pipelines.as_ref().unwrap().gtao.is_some());
        let capture = |r: &mut Renderer, enabled| {
            r.set_gtao(enabled);
            // At 128x72 the scope and rear insets together cover the entire
            // central seam. Inspect the primary scene before composition.
            let primary = render_scene_bytes(r, &device, 2);
            let read = |vi: usize| device.read_texture(r.view_targets[vi].texture.texture()).unwrap().data;
            (primary, read(1), read(2))
        };
        for step in [0.1, 0.8] {
            for v in mesh.vertices.chunks_exact_mut(10).skip(4) {
                v[2] = step;
            }
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            let off = capture(&mut r, false);
            let on = capture(&mut r, true);
            if step < 0.42 {
                let mut darkened = 0;
                for (i, (a, b)) in off.0.chunks_exact(4).zip(on.0.chunks_exact(4)).enumerate() {
                    if a != b {
                        // Only the recessed red panel can see the raised blue one.
                        assert!((48..64).contains(&(i % 128)), "unexpected contact at pixel {i}");
                        assert!(b[0] < a[0] && b[1..] == a[1..], "unexpected colour at pixel {i}");
                        darkened += 1;
                    }
                }
                assert!(darkened > 0, "missing 10 cm contact");
            } else {
                assert!(off.0 == on.0, "occlusion crossed an 80 cm gap");
            }
            assert!(off.1 == on.1 && off.2 == on.2, "secondary views changed");
        }
    }

    #[test]
    fn floor_probes_light_both_skin_paths_from_offscreen() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        r.set_deferred(true).unwrap();
        r.views_mut()[0].camera.position = Vec3::new(0.0, 1.0, 2.0);
        r.set_environment(Environment { sun_intensity: 0.0, ..Environment::default() });
        let (mut mesh, mut textures, mut batches) = flat_world_quad(-0.4, 0, WorldBlendMode::Opaque);
        for v in mesh.vertices.chunks_exact_mut(10) {
            v[0] *= 0.01;
            v[2] *= 0.01;
        }
        textures[1] = solid_texture([255, 0, 0, 255]);
        batches[0].lightmap = 1;
        let (mut skin, tex, mut instances) = skinned_test_quad();
        for v in &mut skin.vertices {
            v.position = [v.position[0] / 4.0, 1.0 + v.position[2] / 4.0, 0.0];
            v.normal = [0.0, 0.0, 1.0];
        }
        instances[0].model = Mat4::IDENTITY;
        r.set_skinned_mesh(&skin, &tex).unwrap();
        for batch in [false, true] {
            let mut draw = |enabled| {
                r.set_floor_probes(enabled);
                r.set_world_batches(&mesh, &textures, &batches).unwrap();
                if batch {
                    r.set_skinned_instances(&[]).unwrap();
                    r.set_skinned_batch(&instances).unwrap();
                } else {
                    r.set_skinned_instances(&instances).unwrap();
                }
                render_bytes(&mut r, &device, 2)
            };
            let off = draw(false);
            let on = draw(true);
            assert!(off != on);
            for (a, b) in off.chunks_exact(4).zip(on.chunks_exact(4)) {
                assert_eq!(&a[1..], &b[1..]);
                assert!(b[0] >= a[0]);
            }
            assert!(off == draw(false));
        }
    }

    #[test]
    fn live_gi_flags_select_primary_bounce_without_overwriting_legacy_option() {
        let _gpu = gpu_test_lock();
        let Some((_, mut r)) = test_renderer() else {
            return;
        };
        assert_eq!(r.visual_flags, DEFAULT_VISUAL_FLAGS);
        assert!(!r.local_bounce_active(0));
        for bit in [VISUAL_SSGI, VISUAL_RT_GI] {
            r.set_visual_options(DEFAULT_VISUAL_FLAGS | bit, 60);
            assert!(r.local_bounce_active(0));
            assert!(!r.local_bounce_active(1));
            r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
            assert!(!r.local_bounce_active(0));
        }
        r.set_local_bounce(true);
        r.set_visual_options(VISUAL_RT_TEMPORAL, 120);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
        assert!(r.local_bounce);
        assert!(r.ray_history.is_none());
    }

    #[test]
    fn live_ray_options_rebuild_and_release_history_on_supported_devices() {
        let _gpu = gpu_test_lock();
        let Ok(instance) = WgpuInstance::new() else { return };
        let Ok(raw) = instance.open_device(None, &DeviceDesc {
            rt_profile: Some(3),
            ..Default::default()
        }) else { return };
        let device: Arc<dyn Device> = Arc::from(raw);
        let caps = device.capabilities();
        if !caps.rt || !caps.fragment_history || caps.max_bind_groups < 4 { return; }
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_deferred(true).unwrap();
        r.set_contact_shadows(true);
        r.set_flashlight(true);
        let baseline = render_bytes(&mut r, &device, 2);
        // Repeat the round trip with all optional specializations together.
        // Individually valid shader variants can still conflict when combined.
        for extended in [false, true] {
            let flags = if extended {
                511 | VISUAL_RT_TEMPORAL_REACTIVE | VISUAL_TERRAIN_VARIATION
            } else {
                511
            };
            r.set_visual_options(flags, 60);
            assert!(r.ray_history.is_some() && r.ray_lighting.is_some());
            assert!(r.local_bounce_active(PRIMARY_VIEW_INDEX));
            r.set_ray_options(RayOptions {
                resolution_scale: 0.5, denoiser: true, checkerboard: true,
                motion_vectors: true, volume: if extended { 3 } else { 1 },
                gi_dynamic: true, gi_bounces: 2, gi_surface: extended,
                shadow_filter: extended, reflection_hybrid: extended,
                material_pbr: extended, budget_guard: extended, geometry_debug: 1,
                ..Default::default()
            });
            assert_eq!(r.ray_options.material_pbr, extended);
            assert!(r.ray_history.is_some(), "unexpected fallback without history");
            assert!(r.ray_lighting.as_ref().unwrap().gather.is_some());
            render_bytes(&mut r, &device, 3);
            r.set_ray_options(RayOptions::default());
            assert!(r.ray_lighting.as_ref().unwrap().gather.is_none());
            render_bytes(&mut r, &device, 3);
            r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
            assert!(r.ray_history.is_none() && r.ray_lighting.is_some());
            assert!(baseline == render_bytes(&mut r, &device, 2));
        }
    }

    #[test]
    fn local_bounce_is_bounded_reversible_and_blocked_by_geometry() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        r.views_mut()[0].camera.position = Vec3::new(0.0, 1.0, 2.0);
        r.set_environment(Environment {
            sun_intensity: 0.0,
            ..Environment::default()
        });

        // A white skinned panel on the left faces a red, lightmapped
        // world panel on the right. Their planes meet at x = z = 0.
        let (mut mesh, mut textures, mut batches) = test_world();
        textures.push(solid_texture([255; 4]));
        batches[0].gloss = 1.0; // Lowest nonzero G0 alpha after quantization.
        batches[0].lightmap = 2;
        batches[0].hemi = 2;
        for (i, v) in mesh.vertices.chunks_exact_mut(10).enumerate() {
            if i < 4 {
                v[0] = (v[0] + 3.0) * 0.4;
                v[2] = v[0];
                v[5] = -1.0;
            } else {
                // Optional narrow foreground barrier across the corner.
                v[0] = (v[0] - 2.0) * 0.05;
                v[2] = 0.8;
            }
        }
        let (mut skin, tex, mut instances) = skinned_test_quad();
        for v in &mut skin.vertices {
            let x = if v.position[0] < 0.0 { -0.8 } else { 0.0 };
            let y = if v.position[2] < 0.0 { 0.0 } else { 2.0 };
            v.position = [x, y, -x];
            v.normal = [1.0, 0.0, 1.0];
        }
        instances[0].model = Mat4::IDENTITY;
        r.set_skinned_mesh(&skin, &tex).unwrap();
        r.set_skinned_instances(&instances).unwrap();
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        let forward = render_bytes(&mut r, &device, 2);
        r.set_local_bounce(true);
        assert!(render_bytes(&mut r, &device, 2) == forward);
        r.set_local_bounce(false);
        r.set_deferred(true).unwrap();
        let bytes = r.gbuffer_bytes();
        for batch in [false, true] {
            if batch {
                r.set_skinned_instances(&[]).unwrap();
                r.set_skinned_batch(&instances).unwrap();
            }
            let baseline = render_bytes(&mut r, &device, 2);
            r.set_local_bounce(true);
            let lit = render_bytes(&mut r, &device, 2);
            assert!(r.local_bounce_active(0));
            assert!(!r.local_bounce_active(1));
            let mut changed = 0;
            for (i, (a, b)) in baseline.chunks_exact(4).zip(lit.chunks_exact(4)).enumerate() {
                if a != b {
                    assert!(i % 128 < 64, "lightmapped world changed");
                    assert_eq!(&a[1..], &b[1..], "only red should bounce");
                    assert!(b[0] > a[0] && b[0] - a[0] <= 26, "exceeded 33% of ambient");
                    changed += 1;
                }
            }
            assert!(changed > 0, "missing bounce, batch={batch}");
            assert_eq!(r.gbuffer_bytes(), bytes);
            r.set_local_bounce(false);
            assert!(render_bytes(&mut r, &device, 2) == baseline);
        }

        // A dark lightmap with a sun aperture should reflect red sunlight
        // onto the shaded receiver. Closing the aperture must remove that gain.
        textures.push(solid_texture([0, 0, 0, 0]));
        textures.push(solid_texture([0, 255, 0, 0]));
        batches[0].lightmap = 3;
        batches[0].hemi = 3;
        r.set_environment(Environment {
            sun_dir: [-1.0, 0.0, 0.0],
            ..Environment::default()
        });
        r.set_local_bounce(true);
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        // An unlit underground wall contributes nothing. Its baked light
        // must still reach a nearby character with zero weather ambient.
        r.set_underground(true);
        let dark = render_bytes(&mut r, &device, 2);
        r.set_local_bounce(false);
        assert!(render_bytes(&mut r, &device, 2) == dark);
        batches[0].lightmap = 2;
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        let direct = render_bytes(&mut r, &device, 2);
        r.set_local_bounce(true);
        let reflected = render_bytes(&mut r, &device, 2);
        assert!(direct.chunks_exact(4).zip(reflected.chunks_exact(4))
            .enumerate().any(|(i, (a, b))| i % 128 < 64 && b[0] > a[0]));
        // A grazing fixture along the panel plane should still illuminate
        // clothing. An out-of-range fixture must leave it completely dark.
        r.set_local_bounce(false);
        r.set_contact_shadows(false);
        let unlit = render_bytes(&mut r, &device, 2);
        r.set_indoor_lamps(&[[0., 3., 0., 0.5, 1., 1., 1., 0.]]);
        assert!(render_bytes(&mut r, &device, 2) == unlit);
        r.set_indoor_lamps(&[[0., 3., 0., 5., 1., 1., 1., 0.]]);
        let grazing = render_bytes(&mut r, &device, 2);
        assert!(unlit.chunks_exact(4).zip(grazing.chunks_exact(4))
            .enumerate().any(|(i, (a, b))| i % 128 < 64 && b[0] > a[0]));
        // A lamp behind the right panel must cast onto the skinned panel.
        r.set_local_bounce(false);
        r.set_indoor_lamps(&[[1.5, 1.0, 0.65, 5.0, 1.0, 1.0, 1.0, 0.0]]);
        r.set_contact_shadows(false);
        let exposed = render_bytes(&mut r, &device, 2);
        r.set_contact_shadows(true);
        let shaded = render_bytes(&mut r, &device, 2);
        assert!(exposed.chunks_exact(4).zip(shaded.chunks_exact(4))
            .enumerate().any(|(i, (a, b))| i % 128 < 64 && b[0] < a[0]));
        r.set_contact_shadows(false);
        assert!(render_bytes(&mut r, &device, 2) == exposed);
        // Upload with the lamp present, then cull the wall from camera depth.
        // Only the world-space segment test can still see this blocker.
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        r.set_world_view_ranges(0, &[]).unwrap();
        let hidden = render_bytes(&mut r, &device, 2);
        r.set_contact_shadows(true);
        let occluded = render_bytes(&mut r, &device, 2);
        assert!(hidden.chunks_exact(4).zip(occluded.chunks_exact(4))
            .enumerate().any(|(i, (a, b))| i % 128 < 64 && b[0] < a[0]));
        r.set_contact_shadows(false);
        // Recreate the deferred target after world upload. Its new uniform
        // must have the same off-screen blockers even after a lamp override.
        r.set_indoor_lamps(&[]);
        r.set_deferred(false).unwrap();
        r.set_deferred(true).unwrap();
        r.set_indoor_lamps(&[[1.5, 1.0, 0.65, 5.0, 1.0, 1.0, 1.0, 0.0]]);
        r.set_contact_shadows(true);
        assert!(render_bytes(&mut r, &device, 2) == occluded);
        r.set_contact_shadows(false);
        r.clear_world_view_ranges(0);
        r.set_local_bounce(true);
        r.set_underground(false);
        batches[0].lightmap = 3;
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        let sheltered = render_bytes(&mut r, &device, 2);
        batches[0].hemi = 4;
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        let sunny = render_bytes(&mut r, &device, 2);
        assert!(sheltered.chunks_exact(4).zip(sunny.chunks_exact(4))
            .enumerate().any(|(i, (a, b))| i % 128 < 64 && b[0] > a[0]));
        r.set_local_bounce(false);
        r.set_environment(Environment {
            sun_intensity: 0.0,
            ..Environment::default()
        });
        batches[0].lightmap = 2;
        batches[0].hemi = 2;

        let check_no_bounce = |r: &mut Renderer, reason: &str| {
            let baseline = render_bytes(r, &device, 2);
            r.set_local_bounce(true);
            assert!(render_bytes(r, &device, 2) == baseline, "{reason}");
            r.set_local_bounce(false);
        };
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        check_no_bounce(&mut r, "leak through foreground barrier");
        // A narrow post can fall between quarter points of a long sample.
        for v in mesh.vertices.chunks_exact_mut(10).skip(4) {
            v[0] *= 0.4;
        }
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        check_no_bounce(&mut r, "leak through thin foreground post");
        batches[0].blend = WorldBlendMode::AlphaTest;
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        check_no_bounce(&mut r, "cutout emitted light");
        batches[0].blend = WorldBlendMode::Opaque;
        for v in mesh.vertices.chunks_exact_mut(10).take(4) {
            v[5] = 1.0;
            v[7] = -1.0;
        }
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        check_no_bounce(&mut r, "back face emitted light");
        for v in mesh.vertices.chunks_exact_mut(10).take(4) {
            v[2] += 1.0;
            v[5] = -1.0;
            v[7] = 1.0;
        }
        r.set_world_batches(&mesh, &textures, &batches[..1]).unwrap();
        check_no_bounce(&mut r, "distant surface emitted light");
        r.set_skinned_batch(&[]).unwrap();
        r.set_local_bounce(true);
        assert!(!r.local_bounce_active(0));
    }

    #[test]
    fn contact_uses_geometry_on_flat_surfaces_and_ignores_cutout_casters() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mut mesh, textures, mut batches) = test_world();
        r.views_mut()[0].camera.position = glam::Vec3::new(0.0, 1.0, 2.0);
        r.set_deferred(true).unwrap();
        for (i, v) in mesh.vertices.chunks_exact_mut(10).enumerate() {
            v[0] += if i < 4 { 1.0 } else { -1.0 };
            // Deliberately tilt the shading normal well away from the plane.
            v[5] = 0.8;
            v[7] = 0.6;
        }
        for cutout in [false, true] {
            if cutout {
                for v in mesh.vertices.chunks_exact_mut(10).skip(4) {
                    v[2] = 0.1;
                }
                batches[1].blend = WorldBlendMode::AlphaTest;
            }
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_contact_ao(false);
            r.set_contact_shadows(false);
            let baseline = render_bytes(&mut r, &device, 4);
            r.set_contact_ao(true);
            r.set_contact_shadows(true);
            let contacts = render_bytes(&mut r, &device, 4);
            assert!(contacts == baseline, "false contact, cutout={cutout}");
            r.set_gtao(true);
            assert!(render_bytes(&mut r, &device, 4) == baseline, "false GTAO, cutout={cutout}");
            r.set_gtao(false);
        }
    }

    #[test]
    fn world_shared_texture_upload_is_scoped_to_live_renderers() {
        let _gpu = gpu_test_lock();
        let Some((device, mut first)) = test_renderer() else { return };
        let mut next = Renderer::new(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mesh, mut textures, batches) = test_world();
        let upload = |r: &mut Renderer, textures: &[WorldTexture]| {
            let mut sent = 0;
            r.upload_world_paced(&mesh, textures, &batches, None, 64, |_, n| {
                sent += n;
                Ok(())
            }).unwrap();
            sent
        };
        assert_eq!(upload(&mut first, &textures), 368 + 32);
        assert_eq!(upload(&mut next, &textures), 368);
        let mut changed = textures[0].clone();
        changed.width *= 2;
        assert!(super::shared_textures().get(&super::WorldTextureKey::new(&device, &changed)).is_none());
        drop(changed);
        std::sync::Arc::make_mut(&mut textures[0].data)[0] ^= 1;
        assert_eq!(upload(&mut next, &textures), 368 + 16);
        let key = super::WorldTextureKey::new(&device, &textures[1]);
        drop(first);
        drop(next);
        assert!(super::shared_textures().get(&key).and_then(std::sync::Weak::upgrade).is_none());
    }

    #[test]
    fn world_view_ranges_draw_only_visible_ranges() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        // Exercise the real world draw across an unaligned allowance,
        // including the last partial vertex chunk and both material maps.
        let mut charges = Vec::new();
        r.upload_world_paced(&mesh, &textures, &batches, None, 63, |_, n| {
            charges.push(n);
            Ok(())
        }).expect("upload world");
        assert_eq!(charges, [60, 60, 60, 60, 60, 20, 48, 16, 16]);
        // A refusal after the vertices must leave that world active.
        let mut sent = 0;
        let failed = r.upload_world_paced(&mesh, &textures, &batches, None, 64, |_, n| {
            if sent == 320 {
                return Err(RhiError::Backend("stop at indices".into()));
            }
            sent += n;
            Ok(())
        });
        assert!(failed.is_err());
        assert_eq!(sent, 320);
        // Frame 0 and 1: warm up (RearView is due on even frames).
        r.frame(None).expect("frame 0");
        r.frame(None).expect("frame 1");
        // Frame 2 (all three views due) with the full batches.
        let full_dc = r.frame(None).expect("frame 2").draw_calls;
        let full_primary = {
            device.poll(true);
            device
                .read_texture(r.primary_texture())
                .expect("read primary")
                .data
        };
        // Frame 3 (RearView skipped).
        r.frame(None).expect("frame 3");
        // Frame 4: Primary draws only batch 0 (quad A), ScopeLens only batch 1
        // (quad B), RearView nothing.
        r.set_world_view_ranges(
            0,
            &[WorldDrawRange {
                index_start: 0,
                index_count: 6,
                texture: 0,
            }],
        )
        .expect("primary ranges");
        r.set_world_view_ranges(
            1,
            &[WorldDrawRange {
                index_start: 6,
                index_count: 6,
                texture: 1,
            }],
        )
        .expect("scope ranges");
        r.set_world_view_ranges(2, &[]).expect("rear empty");
        let culled_dc = r.frame(None).expect("frame 4").draw_calls;
        // One draw less per view (the second batch) + two for the empty rear.
        assert_eq!(
            full_dc - culled_dc,
            4,
            "full {full_dc} vs culled {culled_dc} draw calls"
        );

        // Ranges that cover the full batches draw pixel-identical output to
        // the unculled full-batch path.
        r.set_world_view_ranges(
            0,
            &[
                WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 0,
                },
                WorldDrawRange {
                    index_start: 6,
                    index_count: 6,
                    texture: 1,
                },
            ],
        )
        .expect("primary full ranges");
        r.clear_world_view_ranges(1);
        r.clear_world_view_ranges(2);
        r.frame(None).expect("frame 5");
        r.frame(None).expect("frame 6");
        // Read back the Primary target of frame 6 (ranges covering the full
        // batches).
        let ranged_primary = {
            device.poll(true);
            device
                .read_texture(r.primary_texture())
                .expect("read primary")
                .data
        };
        assert_eq!(
            full_primary.len(),
            ranged_primary.len(),
            "primary size unchanged"
        );
        assert_eq!(
            full_primary, ranged_primary,
            "range draws must match the full-batch image pixel for pixel"
        );
    }

    #[test]
    fn world_view_ranges_validate_inputs_and_keep_previous_list() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        // No world yet: rejected.
        assert!(r
            .set_world_view_ranges(
                0,
                &[WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 0,
                }],
            )
            .is_err());
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        // Bad inputs are errors.
        for bad in [
            // Past the index buffer.
            WorldDrawRange {
                index_start: 6,
                index_count: 12,
                texture: 0,
            },
            // Not triangle aligned (start not a multiple of 3).
            WorldDrawRange {
                index_start: 1,
                index_count: 6,
                texture: 0,
            },
            // Not triangle aligned (count not a multiple of 3).
            WorldDrawRange {
                index_start: 0,
                index_count: 4,
                texture: 0,
            },
            // Unknown texture.
            WorldDrawRange {
                index_start: 0,
                index_count: 6,
                texture: 2,
            },
            // Empty range.
            WorldDrawRange {
                index_start: 0,
                index_count: 0,
                texture: 0,
            },
        ] {
            assert!(
                r.set_world_view_ranges(0, &[bad]).is_err(),
                "bad range {bad:?} must be rejected"
            );
        }
        // Unknown view index.
        assert!(r.set_world_view_ranges(9, &[]).is_err());
        // A valid list is stored, and a later invalid update keeps it.
        let good = [WorldDrawRange {
            index_start: 6,
            index_count: 6,
            texture: 1,
        }];
        r.set_world_view_ranges(0, &good).expect("valid ranges");
        let stored = r.world.as_ref().unwrap().view_ranges[0]
            .as_ref()
            .expect("ranges stored");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].index_start, 6);
        assert!(r
            .set_world_view_ranges(
                0,
                &[WorldDrawRange {
                    index_start: 0,
                    index_count: 99,
                    texture: 0,
                }],
            )
            .is_err());
        let stored = r.world.as_ref().unwrap().view_ranges[0]
            .as_ref()
            .expect("previous ranges kept");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].index_start, 6);
        // Clearing restores the full-batch path for the view.
        r.clear_world_view_ranges(0);
        assert!(r.world.as_ref().unwrap().view_ranges[0].is_none());
        // World draw call count of a view follows the stored list.
        let full = r.count_view_draw_calls(1);
        r.set_world_view_ranges(1, &[]).expect("empty ranges");
        assert_eq!(r.count_view_draw_calls(1), full - 2);
    }

    /// One 1x1 m horizontal quad (`y = 0`, local `0..1` in x/z) with the
    /// detail vertex layout (`pos(3f) uv(2f)`) and uv `0..1`.
    fn test_detail_mesh() -> DetailMesh {
        DetailMesh {
            // 1x1 m vertical quad in the YZ plane (`x = 0`), local 0..1.
            vertices: vec![
                0.0, 0.0, 0.0, 0.0, 1.0, //
                0.0, 1.0, 0.0, 1.0, 1.0, //
                0.0, 1.0, 1.0, 1.0, 0.0, //
                0.0, 0.0, 1.0, 0.0, 0.0,
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            models: vec![DetailModelRange {
                index_start: 0,
                index_count: 6,
                base_vertex: 0,
            }],
        }
    }

    /// One 2 m quad 1.5 m in front of the default Primary camera
    /// (`(7, 2.2, 0)` looking at `(0, 1, 0)`), opaque red atlas.
    fn test_detail_instance() -> DetailInstanceGpu {
        DetailInstanceGpu {
            pos: [5.5, 0.8, -1.0],
            scale: 2.0,
            yaw: 0.0,
            hemi: 1.0,
            sun: 1.0,
            wave: 0.0,
            bend: [0.0, 0.0],
        }
    }
    /// Draw calls of the next frame that renders all views (even frame
    /// index: RearView is due every 2nd frame), deterministic parity.
    fn even_frame_draws(r: &mut Renderer) -> u32 {
        loop {
            let rep = r.frame(None).expect("frame");
            if (r.frame_index() - 1) % 2 == 0 {
                return rep.draw_calls;
            }
        }
    }


    #[test]
    fn startup_upload_scope_splits_buffers_and_texture_rows() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let (skin, _, _) = skinned_test_quad();
        let atlas = || WorldTexture::rgba8(4, 4, vec![255; 64]);
        let charges = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = charges.clone();
        r.with_startup_uploads(16, move |_, bytes| {
            log.lock().unwrap().push(bytes);
            Ok(())
        }, |r| {
            r.set_details(&test_detail_mesh(), &atlas()).unwrap();
            assert_eq!(*charges.lock().unwrap(), [16, 16, 16, 16, 16, 16, 8, 16, 16, 16, 16]);
            r.set_skinned_mesh(&skin, &atlas()).unwrap();
            r.set_hud_skinned_mesh(HudLayer::Weapon, &skin, &atlas()).unwrap();
            r.set_ui_textures(vec![atlas(), atlas()]).unwrap();
            let vertices = [[0., 0.], [1., 0.], [0., 1.]].map(|pos| UiVertex {
                pos, uv: pos, color: [1.; 4], mode: 0, radius: 0.,
            });
            r.set_ui_frame(Some(UiFrame {
                vertices: vertices.to_vec(),
                indices: vec![0, 1, 2],
                batches: vec![crate::ui::UiBatch { index_range: 0..3, texture: 0 }],
                clips: Vec::new(),
            })).unwrap();
        });
        let log = charges.lock().unwrap();
        assert!(log.iter().all(|&n| n > 0 && n <= 16 && n % 4 == 0));
        assert_eq!(log.last(), Some(&12));
        drop(log);

        // Refuse the second chunk of an outfit. The candidate must not
        // change the active crowd or prevent a later retry of the same bit.
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writes = attempts.clone();
        let add = |r: &mut Renderer| {
            r.add_skinned_part(2, &skin, &atlas(), SkinnedMaterial::opaque())
        };
        let result = r.with_startup_uploads(16, move |_, n| {
            assert_eq!(n, 16);
            if writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                Ok(())
            } else {
                Err(RhiError::Backend("cancelled".into()))
            }
        }, &add);
        assert!(result.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(r.crowd_stats().meshes, 1);
        add(&mut r).unwrap();
        assert_eq!(r.crowd_stats().meshes, 2);

        // A cancelled atlas must not replace the previously complete table.
        let result = r.with_startup_uploads(16, |_, n| {
            if n == 16 { Err(RhiError::Backend("cancelled".into())) } else { Ok(()) }
        }, |r| r.set_ui_textures(vec![solid_texture([255; 4]), atlas(), atlas()]));
        assert!(result.is_err());
        assert_eq!(r.ui.textures.len(), 2);
        let rev = r.ui_texture_revision();
        assert!(!r.patch_ui_textures(rev, &[(2, atlas())]).unwrap());
        assert!(!r.patch_ui_textures(rev, &[(0, atlas()), (0, atlas())]).unwrap());
        charges.lock().unwrap().clear();
        let log = charges.clone();
        let result = r.with_startup_uploads(16, move |_, n| {
            log.lock().unwrap().push(n);
            Ok(())
        }, |r| r.patch_ui_textures(rev, &[(1, atlas())]));
        assert!(result.unwrap());
        assert_eq!(*charges.lock().unwrap(), [16, 16, 16, 16]);
        assert!(!r.patch_ui_textures(rev, &[(1, atlas())]).unwrap());
        assert_eq!(r.ui.textures.len(), 2);
        // No callback survives into ordinary runtime uploads.
        r.set_ui_textures(vec![atlas()]).unwrap();
        assert_eq!(r.ui.textures.len(), 1);
    }

    #[test]
    fn details_draw_instances_change_the_frame_and_clearing_restores_it() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        // `--details off`: nothing uploaded → zero detail draws.
        assert_eq!(r.details.draw_calls(0), 0);
        assert_eq!(r.details.draw_calls(1), 0);
        assert_eq!(r.details.draw_calls(2), 0);
        // Without an uploaded mesh a per-view update is a clean error.
        let draws = [DetailDraw {
            model: 0,
            first_instance: 0,
            instance_count: 1,
        }];
        let inst = [test_detail_instance()];
        assert!(r.set_details_view(0, &draws, &inst).is_err());

        // Invalid meshes / atlases are rejected without touching the state.
        let mut bad = test_detail_mesh();
        bad.models[0].index_count = 4;
        assert!(r.set_details(&bad, &solid_texture([255, 0, 0, 255])).is_err());
        assert!(r
            .set_details(&test_detail_mesh(), &WorldTexture::rgba8(2, 2, vec![0u8; 3]))
            .is_err());
        assert_eq!(r.details.draw_calls(0), 0);

        // Upload the model set + opaque red atlas: no instances yet → no
        // draw, image byte-identical to the baseline.
        let atlas = solid_texture([255, 40, 40, 255]);
        let stats = r.set_details(&test_detail_mesh(), &atlas).expect("set details");
        assert_eq!((stats.models, stats.vertices, stats.indices), (1, 4, 6));
        let resident = r.resident_geometry()[4];
        assert_eq!((resident.vertices, resident.indices), (4, 6));
        assert_eq!(resident.geometry_bytes, 4 * 20 + 6 * 4);
        assert_eq!(resident.texture_bytes, 16);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "details without instances must not change the frame"
        );

        // Out-of-range view / draw lists are rejected, keep previous state.
        assert!(r.set_details_view(9, &draws, &inst).is_err());
        assert!(r
            .set_details_view(
                0,
                &[DetailDraw {
                    model: 3,
                    first_instance: 0,
                    instance_count: 1,
                }],
                &inst
            )
            .is_err());
        assert!(r
            .set_details_view(
                0,
                &[DetailDraw {
                    model: 0,
                    first_instance: 1,
                    instance_count: 1,
                }],
                &inst
            )
            .is_err());

        // One instance in front of the Primary camera: the frame changes in
        // the lower (ground) half and the view records exactly one draw.
        r.set_details_view(0, &draws, &inst).expect("view 0 details");
        assert_eq!(r.details.draw_calls(0), 1);
        assert_eq!(r.details.draw_calls(1), 0);
        let on = render_bytes(&mut r, &device, 2);
        let changed = changed_pixels(&base, &on);
        assert!(changed > 0, "details instances must change the frame");
        // Draw call count grows by one per frame (Primary only).
        let on_draws = even_frame_draws(&mut r);
        assert_eq!(
            on_draws,
            base_draws + 1,
            "one detail draw per instance model and view"
        );
        // Red quad: red channel rises where the quad covers the ground.
        let (w, h) = r.primary_size();
        let mut lit_lower = 0usize;
        let mut lit_upper = 0usize;
        for (idx, (a, b)) in base
            .chunks_exact(4)
            .zip(on.chunks_exact(4))
            .enumerate()
        {
            if a != b && b[0] > a[0] {
                if idx / w as usize >= h as usize / 2 {
                    lit_lower += 1;
                } else {
                    lit_upper += 1;
                }
            }
        }
        assert!(
            lit_lower > 0,
            "details must light ground pixels (lower {lit_lower}, upper {lit_upper})"
        );

        // Clearing the view's draws restores the baseline bit-for-bit.
        r.set_details_view(0, &[], &[]).expect("clear view");
        assert_eq!(r.details.draw_calls(0), 0);
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "cleared details must restore the baseline"
        );
        // `clear_details` drops the uploaded mesh as well.
        r.set_details_view(0, &draws, &inst).expect("re-set view 0");
        r.clear_details();
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
    }

    #[test]
    fn details_also_draw_in_the_deferred_transparent_pass() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_deferred(true).expect("deferred");
        let base = render_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        r.set_details(&test_detail_mesh(), &solid_texture([255, 40, 40, 255]))
            .expect("set details");
        let draws = [DetailDraw {
            model: 0,
            first_instance: 0,
            instance_count: 1,
        }];
        r.set_details_view(0, &draws, &[test_detail_instance()])
            .expect("view 0");
        let on = render_bytes(&mut r, &device, 2);
        assert!(
            changed_pixels(&base, &on) > 0,
            "details must draw in the deferred sky pass"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws + 1);
        r.set_details_view(0, &[], &[]).expect("clear view");
        assert_eq!(render_bytes(&mut r, &device, 2), base);
    }

    pub(super) fn render_bytes(r: &mut Renderer, device: &Arc<dyn Device>, warm: u32) -> Vec<u8> {
        for _ in 0..warm {
            r.frame(None).expect("frame");
            device.poll(false);
        }
        device.poll(true);
        device
            .read_texture(r.primary_texture())
            .expect("read primary")
            .data
    }

    fn mean_lum(data: &[u8]) -> f64 {
        let mut sum = 0.0f64;
        for p in data.chunks_exact(4) {
            sum += 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64;
        }
        sum / (data.len() / 4).max(1) as f64
    }

    #[test]
    fn shadows_off_is_noop_and_on_darkens_never_brightens() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        // Explicit disabled settings (also with non-default fields) must be a
        // byte-identical no-op.
        r.set_shadows(ShadowSettings::default());
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "disabled shadows must not change the image"
        );
        r.set_shadows(ShadowSettings {
            enabled: false,
            resolution: 1024,
            cascades: 4,
            pcf_radius: 2,
            ..ShadowSettings::default()
        });
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "disabled shadows with non-default params must not change the image"
        );
        assert!(!r.shadows().enabled);
        let stat_off = r.shadow_frame_stat();
        assert!(!stat_off.enabled && stat_off.passes == 0 && stat_off.draw_calls == 0);

        // Out-of-range settings are sanitized (never panic).
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 0,
            cascades: 0,
            pcf_radius: 99,
            ..ShadowSettings::default()
        });
        assert_eq!(r.shadows().resolution, ShadowSettings::MIN_RESOLUTION);
        assert_eq!(r.shadows().cascades, 1);
        assert_eq!(r.shadows().pcf_radius, 2);

        // Enable shadows on the small test target.
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let on = render_bytes(&mut r, &device, 3);
        let mut darkened = 0u32;
        let mut brightened = 0u32;
        let mut ratio_sum = 0.0f64;
        for i in 0..(base.len() / 4) {
            let a = &base[i * 4..i * 4 + 4];
            let b = &on[i * 4..i * 4 + 4];
            let la = 0.2126 * a[0] as f32 + 0.7152 * a[1] as f32 + 0.0722 * a[2] as f32;
            let lb = 0.2126 * b[0] as f32 + 0.7152 * b[1] as f32 + 0.0722 * b[2] as f32;
            if la - lb > 4.0 {
                darkened += 1;
                ratio_sum += 1.0 - (lb as f64) / (la as f64).max(1.0);
            } else if lb - la > 1.5 {
                brightened += 1;
            }
        }
        assert!(
            darkened > 20,
            "shadows must darken visible pixels (got {darkened})"
        );
        assert_eq!(
            brightened, 0,
            "shadows must never brighten pixels (got {brightened})"
        );
        let mean_darkening = ratio_sum / darkened.max(1) as f64;
        assert!(
            mean_darkening >= 0.25,
            "shadowed pixels must be >= 25% darker on average (got {mean_darkening:.3})"
        );
        let stat_on = r.shadow_frame_stat();
        assert!(
            stat_on.enabled && stat_on.cascades == 2 && stat_on.passes >= 2 && stat_on.passes % 2 == 0,
            "shadow stat: {stat_on:?}"
        );
        assert!(stat_on.draw_calls > 0 && stat_on.triangles > 0);

        // Disabling restores the baseline image byte for byte. 4 frames: the
        // Primary composite samples the secondary view targets rendered in
        // the *previous* frames (RearView is updated every 2nd frame), so
        // wait until a shadow-free RearView has been rendered and composited.
        r.set_shadows(ShadowSettings::default());
        let restored = render_bytes(&mut r, &device, 4);
        let diff_count = base
            .chunks_exact(4)
            .zip(restored.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(
            diff_count, 0,
            "disabling shadows must restore the baseline image ({diff_count} px differ)"
        );
    }
    #[test]
    fn tonemap_none_is_noop_and_modes_change_the_image() {
        use crate::shadow::TonemapMode;
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        r.set_tonemap(TonemapSettings::default());
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "default tonemap (None, exposure 1.0) must be byte-identical"
        );
        assert_eq!(r.tonemap(), TonemapSettings::default());

        r.set_tonemap(TonemapSettings {
            exposure: 1.0,
            mode: TonemapMode::Reinhard,
        });
        let rein = render_bytes(&mut r, &device, 2);
        assert_ne!(rein, base, "Reinhard must change the image");
        assert!(
            mean_lum(&rein) < mean_lum(&base),
            "Reinhard must darken the image on average ({:.2} vs {:.2})",
            mean_lum(&rein),
            mean_lum(&base)
        );

        r.set_tonemap(TonemapSettings {
            exposure: 1.0,
            mode: TonemapMode::Aces,
        });
        let aces = render_bytes(&mut r, &device, 2);
        assert_ne!(aces, base, "ACES must change the image");
        assert!(
            (mean_lum(&aces) - mean_lum(&base)).abs() > 0.5,
            "ACES must shift the mean luminance"
        );

        r.set_tonemap(TonemapSettings {
            exposure: 0.5,
            mode: TonemapMode::None,
        });
        let half = render_bytes(&mut r, &device, 2);
        assert!(
            mean_lum(&half) < mean_lum(&base),
            "exposure 0.5 must darken the image"
        );

        // Non-finite input falls back to the default exposure; restoring the
        // default is a byte-exact no-op again.
        r.set_tonemap(TonemapSettings {
            exposure: f32::NAN,
            mode: TonemapMode::None,
        });
        assert_eq!(r.tonemap().exposure, 1.0);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
    }

    #[test]
    fn shadow_caster_alpha_test_classification() {
        use WorldBlendMode::*;
        // Transparent modes never enter the shadow pass; opaque batches use
        // the depth-only pipeline; only AlphaTest takes the textured path.
        assert_eq!(Renderer::shadow_caster_alpha_test(Opaque), Some(false));
        assert_eq!(Renderer::shadow_caster_alpha_test(AlphaTest), Some(true));
        assert_eq!(Renderer::shadow_caster_alpha_test(AlphaBlend), None);
        assert_eq!(Renderer::shadow_caster_alpha_test(Additive), None);
    }

    /// Horizontal quad above the test scene with two 2x2 base textures:
    /// index 0 = opaque (`a = 255`), index 1 = fully cut out (`a = 0`).
    fn flat_world_quad(
        y: f32,
        texture: u32,
        blend: WorldBlendMode,
    ) -> (WorldMesh, Vec<WorldTexture>, Vec<MaterialBatch>) {
        let mut vertices: Vec<f32> = Vec::new();
        for (x, z, u, v) in [
            (-3.0f32, -3.0f32, 0.0f32, 0.0f32),
            (3.0, -3.0, 1.0, 0.0),
            (3.0, 3.0, 1.0, 1.0),
            (-3.0, 3.0, 0.0, 1.0),
        ] {
            vertices.extend_from_slice(&[x, y, z, u, v, 0.0, 1.0, 0.0, 0.0, 0.0]);
        }
        let indices = vec![0, 1, 2, 0, 2, 3];
        let textures = vec![
            solid_texture([230, 230, 230, 255]),
            solid_texture([230, 230, 230, 0]),
        ];
        let batches = vec![MaterialBatch {
            index_start: 0,
            index_count: 6,
            texture,
            blend,
            ..Default::default()
        }];
        (WorldMesh { vertices, indices }, textures, batches)
    }

    /// Alpha-test world batches (`flora\leaf_wave` etc.) must cast cut-out
    /// shadows: the alpha-tested shadow pipeline samples the material base
    /// texture and discards below the alpha-test cutoff. With an opaque
    /// texture it casts the same shadow as an opaque batch; with an
    /// all-transparent texture it casts no shadow at all.
    #[test]
    fn alpha_test_world_batches_cast_cutout_shadows() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        // The world-less baseline (test-scene ground and boxes) is also the
        // shadow receiver of this test: keep the test geometry on top of the
        // loaded quad explicitly (plan 52 §4.2 hides it for real levels).
        r.set_test_scene_mode(TestSceneMode::On);
        let empty = render_bytes(&mut r, &device, 4);
        let empty_stat = r.shadow_frame_stat();

        // Opaque quad above the test scene: visible and casting a shadow.
        let (mesh, textures, batches) = flat_world_quad(3.5, 0, WorldBlendMode::Opaque);
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("opaque world");
        let opaque = render_bytes(&mut r, &device, 4);
        let opaque_stat = r.shadow_frame_stat();
        assert_ne!(opaque, empty, "opaque quad must appear in the frame");
        let mut darkened = 0u32;
        for i in 0..(empty.len() / 4) {
            let a = &empty[i * 4..i * 4 + 4];
            let b = &opaque[i * 4..i * 4 + 4];
            let la = 0.2126 * a[0] as f32 + 0.7152 * a[1] as f32 + 0.0722 * a[2] as f32;
            let lb = 0.2126 * b[0] as f32 + 0.7152 * b[1] as f32 + 0.0722 * b[2] as f32;
            if la - lb > 4.0 {
                darkened += 1;
            }
        }
        assert!(
            darkened > 30,
            "the opaque quad must cast a visible shadow (darkened {darkened})"
        );

        // Same quad/material as AlphaTest with a fully opaque texture: the
        // alpha-tested shadow pipeline must cast the identical depth and the
        // main pass must draw the identical cutout.
        let (mesh, textures, batches) = flat_world_quad(3.5, 0, WorldBlendMode::AlphaTest);
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("alpha-test world");
        let alpha_opaque = render_bytes(&mut r, &device, 4);
        assert_eq!(
            alpha_opaque, opaque,
            "alpha-test with alpha = 1 must match the opaque quad pixel for pixel"
        );
        let alpha_opaque_stat = r.shadow_frame_stat();
        assert_eq!(
            alpha_opaque_stat.triangles, opaque_stat.triangles,
            "alpha-test caster must process the same triangles"
        );

        // AlphaTest with an all-transparent texture: every shadow fragment is
        // discarded (`base.a < 0.5`), so the frame equals the world-less
        // baseline exactly (the caster is drawn but contributes no depth).
        let (mesh, textures, batches) = flat_world_quad(3.5, 1, WorldBlendMode::AlphaTest);
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("cutout world");
        let cutout = render_bytes(&mut r, &device, 4);
        assert_eq!(
            cutout, empty,
            "all-transparent alpha-test foliage must not cast a shadow or draw"
        );
        let cutout_stat = r.shadow_frame_stat();
        assert_eq!(
            cutout_stat.triangles, opaque_stat.triangles,
            "the cutout caster is still submitted to the alpha-tested shadow pipeline"
        );
        assert!(
            empty_stat.draw_calls < cutout_stat.draw_calls,
            "world shadow ranges add draw calls ({} vs {})",
            empty_stat.draw_calls,
            cutout_stat.draw_calls
        );
    }

    /// Skinned meshes (legacy per-instance and batched paths) must cast
    /// shadows: the shadow pass repeats their draw calls and the lifted quad
    /// darkens the ground below it.
    #[test]
    fn skinned_mesh_casts_shadow_when_enabled() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let without = render_bytes(&mut r, &device, 4);
        let stat_without = r.shadow_frame_stat();
        // Horizontal 6x6 quad at y = 0 (bind pose), one bone; the instances
        let v = |x: f32, z: f32, u: f32, w: f32| crate::skinned::SkinnedVertex {
            position: [x, 0.0, z],
            uv: [u, w],
            normal: [0.0, 1.0, 0.0],
            bones: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        let quad = SkinnedMesh {
            vertices: vec![
                v(-3.0, -3.0, 0.0, 0.0),
                v(3.0, -3.0, 1.0, 0.0),
                v(3.0, 3.0, 1.0, 1.0),
                v(-3.0, 3.0, 0.0, 1.0),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            bone_count: 1,
        };
        let white = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        r.set_skinned_mesh(&quad, &white).expect("skinned mesh");
        let instances = [SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(0.0, 3.5, 0.0)),
            tint: [1.0, 1.0, 1.0, 1.0],
            skin: &[Mat4::IDENTITY],
        }];

        // Legacy per-instance path.
        r.set_skinned_instances(&instances).expect("instances");
        let with_legacy = render_bytes(&mut r, &device, 4);
        let stat_legacy = r.shadow_frame_stat();
        // Same frame parity as `without` (4 frames each): one extra draw call
        // and 2 triangles per cascade per active view.
        assert_eq!(
            stat_legacy.draw_calls,
            stat_without.draw_calls + 2 * 2,
            "legacy skinned instances must add one shadow draw call per cascade/view"
        );
        assert_eq!(
            stat_legacy.triangles,
            stat_without.triangles + 2 * 2 * 2,
            "legacy skinned quad must add its 2 triangles per cascade/view"
        );
        let mut darkened = 0u32;
        let mut brightened = 0u32;
        for i in 0..(without.len() / 4) {
            let a = &without[i * 4..i * 4 + 4];
            let b = &with_legacy[i * 4..i * 4 + 4];
            let la = 0.2126 * a[0] as f32 + 0.7152 * a[1] as f32 + 0.0722 * a[2] as f32;
            let lb = 0.2126 * b[0] as f32 + 0.7152 * b[1] as f32 + 0.0722 * b[2] as f32;
            if la - lb > 4.0 {
                darkened += 1;
            } else if lb - la > 4.0 {
                brightened += 1;
            }
        }
        assert!(
            darkened > 30,
            "the lifted skinned quad must cast a visible shadow (darkened {darkened})"
        );
        assert!(
            brightened > 30,
            "the lit skinned quad itself must be visible (brightened {brightened})"
        );

        // Batched path (one draw call for all instances).
        r.set_skinned_instances(&[]).expect("clear instances");
        r.set_skinned_batch(&instances).expect("batch");
        let with_batch = render_bytes(&mut r, &device, 4);
        let stat_batch = r.shadow_frame_stat();
        assert_eq!(
            stat_batch.draw_calls,
            stat_without.draw_calls + 2 * 2,
            "batched skinned mesh must add one shadow draw call per cascade/view"
        );
        assert_eq!(
            stat_batch.triangles,
            stat_without.triangles + 2 * 2 * 2,
            "batched skinned quad must add its 2 triangles per cascade/view"
        );
        assert_eq!(
            with_batch, with_legacy,
            "batched and legacy skinned paths must produce the same image"
        );
    }

    /// Alpha-test material flag on the skinned mesh: absent before the mesh
    /// upload, default `false` (depth-only casters) after every upload, and
    /// settable/gettable through `set_skinned_material` / `skinned_material`.
    #[test]
    fn skinned_material_defaults_to_opaque_and_resets_on_mesh_upload() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        assert_eq!(r.skinned_material(), None);
        assert!(
            r.set_skinned_material(SkinnedMaterial::alpha_test()).is_err(),
            "set_skinned_material without an uploaded mesh must report an error"
        );
        let (mesh, tex, _instances) = skinned_test_quad();
        r.set_skinned_mesh(&mesh, &tex).expect("skinned mesh");
        assert_eq!(
            r.skinned_material(),
            Some(SkinnedMaterial::default()),
            "a freshly uploaded skinned mesh must default to opaque (depth-only)"
        );
        assert_eq!(r.skinned_material().unwrap().alpha_test, false);
        r.set_skinned_material(SkinnedMaterial::alpha_test())
            .expect("alpha-test material");
        assert_eq!(r.skinned_material(), Some(SkinnedMaterial::alpha_test()));
        // Re-uploading a mesh resets the flags (no stale cutout state).
        r.set_skinned_mesh(&mesh, &tex).expect("re-upload");
        assert_eq!(
            r.skinned_material(),
            Some(SkinnedMaterial::opaque()),
            "a new mesh upload must reset the material flag"
        );
    }

    /// Alpha-tested skinned casters (both the batched and the legacy
    /// per-instance path) must cast cutout shadows: with `alpha_test = true`
    /// the shadow fragment stage samples the skinned albedo texture and
    /// discards below alpha 0.5. An opaque texture casts the same shadow as
    /// the default depth-only path (pixel-for-pixel), an all-transparent
    /// texture casts none (`alpha_test = false` still casts a solid blob).
    /// The skinned colour pass is unchanged, so the quad itself stays visible
    /// in every frame.
    #[test]
    fn alpha_test_skinned_casters_cast_cutout_shadows() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let empty = render_bytes(&mut r, &device, 4);
        let stat_empty = r.shadow_frame_stat();

        // Helper: count pixels significantly darker in `a` than in `b`.
        fn count_darker(a: &[u8], b: &[u8]) -> u32 {
            let mut n = 0u32;
            for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
                let la =
                    0.2126 * pa[0] as f32 + 0.7152 * pa[1] as f32 + 0.0722 * pa[2] as f32;
                let lb =
                    0.2126 * pb[0] as f32 + 0.7152 * pb[1] as f32 + 0.0722 * pb[2] as f32;
                if la + 4.0 < lb {
                    n += 1;
                }
            }
            n
        }

        let (mesh, opaque_tex, instances) = skinned_test_quad();
        let clear_tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 0].repeat(4));

        // 1. Opaque texture, default material (`alpha_test = false`): the
        //    depth-only skinned shadow pipeline casts the solid shadow.
        r.set_skinned_mesh(&mesh, &opaque_tex).expect("skinned mesh");
        r.set_skinned_batch(&instances).expect("batch");
        let solid_opaque = render_bytes(&mut r, &device, 4);
        let stat_solid = r.shadow_frame_stat();
        assert!(
            count_darker(&solid_opaque, &empty) > 30,
            "the opaque skinned quad must cast a visible shadow"
        );
        assert!(
            stat_solid.draw_calls > stat_empty.draw_calls
                && stat_solid.triangles > stat_empty.triangles,
            "the skinned caster must be submitted to the shadow pass"
        );
        assert_eq!(r.skinned_material(), Some(SkinnedMaterial::opaque()));

        // 2. Opaque texture, `alpha_test = true`: routed to the cutout
        //    pipeline, every texel passes the 0.5 cutoff -> identical image
        //    and identical shadow counters (caster not skipped).
        r.set_skinned_material(SkinnedMaterial::alpha_test())
            .expect("alpha-test material");
        let cutout_opaque = render_bytes(&mut r, &device, 4);
        let stat_cutout_opaque = r.shadow_frame_stat();
        assert_eq!(
            cutout_opaque, solid_opaque,
            "alpha-test with alpha = 1 must match the depth-only skinned caster pixel for pixel"
        );
        assert_eq!(
            stat_cutout_opaque.draw_calls, stat_solid.draw_calls,
            "routing to the alpha-test skinned pipeline must not change draw calls"
        );
        assert_eq!(
            stat_cutout_opaque.triangles, stat_solid.triangles,
            "routing to the alpha-test skinned pipeline must not change triangles"
        );

        // 3. All-transparent texture: flag off casts the solid blob, flag on
        //    discards every shadow fragment (the colour pass still draws the
        //    quad, so compare the two flag states against each other).
        r.set_skinned_mesh(&mesh, &clear_tex)
            .expect("transparent skinned mesh");
        r.set_skinned_batch(&instances).expect("batch");
        r.set_skinned_material(SkinnedMaterial::opaque())
            .expect("opaque material");
        let solid = render_bytes(&mut r, &device, 4);
        let stat_blob = r.shadow_frame_stat();
        r.set_skinned_material(SkinnedMaterial::alpha_test())
            .expect("alpha-test material");
        let cutout = render_bytes(&mut r, &device, 4);
        let stat_cutout = r.shadow_frame_stat();
        eprintln!(
            "alpha-test skinned cutout (forward, 128x72): solid-vs-cutout {} px darker >4 LSB, \
             solid-vs-empty {} px darker, shadow draws {} / tris {} (blob {} / {})",
            count_darker(&solid, &cutout),
            count_darker(&solid, &empty),
            stat_cutout.draw_calls,
            stat_cutout.triangles,
            stat_blob.draw_calls,
            stat_blob.triangles
        );
        assert!(
            count_darker(&solid, &cutout) > 30,
            "the all-transparent texture must remove the shadow when alpha_test is on \
             (solid blob still cast when off)"
        );
        assert_eq!(
            stat_cutout.draw_calls, stat_blob.draw_calls,
            "cutout skinned casters are still submitted to the shadow pass"
        );
        assert_eq!(
            stat_cutout.triangles, stat_blob.triangles,
            "cutout skinned casters draw the same triangles (discard happens in FS)"
        );

        // 4. Legacy per-instance skinned path: same cutout behaviour and
        //    pixel parity with the batched path.
        r.set_skinned_batch(&[]).expect("clear batch");
        r.set_skinned_instances(&instances).expect("instances");
        r.set_skinned_material(SkinnedMaterial::alpha_test())
            .expect("alpha-test material");
        let cutout_legacy = render_bytes(&mut r, &device, 4);
        assert_eq!(
            cutout_legacy, cutout,
            "legacy and batched alpha-test skinned shadow paths must match"
        );
        r.set_skinned_material(SkinnedMaterial::opaque())
            .expect("opaque material");
        let solid_legacy = render_bytes(&mut r, &device, 4);
        assert_eq!(
            solid_legacy, solid,
            "legacy and batched depth-only skinned shadow paths must match"
        );

        // 5. Deferred-lite shares the same shadow pass: the cutout difference
        //    between flag off/on must persist with `--deferred`.
        r.set_skinned_instances(&[]).expect("clear instances");
        r.set_skinned_batch(&instances).expect("batch");
        r.set_deferred(true).expect("enable deferred");
        r.set_skinned_material(SkinnedMaterial::opaque())
            .expect("opaque material");
        let solid_deferred = render_bytes(&mut r, &device, 4);
        r.set_skinned_material(SkinnedMaterial::alpha_test())
            .expect("alpha-test material");
        let cutout_deferred = render_bytes(&mut r, &device, 4);
        eprintln!(
            "alpha-test skinned cutout (deferred, 128x72): solid-vs-cutout {} px darker >4 LSB",
            count_darker(&solid_deferred, &cutout_deferred)
        );
        assert!(
            count_darker(&solid_deferred, &cutout_deferred) > 30,
            "deferred-lite shadow pass must also discard cut-out skinned fragments"
        );
        r.set_deferred(false).expect("disable deferred");
    }

    /// Per-cascade shadow caster ranges (`set_world_shadow_ranges`): the
    /// shadow depth pass of a cascade draws exactly its list, a cascade
    /// without a list keeps the view scene ranges, lists equal to the scene
    /// ranges reproduce the identical image + counters, invalid lists are
    /// rejected and `clear_world_shadow_ranges` restores the scene ranges.
    #[test]
    fn world_shadow_ranges_validate_and_drive_the_shadow_pass() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        // No world ranges set: every view draws the two batches.
        let batch_ranges: Vec<WorldDrawRange> = batches
            .iter()
            .map(|b| WorldDrawRange {
                index_start: b.index_start,
                index_count: b.index_count,
                texture: b.texture,
            })
            .collect();
        // Validation (before shadows are even on).
        assert!(r.set_world_shadow_ranges(0, 0, &batch_ranges).is_ok());
        assert!(r
            .set_world_shadow_ranges(
                9,
                0,
                &[WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 0,
                }]
            )
            .is_err());
        assert!(r
            .set_world_shadow_ranges(
                0,
                4,
                &[WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 0,
                }]
            )
            .is_err());
        assert!(r
            .set_world_shadow_ranges(
                0,
                0,
                &[WorldDrawRange {
                    index_start: 0,
                    index_count: 12,
                    texture: 9,
                }]
            )
            .is_err());
        assert!(r
            .set_world_shadow_ranges(
                0,
                0,
                &[WorldDrawRange {
                    index_start: 1,
                    index_count: 6,
                    texture: 0,
                }]
            )
            .is_err());
        for vi in 0..3 {
            r.clear_world_shadow_ranges(vi, 0);
        }

        // Shadows on, no per-cascade lists (baseline).
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let base = render_bytes(&mut r, &device, 4);
        let base_stat = r.shadow_frame_stat();
        assert!(base_stat.enabled && base_stat.passes > 0 && base_stat.draw_calls > 0);

        // Lists covering the scene ranges reproduce image + counters exactly.
        for vi in 0..3 {
            for c in 0..2 {
                r.set_world_shadow_ranges(vi, c, &batch_ranges)
                    .expect("shadow ranges");
            }
        }
        let same = render_bytes(&mut r, &device, 4);
        assert_eq!(same, base, "full caster lists must be pixel-identical");
        let full_stat = r.shadow_frame_stat();
        assert_eq!(full_stat.draw_calls, base_stat.draw_calls);
        assert_eq!(full_stat.triangles, base_stat.triangles);
        assert_eq!(full_stat.passes, base_stat.passes);

        // Cascade 0 empty, cascade 1 only quad A (2 triangles). The 4-frame
        // window ends on an odd frame (Primary + ScopeLens active, RearView
        // skipped): per view cascade 0 loses 2 batch draws (2 triangles each)
        // and cascade 1 loses 1 draw (2 triangles) = 3 draws / 6 triangles
        // per active view.
        let quad_a = [WorldDrawRange {
            index_start: 0,
            index_count: 6,
            texture: 0,
        }];
        for vi in 0..3 {
            r.set_world_shadow_ranges(vi, 0, &[]).expect("cascade 0");
            r.set_world_shadow_ranges(vi, 1, &quad_a)
                .expect("cascade 1");
        }
        let _ = render_bytes(&mut r, &device, 4);
        let culled_stat = r.shadow_frame_stat();
        assert_eq!(
            culled_stat.draw_calls,
            base_stat.draw_calls - 6,
            "culled per-cascade lists must drop 3 shadow draws per active view"
        );
        assert_eq!(
            culled_stat.triangles,
            base_stat.triangles - 12,
            "culled per-cascade lists must drop 6 shadow triangles per active view"
        );
        assert_eq!(culled_stat.passes, base_stat.passes);

        // Clearing restores the scene ranges (same counters as baseline).
        for vi in 0..3 {
            r.clear_world_shadow_ranges(vi, 0);
            r.clear_world_shadow_ranges(vi, 1);
        }
        let _ = render_bytes(&mut r, &device, 4);
        let restored = r.shadow_frame_stat();
        assert_eq!(restored.draw_calls, base_stat.draw_calls);
        assert_eq!(restored.triangles, base_stat.triangles);
    }
    fn test_renderer_mode(hdr: bool) -> Option<(Arc<dyn Device>, Renderer)> {
        let device = test_device()?;
        let renderer = Renderer::new(
            device.clone(),
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr,
            },
        )
        .ok()?;
        Some((device, renderer))
    }

    /// External shader files + compilation cache, end to end on the real
    /// device: the cold run compiles every shader to SPIR-V (cache misses)
    /// and persists `pipeline_cache.bin`; the warm run with the same device
    /// and cache directory serves all shaders from the SPIR-V cache.
    #[test]
    fn shader_cache_cold_populates_and_warm_run_hits() {
        let _gpu = gpu_test_lock();
        let root = std::env::temp_dir().join(format!(
            "gwe-shader-cache-gpu-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let opts = crate::shader_files::ShaderFileOptions {
            dir: Some(crate::shader_files::canonical_shader_dir()),
            cache: true,
            pipeline_cache: None,
            cache_clear: false,
            sync: true,
            force_sync: false,
        };
        crate::shader_files::init_shader_files(Some(&root), &opts).unwrap();
        let config = || RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        };
        let Some(device) = test_device() else {
            crate::shader_files::init_shader_files(
                None,
                &crate::shader_files::ShaderFileOptions::default(),
            )
            .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            return;
        };

        let t0 = std::time::Instant::now();
        let cold = Renderer::new(device.clone(), config()).expect("cold renderer");
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (hits_cold, misses_cold, bytes_cold) = crate::shader_cache::stats();
        assert_eq!(hits_cold, 0, "cold run must not hit the shader cache");
        assert!(
            misses_cold >= 13,
            "cold run must compile the startup shaders, got {misses_cold}"
        );
        assert!(bytes_cold > 0);
        // A cache root must never acquire copies of installed sources.
        assert!(!root.join(crate::shader_files::SHADER_SUBDIR).exists());
        let cache_dir = root.join(crate::shader_files::CACHE_SUBDIR);
        let cache_files = std::fs::read_dir(&cache_dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().and_then(|x| x.to_str()) == Some("cache"))
            .count();
        assert_eq!(cache_files as u64, misses_cold, "one container per compiled shader");
        drop(cold);
        // Renderer::drop persists the Vulkan pipeline cache blob.
        let pc_path = cache_dir.join("pipeline_cache.bin");
        let pc_len = std::fs::metadata(&pc_path).map(|m| m.len()).unwrap_or(0);
        log::info!(
            "shader cache test: cold {cold_ms:.1} ms, {misses_cold} misses, {bytes_cold} SPIR-V bytes, pipeline cache blob {pc_len} bytes"
        );
        assert!(pc_len > 0, "pipeline_cache.bin must be written on shutdown");

        let t1 = std::time::Instant::now();
        let warm = Renderer::new(device.clone(), config()).expect("warm renderer");
        let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let (hits_warm, misses_warm, _) = crate::shader_cache::stats();
        log::info!(
            "shader cache test: warm {warm_ms:.1} ms, {hits_warm} hits, {misses_warm} misses"
        );
        eprintln!(
            "shader cache timing: cold {cold_ms:.1} ms ({misses_cold} misses, {bytes_cold} SPIR-V bytes, pipeline blob {pc_len} B) vs warm {warm_ms:.1} ms ({hits_warm} hits, {misses_warm} misses)"
        );
        assert_eq!(misses_warm, 0, "warm run must rebuild nothing");
        assert!(
            hits_warm >= 13,
            "warm run must serve all startup shaders from cache, got {hits_warm}"
        );
        drop(warm);

        crate::shader_files::init_shader_files(
            None,
            &crate::shader_files::ShaderFileOptions::default(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "gwe-render-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Stub RHI device for capability tests: counts texture creations and
    /// returns a dummy texture without touching a GPU.
    struct StubGpu;

    struct StubDevice {
        caps: gwe_rhi::Capabilities,
        texture_creations: std::sync::atomic::AtomicUsize,
    }

    impl StubDevice {
        fn new(bc_textures: bool) -> Self {
            Self {
                caps: gwe_rhi::Capabilities {
                    bc_textures,
                    ..Default::default()
                },
                texture_creations: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn texture_creations(&self) -> usize {
            self.texture_creations.load(Ordering::SeqCst)
        }

        fn dummy_texture(&self, desc: &TextureDesc) -> TextureResource {
            self.texture_creations.fetch_add(1, Ordering::SeqCst);
            TextureResource::new(
                gwe_rhi::Texture::new(StubGpu),
                TextureView::new(StubGpu),
                desc.width,
                desc.height,
                desc.format,
            )
        }
    }

    impl Device for StubDevice {
        fn adapter_info(&self) -> gwe_rhi::AdapterInfo {
            gwe_rhi::AdapterInfo::default()
        }

        fn capabilities(&self) -> gwe_rhi::Capabilities {
            self.caps.clone()
        }

        fn create_buffer(&self, _desc: &BufferDesc) -> Result<Buffer, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn write_buffer(&self, _buffer: &Buffer, _offset: u64, _data: &[u8]) {}

        fn create_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
            Ok(self.dummy_texture(desc))
        }

        fn create_texture_with_data(
            &self,
            desc: &TextureDesc,
            _data: &[u8],
        ) -> Result<TextureResource, RhiError> {
            Ok(self.dummy_texture(desc))
        }

        fn create_texture_with_mips(
            &self,
            desc: &TextureDesc,
            _mips: &[TextureMipData<'_>],
        ) -> Result<TextureResource, RhiError> {
            Ok(self.dummy_texture(desc))
        }

        fn create_sampler(&self, _desc: &SamplerDesc) -> Result<Sampler, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn create_shader(&self, _desc: &ShaderDesc) -> Result<Shader, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn create_bind_group_layout(
            &self,
            _desc: &BindGroupLayoutDesc,
        ) -> Result<BindGroupLayout, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn create_bind_group(&self, _desc: &BindGroupDesc) -> Result<BindGroup, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn create_pipeline(&self, _desc: &PipelineDesc) -> Result<Pipeline, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn begin_encoder(&self, _label: &str) -> Result<Box<dyn CommandEncoder>, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn submit(&self, _commands: Vec<gwe_rhi::FinishedCommands>) -> Result<(), RhiError> {
            Ok(())
        }

        fn poll(&self, _wait: bool) {}

        fn read_texture(&self, _texture: &gwe_rhi::Texture) -> Result<gwe_rhi::TextureData, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn configure_surface(
            &self,
            _surface: &gwe_rhi::Surface,
            _width: u32,
            _height: u32,
            _vsync: bool,
        ) -> Result<Format, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn acquire_frame(&self, _surface: &gwe_rhi::Surface) -> Result<SurfaceFrame, RhiError> {
            Err(RhiError::Unsupported("stub device".into()))
        }

        fn present(&self, _frame: SurfaceFrame) -> Result<(), RhiError> {
            Ok(())
        }
    }

    /// T3: an adapter without BC support gets a named error before any
    /// texture is created; RGBA8 still uploads and an adapter with BC support
    /// uploads BC as before.
    #[test]
    fn bc_texture_upload_requires_device_bc_capability() {
        use crate::world::WorldTextureFormat as Wf;
        let bc_cases = [
            (WorldTexture::compressed(8, 8, Wf::Bc1, 1, vec![0u8; 32]), "bc1"),
            (WorldTexture::compressed(8, 8, Wf::Bc2, 1, vec![0u8; 64]), "bc2"),
            (WorldTexture::compressed(8, 8, Wf::Bc3, 1, vec![0u8; 64]), "bc3"),
            (WorldTexture::compressed(8, 8, Wf::Bc4, 1, vec![0u8; 32]), "bc4"),
            (WorldTexture::compressed(8, 8, Wf::Bc5, 1, vec![0u8; 64]), "bc5"),
            (
                WorldTexture::compressed(12, 20, Wf::Bc1, 1, vec![0u8; 3 * 5 * 8]),
                "bc1-12x20",
            ),
        ];
        let no_bc = StubDevice::new(false);
        for (texture, label) in &bc_cases {
            let label = *label;
            let err = upload_world_texture(&no_bc, label, texture).expect_err("BC must be refused");
            assert!(matches!(err, RhiError::Unsupported(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains(label), "{msg}");
            assert_eq!(
                no_bc.texture_creations(),
                0,
                "no BC texture may reach the RHI without BC support"
            );
        }
        // Uncompressed textures are unaffected on the same adapter.
        upload_world_texture(&no_bc, "rgba", &solid_texture([255, 0, 0, 255])).unwrap();
        assert_eq!(no_bc.texture_creations(), 1);
        // With BC support every BC format uploads as before.
        let with_bc = StubDevice::new(true);
        for (texture, label) in &bc_cases {
            upload_world_texture(&with_bc, label, texture).expect("BC upload with support");
        }
        assert_eq!(with_bc.texture_creations(), bc_cases.len());
    }

    /// K1: `--shader-cache off` disables both engine caches — no SPIR-V
    /// entries and no `pipeline_cache.bin`; the separate `--pipeline-cache
    /// on` re-enables only the PSO cache.
    #[test]
    fn shader_cache_off_disables_pipeline_cache_writes() {
        let _gpu = gpu_test_lock();
        let root = temp_root("cache-off");
        std::fs::create_dir_all(&root).unwrap();
        let config = || RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        };
        let Some(device) = test_device() else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        let off = crate::shader_files::ShaderFileOptions {
            dir: Some(crate::shader_files::canonical_shader_dir()),
            cache: false,
            ..Default::default()
        };
        crate::shader_files::init_shader_files(Some(&root), &off).unwrap();
        assert!(!crate::shader_files::pipeline_cache_enabled());
        let r = Renderer::new(device.clone(), config()).expect("renderer with caches off");
        assert!(
            r.pipeline_cache_writer.is_none(),
            "no PSO writer with --shader-cache off"
        );
        drop(r);
        let cache_dir = root.join(crate::shader_files::CACHE_SUBDIR);
        assert!(
            !cache_dir.join("pipeline_cache.bin").exists(),
            "no PSO cache write when --shader-cache off"
        );
        let entries = std::fs::read_dir(&cache_dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(entries, 0, "no shader cache entries when --shader-cache off");

        // Explicit PSO cache re-enable (SPIR-V cache stays off).
        let pso_only = crate::shader_files::ShaderFileOptions {
            dir: Some(crate::shader_files::canonical_shader_dir()),
            cache: false,
            pipeline_cache: Some(true),
            ..Default::default()
        };
        crate::shader_files::init_shader_files(Some(&root), &pso_only).unwrap();
        let r = Renderer::new(device, config()).expect("renderer with PSO cache only");
        assert!(r.pipeline_cache_writer.is_some());
        drop(r);
        assert!(
            cache_dir.join("pipeline_cache.bin").is_file(),
            "pipeline_cache.bin must be written on shutdown"
        );
        let cache_files = std::fs::read_dir(&cache_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref().unwrap().path().extension().and_then(|x| x.to_str()) == Some("cache")
            })
            .count();
        assert_eq!(cache_files, 0, "SPIR-V cache stays off");
        crate::shader_files::init_shader_files(
            None,
            &crate::shader_files::ShaderFileOptions::default(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// K2: periodic snapshots are rate limited by the 30 s schedule, an
    /// unchanged blob is not re-queued and the frame only hands the blob to
    /// the background writer (no synchronous file write in the frame).
    #[test]
    fn pipeline_cache_snapshots_are_async_and_deduplicated() {
        let _gpu = gpu_test_lock();
        let root = temp_root("pso-async");
        std::fs::create_dir_all(&root).unwrap();
        let Some(device) = test_device() else {
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        crate::shader_files::init_shader_files(
            Some(&root),
            &crate::shader_files::ShaderFileOptions {
                dir: Some(crate::shader_files::canonical_shader_dir()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut r = Renderer::new(
            device,
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr: true,
            },
        )
        .expect("renderer");
        let submitted_init = {
            let writer = r.pipeline_cache_writer.as_ref().expect("PSO writer");
            let submitted = writer.submitted();
            assert!(submitted <= 1, "init queues at most one snapshot");
            submitted
        };
        // Not due before 30 s.
        r.maybe_persist_pipeline_cache_at(
            std::time::Instant::now() + std::time::Duration::from_secs(29),
        );
        assert_eq!(
            r.pipeline_cache_writer.as_ref().unwrap().submitted(),
            submitted_init
        );
        // Due after 30 s, but the blob is unchanged → no new snapshot.
        r.maybe_persist_pipeline_cache_at(
            std::time::Instant::now() + std::time::Duration::from_secs(31),
        );
        assert_eq!(
            r.pipeline_cache_writer.as_ref().unwrap().submitted(),
            submitted_init,
            "unchanged PSOs are not rewritten"
        );
        // A normal frame stays off the file I/O path: it only reaches the
        // (rate limited) snapshot scheduler and the background writer.
        let _ = r.frame(None).expect("frame");
        assert_eq!(
            r.pipeline_cache_writer.as_ref().unwrap().errors(),
            0,
            "no write errors"
        );
        drop(r);
        let pc_path = root
            .join(crate::shader_files::CACHE_SUBDIR)
            .join("pipeline_cache.bin");
        assert!(
            pc_path.is_file(),
            "pipeline_cache.bin must exist after shutdown"
        );
        crate::shader_files::init_shader_files(
            None,
            &crate::shader_files::ShaderFileOptions::default(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// HDR pipeline: scene targets are `Rgba16Float` and tone mapping runs in
    /// the Primary Composite pass. With `tonemap none` / exposure 1 the LDR
    /// output matches the legacy in-shader path within float16 rounding
    /// (<= 1 LSB per channel); Reinhard / ACES / exposure still apply.
    #[test]
    fn hdr_pipeline_matches_legacy_within_rounding_and_tonemaps() {
        let _gpu = gpu_test_lock();
        let Some((device_h, mut h)) = test_renderer_mode(true) else {
            return;
        };
        let Some((device_l, mut l)) = test_renderer_mode(false) else {
            return;
        };
        assert!(h.hdr && !l.hdr);
        let shadows = ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        };
        h.set_shadows(shadows);
        l.set_shadows(shadows);
        let hdr_img = render_bytes(&mut h, &device_h, 4);
        let ldr_img = render_bytes(&mut l, &device_l, 4);
        assert_eq!(hdr_img.len(), ldr_img.len());
        let mut max_diff = 0i32;
        let mut diffs = 0u32;
        for (a, b) in hdr_img.chunks_exact(4).zip(ldr_img.chunks_exact(4)) {
            for c in 0..3 {
                let d = (a[c] as i32 - b[c] as i32).abs();
                if d > 0 {
                    diffs += 1;
                }
                max_diff = max_diff.max(d);
            }
        }
        assert!(
            max_diff <= 1,
            "HDR vs legacy LDR must stay within float16 rounding (max diff {max_diff}, {diffs} channel diffs)"
        );
        // Tone mapping runs in the HDR Composite pass.
        let base_lum = mean_lum(&hdr_img);
        h.set_tonemap(TonemapSettings {
            exposure: 1.0,
            mode: TonemapMode::Reinhard,
        });
        let rein = render_bytes(&mut h, &device_h, 2);
        assert!(
            mean_lum(&rein) < base_lum,
            "HDR Reinhard must darken the image ({:.2} vs {:.2})",
            mean_lum(&rein),
            base_lum
        );
        h.set_tonemap(TonemapSettings {
            exposure: 1.0,
            mode: TonemapMode::Aces,
        });
        let aces = render_bytes(&mut h, &device_h, 2);
        assert!(
            (mean_lum(&aces) - base_lum).abs() > 0.5,
            "HDR ACES must shift the mean luminance ({:.2} vs {:.2})",
            mean_lum(&aces),
            base_lum
        );
        h.set_tonemap(TonemapSettings {
            exposure: 0.5,
            mode: TonemapMode::None,
        });
        let half = render_bytes(&mut h, &device_h, 2);
        assert!(
            mean_lum(&half) < base_lum,
            "HDR exposure 0.5 must darken the image"
        );
        h.set_tonemap(TonemapSettings::default());
        assert_eq!(
            render_bytes(&mut h, &device_h, 2),
            hdr_img,
            "restoring the default tonemap must restore the image"
        );
    }

    /// Sky pass: the procedural sky is drawn last at the far plane, so in the
    /// Primary view it only changes pixels no geometry covered (the clear
    /// colour background) and toggles with `set_sky`. Inside the Secondary
    /// view insets the composite quads rescale the 320x320 / 320x180 targets
    /// with bilinear filtering, so a changed background texel may also bleed
    /// into its immediate geometry neighbour (within one pixel of a
    /// background pixel) — nothing further may change.
    #[test]
    fn sky_fills_only_uncovered_pixels_and_toggles() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        assert!(r.sky().enabled, "sky defaults to enabled");
        let with_sky = render_bytes(&mut r, &device, 3);
        r.set_sky(SkySettings {
            enabled: false,
            ..SkySettings::default()
        });
        assert!(!r.sky().enabled);
        let without = render_bytes(&mut r, &device, 3);
        let (w, h) = (128usize, 72usize);
        let is_bg = |px: &[u8]| px[0] < 24 && px[1] < 24 && px[2] < 34;
        fn pixel(img: &[u8], w: usize, x: usize, y: usize) -> &[u8] {
            let i = (y * w + x) * 4;
            &img[i..i + 4]
        }
        let mut changed = 0u32;
        let mut primary_geometry_changed = 0u32;
        let mut inset_geometry_changed = 0u32;
        for y in 0..h {
            for x in 0..w {
                let a = pixel(&with_sky, w, x, y);
                let b = pixel(&without, w, x, y);
                if a == b {
                    continue;
                }
                changed += 1;
                if is_bg(b) {
                    continue;
                }
                // ScopeLens inset covers x < 100, y >= 28; RearView covers
                // x >= 28, y < 44 on this 128x72 primary target.
                let in_scope = x < 100 && y >= 28;
                let in_rear = x >= 28 && y < 44;
                if !in_scope && !in_rear {
                    primary_geometry_changed += 1;
                    continue;
                }
                // Bilinear inset rescale: allowed only next to a background
                // texel of the sky-less reference image.
                let mut near_bg = false;
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let nx = x as i32 + dx;
                        let ny = y as i32 + dy;
                        if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                            continue;
                        }
                        if is_bg(pixel(&without, w, nx as usize, ny as usize)) {
                            near_bg = true;
                        }
                    }
                }
                if !near_bg {
                    inset_geometry_changed += 1;
                }
            }
        }
        assert!(
            changed > 200,
            "sky must fill the uncovered background ({changed} px changed)"
        );
        assert_eq!(
            primary_geometry_changed, 0,
            "sky must not change geometry pixels of the Primary view ({primary_geometry_changed} px)"
        );
        assert_eq!(
            inset_geometry_changed, 0,
            "sky must not change inset geometry beyond 1-px filtering bleed ({inset_geometry_changed} px)"
        );
        // The sky is much brighter than the near-black clear colour.
        let max_b = with_sky.chunks_exact(4).map(|p| p[2]).max().unwrap_or(0);
        assert!(max_b > 90, "sky must be bright (max blue {max_b})");
        // Re-enabling restores the image exactly.
        r.set_sky(SkySettings::default());
        assert_eq!(render_bytes(&mut r, &device, 2), with_sky);
        // Disabling again restores the sky-less image exactly.
        r.set_sky(SkySettings {
            enabled: false,
            ..SkySettings::default()
        });
        assert_eq!(render_bytes(&mut r, &device, 2), without);
    }

    /// UI SDF rounded rectangles: the corner of a `mode = 3` quad is cut away
    /// (background at the bounding-box corner, antialiased pixels along the
    /// arc) while the centre is fully covered; plain quads keep square corners.
    #[test]
    fn ui_sdf_rounded_quad_cuts_corners_with_antialiasing() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_sky(SkySettings {
            enabled: false,
            ..SkySettings::default()
        });
        let white = WorldTexture::rgba8(2, 2, vec![255u8; 16]);
        r.set_ui_textures(vec![white]).expect("ui textures");
        let (x0, y0, w, h, radius) = (4.0f32, 4.0f32, 60.0f32, 40.0f32, 12.0f32);
        let quad = |radius: f32, mode: u32, color: [f32; 4]| -> Vec<UiVertex> {
            let corners = [
                (x0, y0, [0.0f32, 0.0]),
                (x0 + w, y0, [1.0, 0.0]),
                (x0 + w, y0 + h, [1.0, 1.0]),
                (x0, y0 + h, [0.0, 1.0]),
            ];
            corners
                .iter()
                .map(|(x, y, uv)| UiVertex {
                    pos: [*x, *y],
                    uv: *uv,
                    color,
                    radius,
                    mode,
                })
                .collect()
        };
        let frame = |verts: Vec<UiVertex>| UiFrame {
            vertices: verts,
            indices: vec![0, 1, 2, 0, 2, 3],
            batches: vec![crate::ui::UiBatch {
                index_range: 0..6,
                texture: 0,
            }],
            clips: Vec::new(),
        };
        r.set_ui_frame(Some(frame(quad(
            radius,
            crate::ui::UI_MODE_SDF,
            [1.0, 0.0, 0.0, 1.0],
        ))))
        .expect("sdf ui frame");
        let sdf = render_bytes(&mut r, &device, 3);
        let px = |img: &[u8], x: usize, y: usize| -> [u8; 4] {
            let i = (y * 128 + x) * 4;
            [img[i], img[i + 1], img[i + 2], img[i + 3]]
        };
        // Centre: fully red.
        let centre = px(&sdf, 34, 24);
        assert!(
            centre[0] > 240 && centre[1] < 10,
            "SDF quad centre must be red: {centre:?}"
        );
        // Bounding-box corner (5,5) lies outside the rounded corner: background.
        let corner = px(&sdf, 5, 5);
        assert!(
            corner[0] < 40,
            "SDF rounded corner must be cut away: {corner:?}"
        );
        // Inside the box along the straight edge: fully covered.
        let edge = px(&sdf, 34, 6);
        assert!(edge[0] > 200, "straight edge of the SDF quad must be covered: {edge:?}");
        // Antialiasing: along the corner arc some pixels are partially covered
        // (red strictly between the background and full coverage).
        let mut partial = 0u32;
        for y in 4..20 {
            for x in 4..20 {
                let p = px(&sdf, x, y);
                if p[0] > 40 && p[0] < 230 {
                    partial += 1;
                }
            }
        }
        assert!(
            partial >= 4,
            "SDF corner edge must be antialiased ({partial} partial pixels)"
        );
        // Plain quad (mode 0, radius ignored) keeps the square corner.
        r.set_ui_frame(Some(frame(quad(radius, 0, [0.0, 0.6, 0.0, 1.0]))))
            .expect("plain ui frame");
        let plain = render_bytes(&mut r, &device, 3);
        let square = px(&plain, 5, 5);
        assert!(
            square[1] > 120 && square[2] < 20,
            "plain quad corner must stay filled: {square:?}"
        );
    }

    /// Mean absolute channel difference and the fraction of pixels whose
    /// largest channel difference exceeds 2 / 4 / 8 of 255.
    fn image_diff(a: &[u8], b: &[u8]) -> (f64, f64, f64, f64) {
        assert_eq!(a.len(), b.len(), "image sizes must match");
        let px = (a.len() / 4).max(1);
        let mut sum = 0.0f64;
        let (mut gt2, mut gt4, mut gt8) = (0u32, 0u32, 0u32);
        for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
            let mut maxd = 0i32;
            for c in 0..3 {
                let d = (pa[c] as i32 - pb[c] as i32).abs();
                sum += d as f64;
                maxd = maxd.max(d);
            }
            if maxd > 2 {
                gt2 += 1;
            }
            if maxd > 4 {
                gt4 += 1;
            }
            if maxd > 8 {
                gt8 += 1;
            }
        }
        (
            sum / (px * 3) as f64,
            100.0 * gt2 as f64 / px as f64,
            100.0 * gt4 as f64 / px as f64,
            100.0 * gt8 as f64 / px as f64,
        )
    }

    fn skinned_test_quad() -> (SkinnedMesh, WorldTexture, [SkinnedInstance<'static>; 1]) {
        let v = |x: f32, z: f32, u: f32, w: f32| crate::skinned::SkinnedVertex {
            position: [x, 0.0, z],
            uv: [u, w],
            normal: [0.0, 1.0, 0.0],
            bones: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        let mesh = SkinnedMesh {
            vertices: vec![
                v(-3.0, -3.0, 0.0, 0.0),
                v(3.0, -3.0, 1.0, 0.0),
                v(3.0, 3.0, 1.0, 1.0),
                v(-3.0, 3.0, 0.0, 1.0),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            bone_count: 1,
        };
        let tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        let instances = [SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(0.0, 3.5, 0.0)),
            tint: [1.0, 1.0, 1.0, 1.0],
            skin: &[Mat4::IDENTITY],
        }];
        (mesh, tex, instances)
    }

    #[test]
    fn offscreen_pose_casts_on_visible_ground_for_each_due_camera() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (ground, textures, materials) = flat_world_quad(0., 0, WorldBlendMode::Opaque);
        r.set_world_batches(&ground, &textures, &materials).unwrap();
        for (i, view) in r.views_mut().iter_mut().enumerate() {
            view.camera = crate::Camera::look_at(
                Vec3::new(i as f32 - 1., 2., 5.), Vec3::ZERO, 28.,
            );
        }
        let (mesh, texture, mut actors) = skinned_test_quad();
        r.set_skinned_mesh(&mesh, &texture).unwrap();
        let sun = Vec3::from_array(r.environment().sun_dir);
        actors[0].model = Mat4::from_translation(sun * (4. / sun.y))
            * Mat4::from_scale(Vec3::splat(0.35));
        for cascades in [2, 4] {
            r.set_shadows(ShadowSettings {
                enabled: true, resolution: 512, cascades, max_distance: 30.,
                ..Default::default()
            });
            r.set_skinned_batch(&[]).unwrap();
            // At 128x72 the inset rectangles cover the centre of Primary.
            // Compare each HDR target directly before composition.
            let baseline = [
                read_view_bytes(&mut r, &device, 0, 2),
                read_view_bytes(&mut r, &device, 1, 0),
                read_view_bytes(&mut r, &device, 2, 0),
            ];
            r.set_skinned_batch(&actors).unwrap();
            let all = r.frame(None).unwrap();
            let skin = &r.skinned.as_ref().unwrap().geometry;
            for (i, view) in r.views().iter().enumerate() {
                assert!(all.views.iter().any(|v| v.id == view.id && v.rendered));
                assert!(skin.draws(i, 0).is_empty());
                assert!((1..=cascades as usize).any(|p| !skin.draws(i, p).is_empty()));
            }
            assert!(!r.view_active(2), "rear camera reuses its previous image");
            let rear = read_view_bytes(&mut r, &device, 2, 0);
            r.frame(None).unwrap();
            assert_eq!(r.crowd_stats().color_triangles, 0);
            for (i, clear) in baseline.iter().enumerate() {
                let shadow = read_view_bytes(&mut r, &device, i, 0);
                if i == 2 {
                    assert_eq!(shadow, rear, "skipped view kept its previous image");
                }
                let darker = clear.chunks_exact(4).zip(shadow.chunks_exact(4))
                    .filter(|(p, q)| p[0].saturating_sub(q[0]) > 4)
                    .count();
                eprintln!("offscreen caster: view {i}, {cascades} cascades, {darker} darker pixels");
                assert!(darker > 30, "missing projected shadow in view {i}");
            }
            let expected: u64 = (0..2).map(|view| {
                let mesh = &r.skinned.as_ref().unwrap().geometry;
                (1..=cascades as usize).filter(|&p| !mesh.draws(view, p).is_empty()).count() as u64
            }).sum();
            assert_eq!(r.crowd_stats().draws, expected, "no work for the skipped camera");
        }
    }

    #[test]
    fn receiver_culling_matches_full_shadow_maps_during_motion() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (ground, textures, materials) = flat_world_quad(0., 0, WorldBlendMode::Opaque);
        r.set_world_batches(&ground, &textures, &materials).unwrap();
        r.set_environment(Environment {
            sun_dir: Vec3::Y.to_array(),
            ..Default::default()
        });
        for view in r.views_mut() {
            view.camera = crate::Camera::look_at(Vec3::new(0., 2., 5.), Vec3::ZERO, 28.);
            view.frame_interval = 1;
        }
        let (mesh, texture, actor) = skinned_test_quad();
        r.set_skinned_mesh(&mesh, &texture).unwrap();
        let mut actors = [actor[0]; 2];
        let pose = |x| Mat4::from_translation(Vec3::new(x, 4., 0.))
            * Mat4::from_scale(Vec3::splat(0.25));
        // Inside the last shadow map but well outside the projected ground.
        actors[1].model = pose(11.);
        let capture = |r: &mut Renderer| {
            r.frame(None).unwrap();
            device.poll(true);
            [0, 1, 2].map(|i| device.read_texture(r.view_targets[i].texture.texture()).unwrap().data)
        };
        for (deferred, cascades, share) in [
            (false, 2, false), (true, 4, false), (false, 2, true), (true, 4, true),
        ] {
            let flags = if share { DEFAULT_VISUAL_FLAGS }
                else { DEFAULT_VISUAL_FLAGS & !VISUAL_SHADOW_SHARE };
            r.set_visual_options(flags, 0);
            r.set_deferred(deferred).unwrap();
            r.set_shadows(ShadowSettings {
                enabled: true,
                resolution: 512,
                cascades,
                max_distance: 30.,
                pcf_radius: 2,
                ..Default::default()
            });
            let mut previous = None;
            for x in [-0.8, 0.8] {
                actors[0].model = pose(x);
                r.set_skinned_batch(&actors).unwrap();
                r.crowd_options.cull = false;
                let reference = capture(&mut r);
                r.crowd_options.cull = true;
                let actual = capture(&mut r);
                let geometry = &r.skinned.as_ref().unwrap().geometry;
                let last = cascades as usize;
                for (i, pixels) in actual.iter().enumerate() {
                    let draws = geometry.draws(i, last);
                    if share && i == 1 {
                        assert!(draws.is_empty(), "the lens should read primary shadows");
                    } else {
                        assert_eq!(draws[0].instances.len(), 1);
                    }
                    assert!(!pixels.is_empty() && *pixels == reference[i], "view {i}");
                }
                if let Some(before) = previous {
                    assert!(actual != before, "the moving caster must change the shadow");
                }
                previous = Some(actual);
            }
        }
    }

    #[test]
    fn crowd_hiz_matches_direct_mixed_depth_and_first_instance() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else { return };
        if !device.indirect_first_instance() || !device.capabilities().supports_depth_cull() {
            return;
        }
        let (ground, mut textures, materials) = flat_world_quad(0., 0, WorldBlendMode::Opaque);
        // Both fixture meshes otherwise use the same grey and upward normal.
        textures[0] = solid_texture([16, 24, 160, 255]);
        r.set_world_batches(&ground, &textures, &materials).unwrap();
        for (i, view) in r.views_mut().iter_mut().enumerate() {
            view.frame_interval = 1;
            view.camera = crate::Camera::look_at(
                Vec3::new(i as f32 - 1., 5., 5.), Vec3::ZERO, 48.,
            );
        }
        r.set_deferred(true).unwrap();
        r.crowd_hiz_enabled = false;
        let (mesh, texture, actors) = skinned_test_quad();
        r.set_skinned_mesh(&mesh, &texture).unwrap();
        let empty = read_view_bytes(&mut r, &device, 0, 3);
        let mut pair = [actors[0]; 2];
        for (actor, y) in pair.iter_mut().zip([-0.5, 0.5]) {
            actor.model = Mat4::from_translation(Vec3::Y * y)
                * Mat4::from_scale(Vec3::splat(0.25));
        }
        pair[1].tint = [1., 0.1, 0.1, 1.];
        r.set_skinned_population(&pair, &[(1, 1), (2, 1)]).unwrap();
        let direct = [0, 1, 2].map(|i| read_view_bytes(&mut r, &device, i, 3));
        assert!(direct[0] != empty, "fixture must show the second actor");
        r.crowd_hiz_forced = false;
        assert!(!r.use_crowd_hiz(0));
        r.crowd_hiz_forced = true;
        r.crowd_hiz_enabled = true;
        for (i, reference) in direct.iter().enumerate() {
            let actual = read_view_bytes(&mut r, &device, i, 3);
            assert!(&actual == reference, "indirect changed view {i}");
        }
        assert_eq!(r.crowd_hiz.lock().unwrap().len(), 3);
        // Reallocate skin buffers and span multiple workgroups, including a short tail.
        let mut many = vec![pair[0]; 130];
        many[129] = pair[1];
        let keys: Vec<_> = (1..=130).map(|id| (id, 1)).collect();
        r.set_skinned_population(&many, &keys).unwrap();
        r.crowd_hiz_enabled = false;
        let reference = read_view_bytes(&mut r, &device, 0, 3);
        r.crowd_hiz_enabled = true;
        assert_eq!(read_view_bytes(&mut r, &device, 0, 3), reference);
    }

    #[test]
    fn crowd_hiz_parallel_prefix_matches_serial() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        if !device.indirect_first_instance() || !device.capabilities().supports_depth_cull()
            || !device.capabilities().parallel_encoding { return; }
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (ground, textures, materials) = flat_world_quad(0., 0, WorldBlendMode::Opaque);
        r.set_world_batches(&ground, &textures, &materials).unwrap();
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 5., 5.), Vec3::ZERO, 48.);
        r.set_deferred(true).unwrap();
        let (mesh, texture, actors) = skinned_test_quad();
        r.set_skinned_mesh(&mesh, &texture).unwrap();
        r.set_skinned_population(&actors[..1], &[(1, 1)]).unwrap();
        r.crowd_hiz_enabled = true;
        r.crowd_hiz_forced = true;
        r.parallel_encode = false;
        let reference = read_view_bytes(&mut r, &device, 0, 2);
        r.encode_pool = Some(rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap());
        r.parallel_encode = true;
        r.last_draw_hint = 256;
        assert!(r.encode_view(0).unwrap().shadow_prefix.is_some());
        assert_eq!(read_view_bytes(&mut r, &device, 0, 1), reference);
    }

    #[test]
    fn crowd_batches_partition_poses_and_survive_budget_errors() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, tex, inst) = skinned_test_quad();
        // Start with three independent maps to verify each part in every pass.
        r.set_visual_options(DEFAULT_VISUAL_FLAGS & !VISUAL_SHADOW_SHARE, 0);
        // The default rear
        // camera faces away from the quad and correctly culls its colour.
        let camera = r.views()[0].camera.clone();
        for view in r.views_mut() {
            view.camera = camera.clone();
        }
        // 4 vertices, 6 indices and a 2x2 RGBA texture per mesh.
        let payload = 4 * 64 + 6 * 4 + 16;
        r.set_crowd_options(crate::CrowdOptions {
            vertex_limit: 3,
            ..Default::default()
        })
        .unwrap();
        assert!(r.set_skinned_mesh(&mesh, &tex).is_err());
        r.set_crowd_options(crate::CrowdOptions {
            vertex_limit: 4,
            byte_limit: 2 * payload + 768,
            lod: true,
            cull: false,
            reserve_instances: 0,
        })
        .unwrap();
        r.set_skinned_mesh(&mesh, &tex).unwrap();
        r.add_skinned_part(2, &mesh, &tex, SkinnedMaterial::alpha_test())
            .unwrap();
        assert!(r
            .add_skinned_part(2, &mesh, &tex, SkinnedMaterial::opaque())
            .is_err());
        assert_eq!(r.crowd_stats().bytes(), 2 * payload);
        for item in &r.resident_geometry()[1..3] {
            assert_eq!(item.geometry_bytes + item.texture_bytes, payload);
        }
        let pair = [inst[0], inst[0]];
        assert!(r.set_skinned_population(&pair, &[(7, 4), (8, 1)]).is_err());
        r.set_skinned_population(&pair, &[(7, 2), (8, 3)]).unwrap();
        let used = r.crowd_stats().bytes();
        assert!(used > 2 * payload);
        assert!(r.set_skinned_batch(&vec![inst[0]; 100]).is_err());
        assert_eq!(r.crowd_stats().bytes(), used);
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 128,
            cascades: 2,
            ..Default::default()
        });
        let f = r.frame(None).unwrap();
        let views = f.views.iter().filter(|v| v.rendered).count() as u64;
        let stats = r.crowd_stats();
        assert_eq!(stats.color_triangles, 6 * views);
        assert_eq!(stats.shadow_triangles, [6 * views, 6 * views, 0, 0]);
        assert_eq!(stats.draws, 6 * views);
        assert_eq!(r.submitted_crowd_counts(&f, &mut Vec::new())[..2], [2, 2]);
        assert_eq!(&r.crowd_indices[..3], &[1, 1, 1]);
        assert_eq!(&r.crowd_indices[3..9], &[0, 1, 0, 1, 0, 1]);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS, 0);
        let shared = r.frame(None).unwrap();
        let views = shared.views.iter().filter(|v| v.rendered).count() as u64;
        let stats = r.crowd_stats();
        assert_eq!(stats.color_triangles, 6 * views);
        assert_eq!(stats.shadow_triangles, [6 * (views - 1), 6 * (views - 1), 0, 0]);
        assert_eq!(stats.draws, 6 * views - 4);
        r.set_deferred(true).unwrap();
        r.frame(None).unwrap();
        assert!(r.crowd_stats().color_triangles > 0);
        r.set_skinned_batch(&[]).unwrap();
        r.frame(None).unwrap();
        assert_eq!(r.crowd_stats().draws, 0);
        r.clear_skinned();
        assert_eq!(r.crowd_stats().bytes(), 0);
    }
    /// R5/R6: a mesh whose vertices address a bone at/past `bone_count` or
    /// with `bone_count == 0` is rejected at upload; instances with an empty
    /// or oversized palette are rejected before any GPU write on both skinned
    /// paths, and rejected updates draw nothing.
    #[test]
    fn skinned_upload_rejects_bad_bone_addressing_and_palettes() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, tex, instances) = skinned_test_quad();

        // R6 at mesh upload: vertex 0 references bone 1 while bone_count is 1.
        let mut bad_bone = mesh.clone();
        bad_bone.vertices[0].bones = [1, 0, 0, 0];
        let err = r.set_skinned_mesh(&bad_bone, &tex).unwrap_err().to_string();
        assert!(err.contains("references bone 1"), "{err}");
        // A zero palette (bone_count 0) is rejected as well.
        let mut no_bones = mesh.clone();
        no_bones.bone_count = 0;
        assert!(r.set_skinned_mesh(&no_bones, &tex).is_err());
        assert!(r.skinned_stats().is_none(), "no rejected mesh was uploaded");

        r.set_skinned_mesh(&mesh, &tex).expect("skinned mesh");
        // R6 at instance upload: an empty palette would silently skin every
        // bone with the identity matrix.
        let empty = [SkinnedInstance {
            model: Mat4::IDENTITY,
            tint: [1.0; 4],
            skin: &[],
        }];
        let err = r.set_skinned_instances(&empty).unwrap_err().to_string();
        assert!(err.contains("skinned instance 0"), "{err}");
        assert!(err.contains("empty"), "{err}");
        let err = r.set_skinned_batch(&empty).unwrap_err().to_string();
        assert!(err.contains("skinned batch instance 0"), "{err}");
        // A palette longer than the bone limit is rejected on both paths.
        let too_many: Vec<Mat4> = vec![Mat4::IDENTITY; crate::skinned::SKIN_MAX_BONES + 1];
        let long = [SkinnedInstance {
            model: Mat4::IDENTITY,
            tint: [1.0; 4],
            skin: &too_many,
        }];
        let err = r.set_skinned_instances(&long).unwrap_err().to_string();
        assert!(err.contains("palette matrices"), "{err}");
        assert!(r.set_skinned_batch(&long).is_err());
        assert_eq!(
            r.skinned_stats().map(|s| s.instances),
            Some(0),
            "rejected updates must not register instances"
        );

        // Valid instances still upload on both paths (one pose each).
        r.set_skinned_instances(&instances).expect("instances");
        assert_eq!(r.skinned_stats().map(|s| s.instances), Some(1));
        r.set_skinned_batch(&instances).expect("batch");
        assert_eq!(r.skinned_stats().map(|s| s.instances), Some(2));
    }

    /// Deferred-lite vs forward parity on the test scene (world batches,
    /// test-scene objects, skinned instances, CSM shadows, sky): the image
    /// must match within G-buffer rounding (fp16 normal / light, 8-bit albedo
    /// and gloss) and disabling the pipeline must restore the forward image
    /// pixel for pixel.
    #[test]
    fn deferred_matches_forward_and_toggle_restores_the_forward_image() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let (skin_mesh, skin_tex, instances) = skinned_test_quad();
        r.set_skinned_mesh(&skin_mesh, &skin_tex)
            .expect("skinned mesh");
        r.set_skinned_batch(&instances).expect("skinned batch");

        // Forward baseline (default): no G-buffer allocated.
        assert!(!r.deferred());
        assert_eq!(r.gbuffer_bytes(), 0);
        let forward_dc = r.frame(None).expect("warm frame").draw_calls;
        let forward = render_bytes(&mut r, &device, 3);
        assert!(!r.deferred());
        // Forward draw calls stable across frames (same due views).
        let _ = forward_dc;

        // Deferred-lite: G-buffers allocated once, one extra lighting draw.
        r.set_deferred(true).expect("enable deferred");
        assert!(r.deferred());
        // 3 views: 128x72 + 320x320 + 320x180 px, 24 bytes per pixel
        // (G0 4 + G1 8 + G2 8 + depth 4).
        let expect_bytes = (128u64 * 72 + 320 * 320 + 320 * 180) * 24;
        assert_eq!(r.gbuffer_bytes(), expect_bytes);
        let deferred_dc = r.frame(None).expect("warm deferred frame").draw_calls;
        let deferred = render_bytes(&mut r, &device, 3);
        let (mean, gt2, gt4, gt8) = image_diff(&forward, &deferred);
        eprintln!(
            "deferred parity (test scene): mean abs diff {mean:.3} LSB, >2: {gt2:.3}%, >4: {gt4:.3}%, >8: {gt8:.3}%"
        );
        assert!(
            mean < 1.5,
            "deferred must match forward on average (mean abs diff {mean:.3} LSB)"
        );
        assert!(
            gt4 < 1.0,
            "at most 1% of pixels may differ by more than 4 LSB (got {gt4:.3}%)"
        );
        assert!(
            gt8 < 0.2,
            "at most 0.2% of pixels may differ by more than 8 LSB (got {gt8:.3}%)"
        );
        assert!(
            deferred_dc >= forward_dc,
            "deferred adds the lighting draw call ({deferred_dc} vs {forward_dc})"
        );
        // Deferred counters: shadows unchanged, +1 draw call per view for the
        // lighting triangle.
        assert!(r.shadow_frame_stat().enabled && r.shadow_frame_stat().passes > 0);

        // Disabling releases the G-buffers and restores the forward image
        // pixel for pixel.
        r.set_deferred(false).expect("disable deferred");
        assert!(!r.deferred());
        assert_eq!(r.gbuffer_bytes(), 0);
        let restored = render_bytes(&mut r, &device, 4);
        let differing = forward
            .chunks_exact(4)
            .zip(restored.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(
            differing, 0,
            "disabling deferred must restore the forward image ({differing} px differ)"
        );
    }

    /// Legacy (LDR, `hdr = false`) deferred pipeline: the lighting pass tone
    /// maps in-shader like the legacy forward shaders, so the same parity
    /// holds without the HDR Composite pass.
    #[test]
    fn deferred_legacy_ldr_matches_forward() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer_mode(false) else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        let forward = render_bytes(&mut r, &device, 2);
        r.set_deferred(true).expect("enable deferred");
        let deferred = render_bytes(&mut r, &device, 2);
        let (mean, gt2, gt4, _gt8) = image_diff(&forward, &deferred);
        eprintln!(
            "deferred parity (legacy LDR): mean abs diff {mean:.3} LSB, >2: {gt2:.3}%, >4: {gt4:.3}%"
        );
        assert!(
            mean < 1.5,
            "legacy deferred must match legacy forward (mean abs diff {mean:.3} LSB)"
        );
        assert!(
            gt4 < 1.5,
            "legacy deferred: at most 1.5% of pixels may differ by more than 4 LSB (got {gt4:.3}%)"
        );
    }

    /// GPU pass slot table: the deferred pipeline replaces the `Scene` slot by
    /// the `GBuffer` / `Lighting` / `Sky` / `Transparent` slots and keeps the
    /// shadow + Composite + Ui + Present slots; toggling back restores `Scene`.
    #[test]
    fn deferred_gpu_slot_layout_lists_the_new_passes() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let names = |r: &Renderer, view: &str| -> Vec<&'static str> {
            r.gpu_marks
                .slots()
                .iter()
                .filter(|s| s.view == view)
                .map(|s| s.pass)
                .collect()
        };
        for shadows in [false, true] {
            r.set_shadows(ShadowSettings {
                enabled: shadows,
                resolution: 256,
                cascades: 2,
                ..ShadowSettings::default()
            });
            r.set_deferred(false).expect("forward");
            let fwd = names(&r, "Primary");
            assert!(fwd.contains(&"Scene"), "forward slots: {fwd:?}");
            assert!(!fwd.contains(&"GBuffer"));
            r.set_deferred(true).expect("deferred");
            let def = names(&r, "Primary");
            let mut expect_primary = Vec::new();
            if shadows {
                expect_primary.push("Shadow");
            }
            expect_primary.extend_from_slice(&[
                "GBuffer",
                "Lighting",
                "Sky",
                "Transparent",
                "Composite",
                "Ui",
            ]);
            assert_eq!(def, expect_primary, "deferred slots (shadows={shadows})");
            let scope = names(&r, "ScopeLens");
            let mut expect_scope = Vec::new();
            if shadows {
                expect_scope.push("Shadow");
            }
            expect_scope.extend_from_slice(&["GBuffer", "Lighting", "Sky", "Transparent"]);
            assert_eq!(scope, expect_scope, "secondary view slots");
            // Every slot lies inside the per-view mark window.
            for slot in r.gpu_marks.slots() {
                if slot.view == "Present" {
                    continue;
                }
                let base = slot.mask_slot as u32 * GPU_SLOTS_PER_VIEW;
                assert!(
                    slot.end_mark <= base + GPU_SLOTS_PER_VIEW,
                    "slot {} overflows the per-view marks",
                    slot.pass
                );
            }
        }
        r.set_deferred(false).expect("back to forward");
        assert!(names(&r, "Primary").contains(&"Scene"));
    }

    #[test]
    fn snowfall_shares_the_rain_budget_in_both_layer_modes() {
        for layers in [1, 2] {
            for density in [0.0, 0.1, 0.5, 1.0] {
                let base = rain_quad_count(density);
                let (near, far) = rain_layer_quads(base, layers);
                let budget = near + far;
                assert_eq!(Snowfall::default().quad_counts(base, layers), (base, budget, 0));
                assert_eq!(Snowfall { fraction: 1.0, particles: 1.0 }.quad_counts(base, layers), (0, 0, budget));
                let mixed = Snowfall { fraction: 0.5, particles: 1.0 };
                let (liquid_base, rain, snow) = mixed.quad_counts(base, layers);
                assert_eq!(rain + snow, budget);
                assert!(rain.abs_diff(snow) <= 2);
                assert!(budget as usize <= RAIN_BUFFER_QUADS);
                assert_eq!(Snowfall { particles: 0.0, ..mixed }.quad_counts(base, layers), (liquid_base, rain, 0));
                assert_eq!(Snowfall { particles: 0.5, ..mixed }.quad_counts(base, layers), (liquid_base, rain, snow.div_ceil(2)));
            }
        }
    }

    #[test]
    fn snowfall_vertices_fall_deterministically_and_drift_with_wind() {
        let weather = RainSettings { wind_velocity: 10.0, wind_direction: 0.0, ..Default::default() };
        let calm = RainSettings { wind_velocity: 0.0, ..weather };
        let eye = Vec3::new(1.0, 2.0, -3.0);
        let mut frame = Vec::new();
        let mut repeated = Vec::new();
        let mut later = Vec::new();
        let mut without_wind = Vec::new();
        append_snow_vertices(&mut frame, 128, eye, 3.0, &weather);
        append_snow_vertices(&mut repeated, 128, eye, 3.0, &weather);
        append_snow_vertices(&mut later, 128, eye, 3.1, &weather);
        append_snow_vertices(&mut without_wind, 128, eye, 3.0, &calm);
        assert_eq!(frame, repeated);
        assert_eq!(frame.len(), 128 * 4 * RAIN_VERTEX_FLOATS);
        assert!(frame.iter().all(|v| v.is_finite()));
        assert!(frame.chunks_exact(RAIN_VERTEX_FLOATS).all(|v| v[3] < 0.0));
        assert!(frame.chunks_exact(RAIN_VERTEX_FLOATS).any(|v| v[8] > 0.5));
        assert_ne!(frame, without_wind);
        let center = |quad: &[f32]| {
            (Vec3::from_slice(&quad[..3]) + Vec3::from_slice(&quad[3 * RAIN_VERTEX_FLOATS..])) * 0.5
        };
        let falling = frame.chunks_exact(4 * RAIN_VERTEX_FLOATS)
            .zip(later.chunks_exact(4 * RAIN_VERTEX_FLOATS))
            .filter(|&(a, b)| (0.04..0.15).contains(&(center(a).y - center(b).y)))
            .count();
        assert!(falling > 120);
    }

    #[test]
    fn snowfall_upload_combines_both_phases_and_restores_legacy_rain() {
        let _gpu = gpu_test_lock();
        let Some((_, mut renderer)) = test_renderer() else { return };
        renderer.set_rain(RainSettings { enabled: true, density: 1.0, ..Default::default() });
        renderer.set_time(3.0);
        renderer.prepare_frame_weather(0);
        let legacy = renderer.rain_gpu.staging.clone();
        assert_eq!(legacy.len(), RAIN_MAX_QUADS * 4 * RAIN_VERTEX_FLOATS);

        renderer.set_snowfall(0.5, 1.0);
        renderer.prepare_frame_weather(0);
        let mixed = &renderer.rain_gpu.staging;
        let half = legacy.len() / 2;
        assert_eq!(mixed.len(), legacy.len());
        assert_eq!(&mixed[..half], &legacy[..half]);
        assert!(mixed[half..].chunks_exact(RAIN_VERTEX_FLOATS).all(|v| v[3] < 0.0));
        assert_eq!(renderer.water_uniform_floats()[1], 0.5);

        renderer.set_snowfall(0.5, 0.0);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_gpu.staging, legacy[..half]);
        assert_eq!(renderer.water_uniform_floats()[1], 0.5);
        renderer.set_snowfall(0.0, 1.0);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_gpu.staging, legacy);
        assert_eq!(renderer.water_uniform_floats()[1], 1.0);

        renderer.set_snowfall(1.0, 1.0);
        renderer.set_underground(true);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_quads(), 0);
    }

    #[test]
    fn autumn_leaf_upload_works_in_dry_weather_and_respects_underground() {
        let _gpu = gpu_test_lock();
        let Some((_, mut renderer)) = test_renderer() else { return };
        renderer.set_rain(RainSettings { enabled: false, ..Default::default() });
        renderer.set_autumn_leaves(0.5);
        renderer.set_time(3.0);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_quads(), AUTUMN_LEAF_QUADS as u32 / 2);
        let vertices = renderer.rain_gpu.staging.chunks_exact(RAIN_VERTEX_FLOATS);
        assert_eq!(vertices.len(), AUTUMN_LEAF_QUADS * 2);
        assert!(vertices.clone().all(|v| (-4.0..=-3.0).contains(&v[3])));
        assert!(vertices.clone().any(|v| v[8] > 0.5));

        renderer.set_underground(true);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_quads(), 0);
        renderer.set_underground(false);
        renderer.set_autumn_leaves(0.0);
        renderer.prepare_frame_weather(0);
        assert_eq!(renderer.rain_quads(), 0);
    }

    #[test]
    fn wave20b_rain_quad_count_follows_rain_density() {
        assert_eq!(rain_quad_count(0.0), 0, "no rain at density 0");
        assert_eq!(rain_quad_count(-1.0), 0);
        assert_eq!(rain_quad_count(f32::NAN), 0);
        // dxRainRender.cpp: floor(0.5 * (1 + factor) * max_desired_items).
        assert_eq!(rain_quad_count(0.5), 1875);
        assert_eq!(rain_quad_count(0.85), 2312);
        assert_eq!(rain_quad_count(1.0), 2500);
        assert_eq!(rain_quad_count(5.0), 2500, "density clamps to 1");
        let _ = (RAIN_MAX_QUADS, RAIN_SOURCE_RADIUS, RAIN_SOURCE_OFFSET, RAIN_DROP_LENGTH, RAIN_DROP_WIDTH);
    }

    #[test]
    fn wave20b_rain_vertices_are_stateless_and_density_scaled() {
        let mut out = Vec::new();
        let dry = RainSettings {
            enabled: true,
            density: 0.0,
            ..RainSettings::default()
        };
        build_rain_vertices(&mut out, rain_quad_count(dry.density), [0.0; 3], 3.0, &dry);
        assert!(out.is_empty(), "density 0 builds no vertices");

        let rain = RainSettings {
            enabled: true,
            density: 0.85,
            color: [0.62, 0.66, 0.76],
            wind_velocity: 20.0,
            wind_direction: 0.0,
        };
        let quads = rain_quad_count(rain.density);
        let cam = [10.0, 2.0, -5.0];
        build_rain_vertices(&mut out, quads, cam, 4.25, &rain);
        assert_eq!(out.len(), quads as usize * 4 * RAIN_VERTEX_FLOATS);
        // Same time -> identical vertices (pure function of time, no state).
        let mut again = Vec::new();
        build_rain_vertices(&mut again, quads, cam, 4.25, &rain);
        assert_eq!(out, again);
        // Later time moves every streak.
        let mut later = Vec::new();
        build_rain_vertices(&mut later, quads, cam, 4.75, &rain);
        let moved = out
            .iter()
            .zip(later.iter())
            .filter(|(a, b)| (**a - **b).abs() > 1e-4)
            .count();
        assert!(moved > out.len() / 4, "rain falls with time ({moved} changed floats)");
        // Every vertex stays inside the camera-centred rain volume (spawn
        // disc 12.5 m + drift, 40 m above the camera, 50 m fall) and carries
        // the weather tint (alpha = density / 2 + 0.5).
        for v in out.chunks_exact(RAIN_VERTEX_FLOATS) {
            let (dx, dy, dz) = (v[0] - cam[0], v[1] - cam[1], v[2] - cam[2]);
            assert!(dx.abs() < 80.0 && dz.abs() < 80.0, "streak too far: {dx}, {dz}");
            assert!(dy > -60.0 && dy < 60.0, "streak height out of range: {dy}");
            assert_eq!(&v[5..8], &rain.color[..]);
            assert!((v[8] - 0.925).abs() < 1e-6, "alpha = density/2 + 0.5");
        }
    }

    #[test]
    fn wave20b_rain_draw_is_toggled_and_off_matches_baseline() {
        // Every scenario uses a fresh renderer and the same frame count, so
        let _gpu = gpu_test_lock();
        // the comparison is byte-exact regardless of any time-based scene
        // animation in the test scene.
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        assert_eq!(r.rain_quads(), 0, "no rain by default");
        let wet = RainSettings {
            enabled: true,
            density: 0.85,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 20.0,
            wind_direction: 0.0,
        };
        // `--no-rain` (enabled = false) with a wet weather is a no-op.
        {
            let Some((dev, mut r2)) = test_renderer() else {
                return;
            };
            r2.set_rain(RainSettings {
                enabled: false,
                density: 1.0,
                ..RainSettings::default()
            });
            r2.set_time(1.5);
            assert_eq!(render_bytes(&mut r2, &dev, 2), base, "--no-rain keeps the image");
            assert_eq!(r2.rain_quads(), 0);
            // Enabled rain at density 0 is a no-op as well (0 vertices).
            r2.set_rain(RainSettings {
                enabled: true,
                density: 0.0,
                ..RainSettings::default()
            });
            assert_eq!(render_bytes(&mut r2, &dev, 1), base);
            assert_eq!(r2.rain_quads(), 0);
        }
        // Forward: wet weather draws streaks over the scene.
        {
            let Some((dev, mut r3)) = test_renderer() else {
                return;
            };
            r3.set_rain(wet);
            r3.set_time(1.5);
            let wet_img = render_bytes(&mut r3, &dev, 2);
            assert_eq!(r3.rain_quads(), 2312);
            let changed = base
                .chunks_exact(4)
                .zip(wet_img.chunks_exact(4))
                .filter(|(a, b)| a != b)
                .count();
            assert!(changed > 0, "forward rain must change the frame");
        }
        // Deferred: the Transparent pass draws the same streaks.
        {
            let Some((dev, mut r4)) = test_renderer() else {
                return;
            };
            r4.set_deferred(true).expect("deferred");
            r4.set_rain(wet);
            r4.set_time(1.5);
            let wet_def = render_bytes(&mut r4, &dev, 2);
            assert_eq!(r4.rain_quads(), 2312);
            let Some((dev2, mut r5)) = test_renderer() else {
                return;
            };
            r5.set_deferred(true).expect("deferred");
            r5.set_rain(RainSettings {
                enabled: false,
                density: 1.0,
                ..RainSettings::default()
            });
            r5.set_time(1.5);
            let dry_def = render_bytes(&mut r5, &dev2, 2);
            let changed_def = dry_def
                .chunks_exact(4)
                .zip(wet_def.chunks_exact(4))
                .filter(|(a, b)| a != b)
                .count();
            assert!(
                changed_def > 0,
                "rain must also draw in the deferred Transparent pass"
            );
        }

    }
    #[test]
    fn sunny_auto_clouds_move_across_the_ground_and_respect_the_visible_sun() {
        use crate::clouds::{CloudProfiles, CloudProfileKind};
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mut mesh, tex, batches) = flat_world_quad(0.0, 0, WorldBlendMode::Opaque);
        for vertex in mesh.vertices.chunks_exact_mut(10) {
            vertex[0] *= 180.0;
            vertex[2] *= 180.0;
        }
        r.set_world_batches(&mesh, &tex, &batches).unwrap();
        let mut camera = crate::Camera::look_at(Vec3::new(0.0, 180.0, 4.0), Vec3::ZERO, 86.0);
        camera.near = 1.0;
        camera.far = 900.0;
        r.set_test_scene_mode(TestSceneMode::Off);
        r.set_environment(Environment::default());
        r.views_mut()[0].camera = camera;
        // Noon in weather_default_clear. A zenith light can put the whole
        // receiver in a clear gap between the small fair-weather clouds.
        let sky = SkySettings { sun_dir: [-0.672, 0.731, -0.118], ..Default::default() };
        r.set_sky(sky);
        let sunny = CloudProfiles::by_kind(CloudProfileKind::Clear);
        let mut off = sunny.clone();
        off.shadow_strength = 0.0;
        r.set_clouds(CloudSettings::default(), off);
        let lit = render_scene_bytes(&mut r, &device, 2);
        r.set_clouds(CloudSettings::default(), sunny);
        let start = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&lit, &start) > 40, "sunny ground has no shadow, lit {:?}, shadow {:?}, mean {} -> {}",
            &lit[..8], &start[..8], mean_lum(&lit), mean_lum(&start));
        assert!(lit.iter().zip(&start).all(|(a, b)| a >= b));
        r.set_time(85.0);
        assert!(changed_pixels(&start, &render_scene_bytes(&mut r, &device, 2)) > 40);
        r.set_sky(SkySettings { sun_intensity: 0.0, ..sky });
        assert!(lit == render_scene_bytes(&mut r, &device, 2));
    }

    #[test]
    fn cloud_volume_switch_brightness_and_freeze_affect_the_rendered_sky() {
        use crate::clouds::{CloudProfileKind, CloudProfiles};
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let eye = Vec3::new(0.0, 100.0, 0.0);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0.0, 0.6, 1.0), 16.);
        r.set_sky(SkySettings::default());
        let profile = CloudProfiles::by_kind(CloudProfileKind::Mixed);
        let settings = CloudSettings { speed_scale: 0.0, ..CloudSettings::default() };
        r.set_clouds(settings, profile.clone());
        let relief = render_bytes(&mut r, &device, 2);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_CLOUD_VOLUME, 60);
        let volume = render_bytes(&mut r, &device, 2);
        assert!(relief != volume);
        r.set_time(85.0);
        assert!(volume == render_bytes(&mut r, &device, 2));
        r.set_cloud_brightness(1.6);
        assert!(mean_lum(&render_bytes(&mut r, &device, 2)) > mean_lum(&volume));
        r.set_cloud_brightness(1.0);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
        assert!(relief == render_bytes(&mut r, &device, 2));
        r.set_clouds(CloudSettings::default(), profile);
        assert!(relief != render_bytes(&mut r, &device, 2));
    }

    #[test]
    fn cloud_history_composites_volume_and_releases_when_disabled() {
        use crate::clouds::{CloudProfileKind, CloudProfiles, CloudQuality};
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 129, height: 73, surface_format: None, hdr: true,
        }).unwrap();
        let eye = Vec3::new(0.0, 100.0, 0.0);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0.0, 0.6, 1.0), 16.);
        r.set_sky(SkySettings::default());
        r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_CLOUD_VOLUME, 60);
        r.set_clouds(CloudSettings {
            speed_scale: 0., quality: CloudQuality::High, ..Default::default()
        }, CloudProfiles::by_kind(CloudProfileKind::Mixed));
        let original = render_bytes(&mut r, &device, 2);
        let mut controls = r.sky_clock.controls;
        controls.cloud_structure = 1.;
        r.set_sky_controls(controls);
        let structure = render_bytes(&mut r, &device, 2);
        assert!(original != structure);
        controls.cloud_scatter = 1.;
        r.set_sky_controls(controls);
        let lit = render_bytes(&mut r, &device, 2);
        assert!(lit != structure);
        controls.cloud_temporal = 1.;
        r.set_sky_controls(controls);
        let cached = render_bytes(&mut r, &device, 3);
        assert!(r.cloud_history.is_some());
        assert!(cached != lit);
        controls.cloud_temporal = 0.;
        r.set_sky_controls(controls);
        assert!(lit == render_bytes(&mut r, &device, 2));
        assert!(r.cloud_history.is_none());
    }

    #[test]
    fn weather_sky_horizon_exposes_lower_side_texels_without_moving_the_zenith() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        // +Z is the centre tile of the lower row. Only the bottom half
        // of that face is bright. An ordinary cube hides it below ground.
        let mut atlas = [8u8, 8, 8, 255].repeat(48 * 32);
        for y in 24..32 {
            for x in 16..32 {
                let i = (y * 48 + x) * 4;
                atlas[i..i+3].fill(215);
            }
        }
        r.set_sky_textures(SkyTextures {
            sky: Some(WorldTexture::rgba8(48, 32, atlas)), clouds: None,
        }).unwrap();
        r.set_sky(SkySettings { sun_intensity: 0.0, haze: 0.0, ..Default::default() });
        let eye = Vec3::new(0.0, 100.0, 0.0);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0.0, 0.2, 1.0), 16.);
        // The clear background must not follow the painted patch on +Z.
        let clear = render_bytes(&mut r, &device, 2);
        assert_eq!(r.water_uniform_floats()[19], 1.0);
        let mut settings = r.sky();
        settings.sky_rotation = std::f32::consts::PI;
        r.set_sky(settings);
        assert!(render_bytes(&mut r, &device, 2) == clear);
        settings.sky_rotation = 0.0;
        r.set_sky(settings);
        let cube_flags = DEFAULT_VISUAL_FLAGS & !VISUAL_SKY_CLEAR;
        r.set_visual_options(cube_flags, 60);
        let corrected = render_bytes(&mut r, &device, 2);
        assert!(corrected != clear);
        assert_eq!(r.water_uniform_floats()[19], 0.0);
        assert_eq!(r.water_uniform_floats()[23], 1.0);
        r.set_visual_options(cube_flags & !VISUAL_SKY_HORIZON, 60);
        let ordinary = render_bytes(&mut r, &device, 2);
        assert_eq!(r.water_uniform_floats()[23], 0.0);
        assert!(mean_lum(&corrected) > mean_lum(&ordinary) + 10.0);
        r.set_visual_options(cube_flags, 60);
        assert!(render_bytes(&mut r, &device, 2) == corrected);
        // Legacy always keeps the original weather cube.
        r.set_clouds(CloudSettings { mode: CloudMode::Legacy, ..Default::default() }, CloudProfile::empty());
        r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
        assert_eq!(r.water_uniform_floats()[19], 0.0);
        assert!(render_bytes(&mut r, &device, 2) == corrected);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0.0, 1.0, 0.1), 16.);
        let roof = render_bytes(&mut r, &device, 2);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS & !VISUAL_SKY_HORIZON, 60);
        assert!(render_bytes(&mut r, &device, 2) == roof);
    }

    #[test]
    fn event_sky_shares_adjacent_atlases_with_water_and_releases_them_on_restore() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let eye = Vec3::new(0.0, 100.0, 0.0);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0.0, 0.45, 1.0), 16.);
        r.set_sky(SkySettings { sun_intensity: 0., haze: 0., ..Default::default() });
        let base = render_bytes(&mut r, &device, 2);
        r.set_authored_sky(true);
        r.set_weather_event(Some(0.));
        let mut loads = Vec::new();
        let mut load = |name: &str| {
            loads.push(name.to_owned());
            let v: u8 = if name == "a" { 32 } else { 205 };
            Some(WorldTexture::rgba8(12, 8, [v, v, v, 255].repeat(96)))
        };
        let pair = ["a", "b"];
        assert!(r.set_event_sky_textures(pair, 0., 0., &mut load).unwrap());
        let dark = mean_lum(&render_bytes(&mut r, &device, 2));
        let generation = r.water_bindings_gen;
        assert!(!r.set_event_sky_textures(pair, 0.5, 0.3, &mut load).unwrap());
        let mid = mean_lum(&render_bytes(&mut r, &device, 2));
        assert_eq!(r.water_uniform_floats()[8..12], [0.5, 0.3, 0., 0.]);
        assert!(!r.set_event_sky_textures(pair, 1., 0.5, &mut load).unwrap());
        assert_eq!(r.water_bindings_gen, generation);
        let bright = mean_lum(&render_bytes(&mut r, &device, 2));
        assert!(dark < mid && mid < bright, "{dark} < {mid} < {bright}");
        r.set_event_sky_textures(["b", "a"], 0., 0.5, &mut load).unwrap();
        assert!((mean_lum(&render_bytes(&mut r, &device, 2)) - bright).abs() < 1.0);
        r.set_event_sky_textures(["a", "a"], 0., 0.5, &mut load).unwrap();
        assert!(r.sky_gpu.event.next.is_none());
        assert_eq!(loads, ["a", "b"]);

        r.set_weather_event(Some(1.));
        let front = render_bytes(&mut r, &device, 2);
        r.sky_clock.controls.surge_front = 0.;
        let no_front = render_bytes(&mut r, &device, 2);
        assert!(front != no_front);
        r.set_weather_fx(WeatherFxSettings {
            mode: crate::WeatherFxMode::High,
            thunderbolt: crate::ThunderboltSettings::parse_ltx("[collection_surge]\nsurge_01 =\n"),
            thunderbolt_collection: "collection_surge".into(),
            bolt_period: 3.,
            bolt_duration: 0.25,
            ..Default::default()
        });
        // Use the peak of an actual deterministic flash with the test
        // period, independent of the timings in a particular game track.
        let peak = (0..3000).map(|ms| ms as f32 * 0.001)
            .filter_map(|t| flash_at(t, 3., 0.25, 0.).map(|f| (t, f.intensity)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .expect("first storm cycle includes a flash").0;
        assert!(r.fx.lightning_enabled());
        r.set_time(peak);
        let arcs = render_bytes(&mut r, &device, 2);
        assert!(r.water_uniform_floats()[11] > 0.5);
        r.sky_clock.controls.surge_arcs = 0.;
        assert!(arcs != render_bytes(&mut r, &device, 2));
        r.set_underground(true);
        assert!(r.event_sky_params().is_none());
        r.set_underground(false);
        r.set_weather_fx(WeatherFxSettings::default());
        r.set_time(0.);
        r.set_event_sky_textures(["missing", "a"], 0.1, 0.6, |_| None).unwrap();
        assert!(r.sky_cube_bound());
        assert_eq!(r.event_sky_params().unwrap()[0], 0.);
        r.sky_clock.controls.surge_blend = 0.;
        r.set_event_sky_textures(["missing", "a"], 0.5, 0.6, |_| panic!()).unwrap();
        assert!(r.sky_cube_bound() && r.sky_gpu.event.next.is_none());
        r.set_weather_event(None);
        r.set_authored_sky(false);
        r.set_sky_textures(SkyTextures::default()).unwrap();
        assert!(r.event_sky_params().is_none() && r.sky_gpu.atlas().is_none());
        assert!(base == render_bytes(&mut r, &device, 2));
    }

    #[test]
    fn wave20b_sky_textures_change_the_sky_and_clearing_restores_the_gradient() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        assert!(!r.sky_cube_bound() && !r.clouds_bound());
        // A flat orange "cube atlas" (12x8 RGBA8 = 3x2 cells of 4x4) replaces
        // the procedural gradient; the cloud layer is a flat white texture.
        let sky = WorldTexture::rgba8(12, 8, [210u8, 90, 30, 255].repeat(12 * 8));
        let clouds = WorldTexture::rgba8(8, 8, [255u8, 255, 255, 255].repeat(8 * 8));
        r.set_sky_textures(SkyTextures {
            sky: Some(sky),
            clouds: Some(clouds),
        })
        .expect("sky textures");
        assert!(r.sky_cube_bound() && r.clouds_bound());
        r.set_sky(SkySettings {
            clouds_alpha: 1.0,
            clouds_color: [0.6, 0.6, 0.6],
            ..SkySettings::default()
        });
        let textured = render_bytes(&mut r, &device, 2);
        let changed = base
            .chunks_exact(4)
            .zip(textured.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(changed > 0, "weather sky texture must replace the gradient");
        // Clearing the textures and the cloud alpha restores the procedural
        // gradient byte for byte.
        r.set_sky(SkySettings::default());
        r.set_sky_textures(SkyTextures::default()).expect("clear");
        assert!(!r.sky_cube_bound() && !r.clouds_bound());
        assert_eq!(render_bytes(&mut r, &device, 2), base, "gradient fallback must be pixel identical");
    }

    #[test]
    fn wave20b_water_toggle_is_a_noop_without_water_materials() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        assert!(!r.water_enabled(), "water branch off by default");
        r.set_water(true);
        assert!(r.water_enabled());
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "no effects\\water materials in the cube scene: water branch is a no-op"
        );
        r.set_water(false);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
    }
    /// Two stacked horizontal quads for the `high` water tests: an opaque
    /// red bottom at `y = 0` and an alpha-blended `water` quad at `y = 1`
    /// (so the water column between them is 1 m deep).
    fn water_test_world() -> (WorldMesh, Vec<WorldTexture>, Vec<MaterialBatch>) {
        // pos(3) uv(2) normal(3) lm_uv(2) = 10 floats per vertex.
        let mut vertices: Vec<f32> = Vec::new();
        for y in [0.0f32, 1.0f32] {
            let quad: [[f32; 3]; 4] = [
                [-4.0, y, -4.0],
                [4.0, y, -4.0],
                [4.0, y, 4.0],
                [-4.0, y, 4.0],
            ];
            for p in quad {
                vertices.extend_from_slice(&[
                    p[0], p[1], p[2], p[0] * 0.25, p[2] * 0.25, 0.0, 1.0, 0.0, 0.0, 0.0,
                ]);
            }
        }
        let indices = vec![
            0, 1, 2, 0, 2, 3, // opaque bottom (y = 0)
            4, 5, 6, 4, 6, 7, // water surface (y = 1)
        ];
        let textures = vec![
            solid_texture([200, 30, 30, 255]),
            solid_texture([30, 90, 120, 200]),
        ];
        let batches = vec![
            MaterialBatch {
                index_start: 0,
                index_count: 6,
                texture: 0,
                blend: WorldBlendMode::Opaque,
                ..Default::default()
            },
            MaterialBatch {
                index_start: 6,
                index_count: 6,
                texture: 1,
                blend: WorldBlendMode::AlphaBlend,
                water: true,
                ..Default::default()
            },
        ];
        (WorldMesh { vertices, indices }, textures, batches)
    }

    /// Pixel count where two RGBA8 frames differ (any channel).
    fn changed_pixels(a: &[u8], b: &[u8]) -> usize {
        a.chunks_exact(4)
            .zip(b.chunks_exact(4))
            .filter(|(p, q)| p != q)
            .count()
    }

    #[test]
    fn ice_changes_water_in_place_and_thaw_restores_liquid_pixels() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else { return };
        let (mesh, textures, batches) = water_test_world();
        let lake = ([[-4., 1., -4.], [4., 1., -4.], [4., 1., 4.]], false, true);
        let cover = crate::rain_cover::RainCover::from_surface_triangles(
            [-4., 0., -4., 4., 1., 4.], [lake],
        ).unwrap();
        r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&cover)).unwrap();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0., 3., 5.), Vec3::new(0., 1., 0.), 60.,
        );
        r.set_water(true);
        r.set_water_ice([f32::NAN, -1., 400.], 3);
        assert_eq!(r.water_ice, [0., 0., 300., 2.]);
        for mode in [WaterMode::Xray, WaterMode::High] {
            r.set_water_mode(mode).unwrap();
            r.set_water_ice([8.; 3], 0);
            let clear = render_scene_bytes(&mut r, &device, 2);
            let resources = (fault.texture_calls(), fault.bind_group_calls());
            for quality in [1, 2] {
                r.set_water_ice([8.; 3], quality);
                let frozen = render_scene_bytes(&mut r, &device, 2);
                assert!(frozen != clear, "{mode:?} quality {quality}");
                assert_eq!(r.uploaded_ice, [8., 8., 8., quality as f32]);
                r.set_ice_surface(12., &[]);
                let snow = render_scene_bytes(&mut r, &device, 2);
                assert!(snow != frozen, "missing snow in {mode:?}");
                r.set_ice_surface(12., &[[0., 0., 8., 1.]; 20]);
                let broken = render_scene_bytes(&mut r, &device, 2);
                assert_eq!(r.uploaded_surface[1], ICE_MARKS as f32);
                assert!(broken != snow, "missing hole in {mode:?}");
                r.set_ice_surface(f32::NAN, &[[1., 1., f32::NAN, 1.]]);
                assert!(frozen == render_scene_bytes(&mut r, &device, 2));
            }
            r.set_water_ice([0.; 3], 2);
            assert!(clear == render_scene_bytes(&mut r, &device, 2));
            assert_eq!(resources, (fault.texture_calls(), fault.bind_group_calls()));
        }
        r.set_water_ice([5.; 3], 1);
        r.set_underground(true);
        r.prepare_frame_weather(3);
        assert_eq!(r.uploaded_ice, [0.; 4]);
    }

    #[test]
    fn atmosphere_changes_both_clear_sky_and_water_without_rebinding() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else { return };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0., 3., 5.), Vec3::new(0., 1., 0.), 60.,
        );
        r.set_sky(SkySettings { sun_dir: [0., 0.5, -0.866], ..Default::default() });
        r.set_sky_hour(12.);
        r.set_water(true);
        for mode in [WaterMode::Xray, WaterMode::High] {
            r.set_water_mode(mode).unwrap();
            let mut controls = crate::celestial::SkyControls::default();
            r.set_sky_controls(controls);
            let day = render_scene_bytes(&mut r, &device, 2);
            let resources = (fault.texture_calls(), fault.bind_group_calls());
            controls.scattering = 0.;
            r.set_sky_controls(controls);
            let gradient = render_scene_bytes(&mut r, &device, 2);
            // Top rows see the sky, bottom centre sees the water quad.
            let row = 128 * 4;
            assert_ne!(day[..8 * row], gradient[..8 * row], "{mode:?} sky");
            let water_changed = (35..65).any(|y| {
                let lake = y * row + 44 * 4..y * row + 84 * 4;
                day[lake.clone()] != gradient[lake]
            });
            assert!(water_changed, "{mode:?} water");
            assert_eq!(resources, (fault.texture_calls(), fault.bind_group_calls()));
        }
    }

    #[test]
    fn lunar_path_tracks_the_mirrored_moon_and_switches_without_rebinding() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else { return };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_sky(SkySettings::default());
        r.set_sky_hour(0.);
        r.set_water(true);
        // The small test target must still resolve centimetre ripples.
        let eye = Vec3::new(0., 1.65, 1.);
        let [x, y, z] = r.sky_clock.sample().unwrap().moon;
        r.views_mut()[0].camera = crate::view::Camera::look_at(eye, eye + Vec3::new(x, -y, z), 60.);
        for mode in [WaterMode::Xray, WaterMode::High] {
            r.set_water_mode(mode).unwrap();
            let mut controls = crate::celestial::SkyControls::default();
            controls.water_stars = 0.;
            r.set_sky_controls(controls);
            let path = render_scene_bytes(&mut r, &device, 2);
            let resources = (fault.texture_calls(), fault.bind_group_calls());
            controls.moon_path = 0.;
            r.set_sky_controls(controls);
            let disc = render_scene_bytes(&mut r, &device, 2);
            let brighter = (30..42).any(|row| (58..70).any(|col| {
                let blue = (row * 128 + col) * 4 + 2;
                path[blue] > disc[blue]
            }));
            assert!(brighter, "{mode:?} missing lunar glints");
            controls.moon_path = 1.;
            controls.water_ripples = 0.;
            r.set_sky_controls(controls);
            let calm = render_scene_bytes(&mut r, &device, 2);
            assert_eq!(r.water_uniform_floats()[3], 0.);
            assert!(path != calm, "{mode:?} missing wind ripples");
            controls.water_ripples = 1.;
            r.set_sky_controls(controls);
            assert!(path == render_scene_bytes(&mut r, &device, 2), "{mode:?} unstable water");
            assert_eq!(resources, (fault.texture_calls(), fault.bind_group_calls()));
        }
    }

    #[test]
    fn water_clouds_follow_the_sky_and_switch_without_rebuilding_water() {
        use crate::clouds::{CloudProfileKind, CloudProfiles};
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0.0, 3.0, 5.0),
            Vec3::new(0.0, 1.0, 0.0),
            60.0,
        );
        r.set_sky(SkySettings {
            zenith_color: [0.02; 3],
            horizon_color: [0.04; 3],
            ..SkySettings::default()
        });
        r.set_water(true);
        let profile = CloudProfiles::by_kind(CloudProfileKind::Stratus);
        let off = DEFAULT_VISUAL_FLAGS & !VISUAL_WATER_CLOUDS;
        for mode in [WaterMode::Xray, WaterMode::High] {
            r.set_water_mode(mode).unwrap();
            r.set_clouds(CloudSettings::default(), profile.clone());
            let reflected = render_scene_bytes(&mut r, &device, 2);
            let resources = (fault.texture_calls(), fault.bind_group_calls());
            r.set_visual_options(off, 60);
            let plain = render_scene_bytes(&mut r, &device, 2);
            assert!(changed_pixels(&reflected, &plain) > 50, "{mode:?}");
            // Above the horizon the direct sky is identical.
            assert!(reflected[..128 * 8 * 4] == plain[..128 * 8 * 4]);
            r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
            assert!(reflected == render_scene_bytes(&mut r, &device, 2));
            assert_eq!(resources, (fault.texture_calls(), fault.bind_group_calls()));

            for mode in [CloudMode::Off, CloudMode::Legacy] {
                r.set_clouds(CloudSettings { mode, ..CloudSettings::default() }, profile.clone());
                let without_decks = render_scene_bytes(&mut r, &device, 2);
                r.set_visual_options(off, 60);
                assert!(without_decks == render_scene_bytes(&mut r, &device, 2));
                r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
            }
        }
    }

    #[test]
    fn water_rain_rings_need_rain_and_toggle_without_recreating_targets() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else { return };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_water(true);
        r.set_water_mode(WaterMode::High).unwrap();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0.0, 1.45, 0.2),
            Vec3::new(0.0, 1.0, 0.0),
            60.0,
        );
        r.set_time(1.25);
        let mut controls = r.sky_clock.controls;
        let dry = render_scene_bytes(&mut r, &device, 2);
        controls.water_rain_rings = 1.;
        r.set_sky_controls(controls);
        assert!(dry == render_scene_bytes(&mut r, &device, 2));
        r.set_rain(RainSettings { enabled: true, density: 1., ..Default::default() });
        let drops = render_scene_bytes(&mut r, &device, 2);
        let resources = (fault.texture_calls(), fault.bind_group_calls());
        controls.water_rain_rings = 0.;
        r.set_sky_controls(controls);
        let plain = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&drops, &plain) > 8);
        controls.water_rain_rings = 1.;
        r.set_sky_controls(controls);
        assert!(drops == render_scene_bytes(&mut r, &device, 2));
        // Compare the ring contribution at two times, cancelling rain streaks
        // and wind motion by subtracting a matching no-ring frame each time.
        r.set_time(1.37);
        let later = render_scene_bytes(&mut r, &device, 2);
        controls.water_rain_rings = 0.;
        r.set_sky_controls(controls);
        let background = render_scene_bytes(&mut r, &device, 2);
        let moving = drops.iter().zip(&plain).zip(later.iter().zip(&background))
            .filter(|&((&a, &b), (&c, &d))| i16::from(a) - i16::from(b) != i16::from(c) - i16::from(d))
            .count();
        assert!(moving > 8, "stationary rain profile");
        assert_eq!(resources, (fault.texture_calls(), fault.bind_group_calls()));
    }

    #[test]
    fn water_contacts_follow_motion_and_reset_on_rewind() {
        let _gpu = gpu_test_lock();
        let Some((_, _, mut r)) = fault_test_renderer() else { return };
        for i in 0..5 {
            r.anim_time = i as f32;
            r.set_water_contact(Some([i as f32, 1., 0.]));
            r.set_water_contact(Some([99., 1., 0.]));
        }
        r.anim_time = 4.5;
        r.set_water_contact(Some([4.01, 1., 0.]));
        r.set_water_contact(None);
        let packed = r.water_uniform_floats();
        assert_eq!(packed[48..52], [4., 1., 0., 4.]);
        assert_eq!(packed[60..64], [1., 1., 0., 1.]);
        r.anim_time = 0.;
        r.set_water_contact(None);
        assert!(r.water_contacts.iter().all(|p| p[3] < 0.));
    }

    #[test]
    fn water_rt_recovers_an_offscreen_sunlit_bank_and_respects_baked_shadow() {
        let _gpu = gpu_test_lock();
        let Ok(instance) = WgpuInstance::new() else { return };
        let Ok(raw) = instance.open_device(None, &DeviceDesc {
            rt_profile: Some(3),
            ..Default::default()
        }) else { return };
        let device: Arc<dyn Device> = Arc::from(raw);
        if !device.capabilities().rt || device.capabilities().max_bind_groups < 4 { return; }
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mut mesh, mut textures, mut batches) = water_test_world();
        // Camera looks down. The entire red wall lies above the top frustum
        // plane. It can only be seen through a reflection in the water.
        for v in mesh.vertices.chunks_exact_mut(10).take(4) {
            v[1] = if v[2] < 0.0 { 1.9 } else { 3.8 };
            v[2] = -2.5;
            v[6] = 0.0;
            v[7] = 1.0;
        }
        textures[0] = solid_texture([255, 0, 0, 255]);
        let eye = Vec3::new(0.0, 1.8, 3.0);
        r.views_mut()[0].camera = crate::Camera::look_at(eye, eye + Vec3::new(0., -0.5, -1.), 40.);
        r.set_environment(Environment {
            sun_dir: [0., 0.1, 1.],
            sun_intensity: 1.,
            sun_color: [1.; 3],
            ambient: [0.; 3],
            ..Default::default()
        });
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_water(true);
        r.set_deferred(true).unwrap();
        r.set_water_mode(WaterMode::High).unwrap();
        r.set_water_ssr(true);
        let mut controls = r.sky_clock.controls;
        controls.water_rt = 1.;
        r.set_sky_controls(controls);
        assert!(r.water_generation().water_rt);
        let old = render_scene_bytes(&mut r, &device, 2);
        controls.water_rt_resolve = 1.;
        r.set_sky_controls(controls);
        let lit = render_scene_bytes(&mut r, &device, 2);
        let brighter = |a: &[u8], b: &[u8]| {
            a.chunks_exact(4).zip(b.chunks_exact(4))
                .filter(|(x, y)| x[0] > y[0].saturating_add(5) && x[1] <= y[1])
                .count()
        };
        let red = brighter(&lit, &old);
        eprintln!("offscreen water RT: {red} brighter red pixels");
        assert!(red > 100);
        controls.water_rt_debug = 1.;
        r.set_sky_controls(controls);
        let diagnostic = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&diagnostic, &lit) > 100);
        controls.water_rt_debug = 0.;
        r.set_sky_controls(controls);
        assert_eq!(changed_pixels(&lit, &render_scene_bytes(&mut r, &device, 2)), 0);
        // A black visibility map differs from an absent visibility map.
        textures.push(solid_texture([0, 0, 0, 255]));
        batches[0].lightmap = 2;
        batches[0].hemi = 2;
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let shadow = render_scene_bytes(&mut r, &device, 2);
        assert!(brighter(&lit, &shadow) > 100);
        assert_eq!(brighter(&shadow, &old), 0);
    }

    #[test]
    fn water_ssr_reflects_visible_opaque_geometry_and_restores_sky() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mut mesh, mut textures, batches) = water_test_world();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0.0, 2.0, 5.0),
            Vec3::new(0.0, 1.0, 0.0),
            60.0,
        );
        r.set_environment(Environment {
            sun_intensity: 0.0,
            ambient: [0.8; 3],
            ..Environment::default()
        });
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_water(true);
        r.set_water_mode(WaterMode::High).unwrap();
        let forward = render_scene_bytes(&mut r, &device, 2);
        r.set_water_ssr(true);
        assert!(forward == render_scene_bytes(&mut r, &device, 2));
        assert!(!r.water_generation().ssr);

        r.set_water_ssr(false);
        r.set_deferred(true).unwrap();
        let sky = render_scene_bytes(&mut r, &device, 2);
        let bytes = r.water_high_bytes();
        let mut controls = r.sky_clock.controls;
        controls.water_refraction = 1.;
        controls.water_rt = 1.;
        r.set_sky_controls(controls);
        assert!(!r.water_generation().water_rt, "refraction alone cannot request RT");
        assert_eq!(r.water_uniform_floats()[46..48], [0., 0.]);
        render_scene_bytes(&mut r, &device, 2);
        assert!(r.water_ssr_for_view(0).is_some());
        assert_eq!(r.water_uniform_floats()[40..43], [1., 0., 0.]);
        controls.water_refraction = 0.;
        controls.water_rt = 0.;
        r.set_sky_controls(controls);
        r.set_water_ssr(true);
        // The bottom below the water plane must never become a reflector.
        assert!(sky == render_scene_bytes(&mut r, &device, 2));
        assert!(r.water_ssr_for_view(0).is_some());
        assert!(r.water_ssr_for_view(1).is_none());
        assert_eq!(r.water_high_bytes(), bytes + 128 * 72 * 8);
        let allocations = (fault.texture_calls(), fault.bind_group_calls());
        r.set_world_view_ranges(0, &[]).unwrap();
        assert!(r.water_ssr_for_view(0).is_none());
        render_scene_bytes(&mut r, &device, 1);
        assert_eq!(allocations, (fault.texture_calls(), fault.bind_group_calls()));
        r.clear_world_view_ranges(0);

        // Stand the red bottom up as a bank facing the camera. Its image
        // must be picked up below the waterline, leaving the wall unchanged.
        textures[0] = solid_texture([255, 0, 0, 255]);
        for v in mesh.vertices.chunks_exact_mut(10).take(4) {
            v[1] = if v[2] < 0.0 { 1.0 } else { 4.0 };
            v[2] = -2.5;
            v[6] = 0.0;
            v[7] = 1.0;
        }
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let reflection = render_scene_bytes(&mut r, &device, 2);
        let stable = (fault.texture_calls(), fault.bind_group_calls());
        assert!(reflection == render_scene_bytes(&mut r, &device, 2));
        controls.water_reflection_fade = 1.;
        r.set_sky_controls(controls);
        let hybrid = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&reflection, &hybrid) > 0);
        assert_eq!(hybrid[..30 * 128 * 4], reflection[..30 * 128 * 4]);
        controls.water_reflection_fade = 0.;
        r.set_sky_controls(controls);
        assert!(reflection == render_scene_bytes(&mut r, &device, 2));
        assert_eq!(stable, (fault.texture_calls(), fault.bind_group_calls()));
        r.set_water_ssr(false);
        let base = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.water_high_bytes(), bytes);
        let mut reflected = 0;
        for (i, (a, b)) in base.chunks_exact(4).zip(reflection.chunks_exact(4)).enumerate() {
            if i / 128 < 30 {
                assert_eq!(a, b, "opaque scene changed");
            } else if b[0] > a[0].saturating_add(5) && b[1] <= a[1] {
                reflected += 1;
            }
        }
        assert!(reflected > 100, "missing red bank reflection ({reflected} pixels)");
        // A wind of 20.5 m/s yields roughness 0.78. Applying the full
        // roughness fade twice used to suppress even a bright bank.
        let original_rain = r.rain();
        for (wind_velocity, expect_reflection) in [(20.5, true), (30.0, false)] {
            r.set_rain(RainSettings {
                wind_velocity,
                ..RainSettings::default()
            });
            let sky_only = render_scene_bytes(&mut r, &device, 2);
            r.set_water_ssr(true);
            let reflected = render_scene_bytes(&mut r, &device, 2);
            let changed = sky_only
                .chunks_exact(4)
                .zip(reflected.chunks_exact(4))
                .skip(30 * 128)
                .filter(|(a, b)| b[0] > a[0].saturating_add(5))
                .count();
            if expect_reflection {
                assert!(changed > 100, "wind erased the bank ({changed} pixels)");
            } else {
                assert!(sky_only == reflected, "rough water should skip the trace");
            }
            r.set_water_ssr(false);
        }
        r.set_rain(original_rain);
        // The frame boundary applies the toggle and releases the previous
        // target. The fault must hit a fresh allocation on the next enable.
        assert!(base == render_scene_bytes(&mut r, &device, 2));
        assert_eq!(r.water_high_bytes(), bytes);
        fault.arm_texture_failure("water-ssr-opaque");
        r.set_water_ssr(true);
        assert!(base == render_scene_bytes(&mut r, &device, 2));
        assert!(r.water_high_active() && r.water_ssr_for_view(0).is_none());
        assert_eq!(r.water_high_bytes(), bytes);
    }

    #[test]
    fn water_displacement_refines_sparse_surfaces_and_restores_original_draws() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else { return };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.views_mut()[0].camera = crate::view::Camera::look_at(
            Vec3::new(0.0, 2.0, 5.0),
            Vec3::new(0.0, 1.0, 0.0),
            60.0,
        );
        r.set_water(true);
        r.set_water_mode(WaterMode::High).unwrap();
        let mut controls = r.sky_clock.controls;
        let initial = r.resident_geometry()[0];
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            let flat = render_bytes(&mut r, &device, 2);
            if !deferred {
                assert_eq!(r.resident_geometry()[0], initial);
            }
            controls.water_displacement = 1.;
            r.set_sky_controls(controls);
            let displaced = render_bytes(&mut r, &device, 2);
            assert!(r.resident_geometry()[0].indices > initial.indices);
            assert!(changed_pixels(&flat, &displaced) > 10);
            controls.water_displacement = 0.;
            r.set_sky_controls(controls);
            assert!(render_bytes(&mut r, &device, 2) == flat);
        }
    }

    #[test]
    fn wave22_water_high_mode_changes_the_frame_and_toggles_back() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        // Water branch off (plain alpha blend): the baseline frame.
        let plain = render_bytes(&mut r, &device, 2);
        assert!(!r.water_enabled() && !r.water_high_active());
        assert_eq!(r.water_mode(), WaterMode::Xray);
        // `xray` mode (Wave 20B port).
        r.set_water(true);
        let xray = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&plain, &xray) > 100, "xray water must draw");
        // `high` mode (GWE water v2): allocates depth copies + pipeline once.
        r.set_water_mode(WaterMode::High).expect("high mode");
        assert!(r.water_high_active());
        assert!(r.water_high_bytes() > 0, "depth copies allocated");
        let high = render_bytes(&mut r, &device, 2);
        assert!(
            changed_pixels(&xray, &high) > 100,
            "high water must differ from the xray port"
        );
        assert!(changed_pixels(&plain, &high) > 100);
        // Weather changes drive the `high` waves deterministically.
        r.set_rain(RainSettings {
            enabled: true,
            density: 0.85,
            color: [0.7, 0.7, 0.8],
            wind_velocity: 20.0,
            wind_direction: 45.0,
        });
        r.set_time(1.5);
        let storm = render_bytes(&mut r, &device, 2);
        assert!(
            changed_pixels(&high, &storm) > 50,
            "wind + rain must change the high water surface"
        );
        // Back to `xray`: byte-identical to the earlier xray frames.
        r.set_rain(RainSettings::default());
        r.set_time(0.0);
        r.set_water_mode(WaterMode::Xray).expect("xray mode");
        assert_eq!(r.water_mode(), WaterMode::Xray);
        assert!(!r.water_high_active() && r.water_high_bytes() == 0);
        assert_eq!(render_bytes(&mut r, &device, 2), xray);
        // Deferred + high: the water is drawn in the Transparent pass with
        // the depth copy taken after the G-buffer pass.
        r.set_water_mode(WaterMode::High).expect("high mode 2");
        r.set_deferred(true).expect("deferred");
        assert!(r.water_high_active());
        let high_def = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&plain, &high_def) > 100, "deferred high water draws");
        // `--no-water` with high active: water falls back to plain blending.
        r.set_water(false);
        assert!(!r.water_high_active());
        let no_water_def = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&high_def, &no_water_def) > 100);
        // Re-enable + forward: the depth copy keeps working after mode flips.
        r.set_water(true);
        r.set_deferred(false).expect("forward");
        let high_fwd_again = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&high_def, &high_fwd_again) > 0);
        assert!(changed_pixels(&xray, &high_fwd_again) > 100);
    }

    #[test]
    fn wave20b_rain_texture_none_restores_procedural_fallback() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        assert!(r.rain_texture_is_fallback(), "procedural streak texture by default");
        let wet = RainSettings {
            enabled: true,
            density: 0.85,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 20.0,
            wind_direction: 0.0,
        };
        r.set_rain(wet);
        r.set_time(1.5);
        let fallback_img = render_bytes(&mut r, &device, 2);
        // A real (opaque white) streak texture replaces the fallback.
        let custom = WorldTexture::rgba8(8, 32, [255u8; 8 * 32 * 4].to_vec());
        r.set_rain_texture(Some(&custom)).expect("custom rain texture");
        assert!(!r.rain_texture_is_fallback(), "custom streak texture bound");
        let custom_img = render_bytes(&mut r, &device, 2);
        assert!(
            changed_pixels(&fallback_img, &custom_img) > 0,
            "a bound streak texture must change the rain layer"
        );
        // `None` restores the built-in procedural fallback (bind groups rebuilt).
        r.set_rain_texture(None).expect("restore fallback");
        assert!(r.rain_texture_is_fallback(), "None restores the procedural fallback");
        let restored = render_bytes(&mut r, &device, 2);
        assert_eq!(
            restored, fallback_img,
            "the restored fallback must render exactly like the default rain layer"
        );
        // An invalid texture is treated like `None` (fallback), never a no-op.
        r.set_rain_texture(Some(&custom)).expect("custom again");
        assert!(!r.rain_texture_is_fallback());
        let broken = WorldTexture::rgba8(0, 0, Vec::new());
        r.set_rain_texture(Some(&broken)).expect("invalid -> fallback");
        assert!(r.rain_texture_is_fallback(), "invalid texture falls back");
        assert_eq!(render_bytes(&mut r, &device, 2), fallback_img);
    }

    #[test]
    fn rain_shares_only_current_coincident_eyes_and_matches_separate_uploads() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else { return };
        r.set_rain(RainSettings { enabled: true, density: 0.85, wind_velocity: 12.,
            ..Default::default() });
        r.set_time(1.5);
        let eye = r.views[0].camera.position;
        for v in &mut r.views[1..] {
            let dir = v.camera.target - v.camera.position;
            v.camera.position = eye;
            v.camera.target = eye + dir;
        }
        let read = |r: &mut Renderer| {
            // RearView renders every other frame.
            for _ in 0..2 {
                r.frame(None).unwrap();
                device.poll(false);
            }
            device.poll(true);
            r.view_targets.iter().map(|t| {
                device.read_texture(t.texture.texture()).unwrap().data
            }).collect::<Vec<_>>()
        };
        r.set_visual_options(DEFAULT_VISUAL_FLAGS & !VISUAL_RAIN_SHARE, 60);
        let legacy = read(&mut r);
        assert_eq!(r.rain_gpu.sources, [0, 1, 2]);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS, 60);
        let shared = read(&mut r);
        assert_eq!(r.rain_gpu.sources, [0, 0, 0]);
        assert!(shared == legacy);
        r.views[1].camera.position.x += 0.001;
        let split = read(&mut r);
        assert_eq!(r.rain_gpu.sources, [0, 1, 0]);
        r.set_visual_options(DEFAULT_VISUAL_FLAGS & !VISUAL_RAIN_SHARE, 60);
        assert!(split == read(&mut r));
        r.set_underground(true);
        r.frame(None).unwrap();
        assert_eq!(r.rain_gpu.quads, 0);
    }

    #[test]
    fn wave20b_rain_is_built_for_every_view() {
        let _gpu = gpu_test_lock();
        let wet = RainSettings {
            enabled: true,
            density: 0.85,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 20.0,
            wind_direction: 0.0,
        };
        // Renders `frames` frames and reads the colour target of view `vi`.
        fn read_view(r: &mut Renderer, device: &Arc<dyn Device>, vi: usize, frames: u32) -> Vec<u8> {
            for _ in 0..frames {
                r.frame(None).expect("frame");
                device.poll(false);
            }
            device.poll(true);
            let data = device
                .read_texture(r.view_targets[vi].texture.texture())
                .expect("read view target")
                .data;
            assert!(!data.is_empty(), "empty readback of view {vi}");
            data
        }
        // ScopeLens and RearView look from their own cameras: each gets its
        // own rain streak cloud, so rain is visible in both view images.
        for vi in [1usize, 2usize] {
            let Some((dev_dry, mut dry)) = test_renderer() else {
                return;
            };
            assert_eq!(dry.rain_gpu.vbs.len(), dry.views().len(), "one rain VB per view");
            dry.set_time(1.5);
            let dry_img = read_view(&mut dry, &dev_dry, vi, 2);
            let Some((dev_wet, mut wet_r)) = test_renderer() else {
                return;
            };
            wet_r.set_rain(wet);
            wet_r.set_time(1.5);
            let wet_img = read_view(&mut wet_r, &dev_wet, vi, 2);
            assert_eq!(wet_img.len(), dry_img.len());
            let changed = wet_img.iter().zip(dry_img.iter()).filter(|(a, b)| a != b).count();
            assert!(
                changed > 0,
                "rain must draw in view {vi} ({})",
                wet_r.views()[vi].name
            );
        }
    }


    // --- wave 24: weather visual v2 (plan 38 §2) --------------------------

    fn wave24_fog() -> crate::weather_visual::HeightFogSettings {
        crate::weather_visual::HeightFogSettings {
            enabled: true,
            density: 0.1,
            falloff: 0.0,
            base_height: 0.0,
            top_height: 600.0,
            color: [0.85, 0.85, 0.85],
            sun_scatter_color: [1.0, 0.93, 0.78],
            sun_scatter_intensity: 0.0,
            anisotropy: 0.0,
            far_plane: 30.0,
        }
    }

    #[test]
    fn wave24_weather_visual_defaults_are_bit_identical() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        let base = render_bytes(&mut r, &device, 2);
        // Applying the default settings (and a non-zero clock) changes
        // nothing: the extended env uniform tail is all zeros, rain is 1
        // layer and gusts are off.
        let d = WeatherVisualSettings::default();
        r.set_weather_visual(d);
        r.set_time(3.25);
        assert_eq!(r.weather_visual(), d);
        assert_eq!(render_bytes(&mut r, &device, 2), base, "default weather visual must be a no-op");
        // Non-default fields with all features off stay bit-identical too.
        r.set_time(0.0);
        let off = WeatherVisualSettings {
            fog: crate::weather_visual::HeightFogSettings {
                enabled: false,
                density: 0.7,
                falloff: 2.0,
                base_height: 1.0,
                top_height: 20.0,
                color: [1.0, 0.0, 0.0],
                sun_scatter_color: [1.0, 1.0, 0.0],
                sun_scatter_intensity: 2.0,
                anisotropy: 0.9,
                far_plane: 50.0,
            },
            wetness: 0.0,
            rain_layers: 1,
            rain_far_length_scale: 5.0,
            rain_far_width_scale: 0.9,
            rain_far_opacity: 0.8,
            rain_far_speed_scale: 2.0,
            wind_gust_factor: 0.0,
            wind_gust_period: 2.0,
        };
        r.set_weather_visual(off);
        assert_eq!(render_bytes(&mut r, &device, 2), base, "disabled fog/wet/gust must be a no-op");
    }

    #[test]
    fn local_mist_changes_low_rays_only_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mesh, textures, batches) = test_world();
        let mist = crate::celestial::SkyControls { fog_volume: 1.0, ..Default::default() };
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            for height in [0.0, 40.0] {
                let mut elevated = mesh.clone();
                for vertex in elevated.vertices.chunks_exact_mut(10) {
                    vertex[1] += height;
                }
                r.set_world_batches(&elevated, &textures, &batches).unwrap();
                r.views_mut()[0].camera = crate::Camera::look_at(
                    Vec3::new(0.0, height + 1.0, 20.0),
                    Vec3::new(0.0, height + 1.0, 0.0),
                    16.0,
                );
                r.set_sky_controls(Default::default());
                let clear = render_bytes(&mut r, &device, 2);
                r.set_sky_controls(mist);
                let fogged = render_bytes(&mut r, &device, 2);
                if height == 0.0 {
                    assert!(changed_pixels(&clear, &fogged) > 100, "low rays, deferred={deferred}");
                } else {
                    assert_eq!(changed_pixels(&clear, &fogged), 0, "rays entirely above the layer, deferred={deferred}");
                }
            }
        }
    }

    #[test]
    fn wave24_height_fog_changes_world_and_sky() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        let base = render_bytes(&mut r, &device, 2);
        let base_lum = mean_lum(&base);
        // Uniform height fog over the scene + sky (far plane 30 m).
        let fog = wave24_fog();
        r.set_weather_visual(WeatherVisualSettings { fog, ..WeatherVisualSettings::default() });
        let fogged = render_bytes(&mut r, &device, 2);
        let (mean, gt2, _gt4, _gt8) = image_diff(&base, &fogged);
        eprintln!("wave24 fog (falloff 0): mean {mean:.3} LSB, >2: {gt2:.2}%");
        assert!(mean > 3.0, "height fog must change world + sky pixels (mean {mean:.3})");
        assert!(gt2 > 10.0, "expected many fogged pixels ({gt2:.2}%)");
        let fogged_lum = mean_lum(&fogged);
        assert!(
            fogged_lum > base_lum,
            "light fog colour must brighten the frame ({fogged_lum:.2} vs {base_lum:.2})"
        );
        // Exponential falloff thins the fog with camera height (~2.2 m).
        let falloff = crate::weather_visual::HeightFogSettings { falloff: 0.5, ..fog };
        r.set_weather_visual(WeatherVisualSettings { fog: falloff, ..WeatherVisualSettings::default() });
        let thin = render_bytes(&mut r, &device, 2);
        let (mean_thin, ..) = image_diff(&base, &thin);
        let (mean_between, ..) = image_diff(&fogged, &thin);
        eprintln!("wave24 fog falloff 0.5: mean {mean_thin:.3} LSB (vs {mean:.3}), between {mean_between:.3}");
        assert!(mean_thin < mean, "falloff must reduce fog at camera height ({mean_thin:.3} < {mean:.3})");
        assert!(mean_thin > 0.5, "falloff fog still visible ({mean_thin:.3})");
        // Sun in-scattering adds brightness on top of the ambient fog colour.
        let scatter = crate::weather_visual::HeightFogSettings {
            sun_scatter_intensity: 2.0,
            anisotropy: 0.6,
            ..fog
        };
        r.set_weather_visual(WeatherVisualSettings { fog: scatter, ..WeatherVisualSettings::default() });
        let sunny = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&fogged, &sunny) > 0, "sun scatter must change the fog");
        // Disabling restores the exact baseline frame.
        r.set_weather_visual(WeatherVisualSettings::default());
        assert_eq!(render_bytes(&mut r, &device, 2), base, "disabling height fog restores the frame");

        // Deferred-lite: height fog runs in `lighting.wgsl` (and `sky.wgsl`).
        r.set_deferred(true).expect("deferred");
        let def_base = render_bytes(&mut r, &device, 2);
        r.set_weather_visual(WeatherVisualSettings { fog, ..WeatherVisualSettings::default() });
        let def_fog = render_bytes(&mut r, &device, 2);
        let (def_changed, ..) = image_diff(&def_base, &def_fog);
        let (def_base_vs_base, ..) = image_diff(&base, &def_base);
        eprintln!(
            "wave24 deferred fog mean {def_changed:.3}; def_base vs base {def_base_vs_base:.3}; lum base {:.2} fogged {:.2} def_base {:.2} def_fog {:.2}",
            mean_lum(&base),
            mean_lum(&fogged),
            mean_lum(&def_base),
            mean_lum(&def_fog)
        );
        assert!(def_changed > 3.0, "deferred height fog must change the frame ({def_changed:.3})");
        // Forward vs deferred parity with the same fog.
        let (mean_par, gt2_par, gt4_par, gt8_par) = image_diff(&fogged, &def_fog);
        eprintln!(
            "wave24 fog forward/deferred parity: mean {mean_par:.3} LSB, >2: {gt2_par:.2}%, >4: {gt4_par:.2}%, >8: {gt8_par:.2}%"
        );
        assert!(mean_par < 2.5, "deferred fog must match forward (mean {mean_par:.3} LSB)");
        assert!(gt8_par < 1.0, "at most 1% of pixels may differ by more than 8 LSB ({gt8_par:.3}%)");
    }

    #[test]
    fn material_pbr_changes_flashlight_response_and_restores_both_raster_variants() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 256, height: 144, surface_format: None, hdr: true,
        }).unwrap();
        let (mesh, mut textures, mut batches) = test_world();
        textures[0] = solid_texture([105, 95, 85, 255]);
        let center = Vec3::new(-2., 1., 0.);
        r.views_mut()[0].camera = crate::Camera::look_at(center + Vec3::Z, center, 60.);
        r.set_underground(true);
        r.set_flashlight(true);
        r.set_deferred(true).unwrap();
        let bytes = r.gbuffer_bytes();
        let enabled = RayOptions {
            material_pbr: true,
            ..Default::default()
        };
        for (gtao, gloss, specular) in [(false, 8.0, 0.5), (true, 32.0, 0.8)] {
            batches[0].gloss = gloss;
            batches[0].specular = specular;
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_gtao(gtao);
            let baseline = render_bytes(&mut r, &device, 2);
            r.set_ray_options(enabled);
            let lit = render_bytes(&mut r, &device, 2);
            let changed = changed_pixels(&baseline, &lit);
            assert!(changed > 100, "gloss {gloss}, changed {changed}, luminance {} -> {}",
                mean_lum(&baseline), mean_lum(&lit));
            assert_eq!(r.gbuffer_bytes(), bytes);
            r.set_ray_options(RayOptions::default());
            assert!(render_bytes(&mut r, &device, 2) == baseline);
        }
    }

    #[test]
    fn wave24_wet_surfaces_darken_and_match_deferred() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mut mesh, textures, mut batches) = test_world();
        for b in &mut batches {
            b.specular = 0.35;
            b.gloss = 16.0;
        }
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_time(1.5);
        let dry = render_bytes(&mut r, &device, 2);
        let dry_lum = mean_lum(&dry);
        let wet = WeatherVisualSettings { wetness: 1.0, ..WeatherVisualSettings::default() };
        r.set_weather_visual(wet);
        let wet_img = render_bytes(&mut r, &device, 2);
        let changed = changed_pixels(&dry, &wet_img);
        let wet_lum = mean_lum(&wet_img);
        eprintln!("wave24 wet: {changed} px changed, mean lum {dry_lum:.2} -> {wet_lum:.2}");
        assert!(changed > 500, "wetness must change lit world pixels ({changed})");
        assert!(wet_lum < dry_lum, "wet albedo darkening must lower mean luminance ({wet_lum:.2} vs {dry_lum:.2})");
        // Half wetness sits between the dry and fully wet frames.
        r.set_weather_visual(WeatherVisualSettings { wetness: 0.5, ..WeatherVisualSettings::default() });
        let half = render_bytes(&mut r, &device, 2);
        let (half_diff, ..) = image_diff(&dry, &half);
        let (full_diff, ..) = image_diff(&dry, &wet_img);
        assert!(half_diff > 0.1 && half_diff < full_diff, "half wetness lies between ({half_diff:.3} vs {full_diff:.3})");
        // Wet walls darken, and their normals stay fixed as the clock advances.
        r.set_weather_visual(wet);
        r.set_time(2.7);
        let wet_later = render_bytes(&mut r, &device, 2);
        assert_eq!(wet_img, wet_later, "vertical surfaces must stay free of animated pooling");
        r.set_time(1.5);
        // Dry again: bit-identical to the baseline frame.
        r.set_weather_visual(WeatherVisualSettings::default());
        assert_eq!(render_bytes(&mut r, &device, 2), dry, "wetness 0 must restore the dry frame");

        // Deferred-lite parity: the G-buffer carries the wet albedo / gloss /
        // normal / specular weight and lighting reproduces the forward look.
        r.set_deferred(true).expect("deferred");
        r.set_weather_visual(WeatherVisualSettings::default());
        let dry_def = render_bytes(&mut r, &device, 2);
        r.set_weather_visual(wet);
        let wet_def = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&dry_def, &wet_def) > 500, "deferred wet must change the frame");
        let (mean_par, gt2_par, gt4_par, gt8_par) = image_diff(&wet_img, &wet_def);
        eprintln!(
            "wave24 wet forward/deferred parity: mean {mean_par:.3} LSB, >2: {gt2_par:.2}%, >4: {gt4_par:.2}%, >8: {gt8_par:.2}%"
        );
        assert!(mean_par < 2.5, "wet deferred must match forward (mean {mean_par:.3} LSB)");
        assert!(gt8_par < 1.5, "at most 1.5% of pixels may differ by more than 8 LSB ({gt8_par:.3}%)");

        // Tilt the quads 60 degrees about X to make upward-facing surfaces.
        for vertex in mesh.vertices.chunks_exact_mut(10) {
            let y = vertex[1] - 1.0;
            vertex[1] = 1.0 + y * 0.5;
            vertex[2] = -y * 0.75_f32.sqrt();
            vertex[6] = 0.75_f32.sqrt();
            vertex[7] = 0.5;
        }
        r.set_world_batches(&mesh, &textures, &batches).expect("upload tilted world");
        for deferred in [false, true] {
            r.set_deferred(deferred).expect("set renderer path");
            r.set_time(1.5);
            let before = render_bytes(&mut r, &device, 2);
            r.set_time(2.7);
            let after = render_bytes(&mut r, &device, 2);
            assert!(changed_pixels(&before, &after) > 0, "wet film must animate (deferred={deferred})");
        }
    }

    // A real skinned caster outside the camera frustum. Only its projected
    // shadow can change the visible wall.
    fn local_quad(r: &mut Renderer, half: f32, horizontal: bool) {
        let vertices = [(-half,-half),(half,-half),(half,half),(-half,half)]
            .map(|(x,y)| crate::skinned::SkinnedVertex {
                position: if horizontal { [x,0.,y] } else { [x,y,0.] },
                uv: [0.;2], normal: [0.,1.,0.], bones: [0;4], weights: [1.,0.,0.,0.],
            });
        let mesh = SkinnedMesh {
            vertices: vertices.to_vec(), indices: vec![0,1,2,0,2,3,2,1,0,3,2,0], bone_count: 1,
        };
        r.set_skinned_mesh(&mesh, &solid_texture([255;4])).unwrap();
    }

    fn move_local_quad(r: &mut Renderer, position: Vec3) {
        r.set_skinned_instances(&[SkinnedInstance {
            model: Mat4::from_translation(position), tint: [1.;4], skin: &[Mat4::IDENTITY],
        }]).unwrap();
    }

    #[test]
    fn sun_volume_stops_under_a_roof_and_underground() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        r.set_deferred(true).unwrap();
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 6.), Vec3::Y, 60.);
        r.set_environment(Environment {
            sun_dir: Vec3::Y.to_array(),
            sun_intensity: 1.0,
            ..Default::default()
        });
        // Vertical wall facing the camera. The roof shields the left half
        // of the camera frustum from the overhead sun.
        let (mut mesh, textures, batches) = test_world();
        let points = [
            [-6., -3., 0.], [6., -3., 0.], [6., 5., 0.], [-6., 5., 0.],
            [-7., 5., -2.], [0., 5., -2.], [0., 5., 8.], [-7., 5., 8.],
        ];
        for (v, p) in mesh.vertices.chunks_exact_mut(WORLD_VERTEX_FLOATS).zip(points) {
            v[..3].copy_from_slice(&p);
        }
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let capture = |r: &mut Renderer, volume, density| {
            r.set_ray_options(RayOptions { volume, density, ..Default::default() });
            render_bytes(r, &device, 2)
        };
        let no_maps = capture(&mut r, 2, 1.);
        assert!(no_maps == capture(&mut r, 3, 1.));
        // At six metres the open half of the wall sees all eight samples.
        // Move the splits through the ray without changing its integral.
        let mut open_gain = None;
        for (cascades, max_distance, split_lambda) in [
            (1, 16., 0.8), (2, 16., 0.8), (3, 7., 0.), (4, 6.5, 0.),
        ] {
            r.set_shadows(ShadowSettings {
                enabled: true, resolution: 512, cascades, max_distance, split_lambda,
                ..Default::default()
            });
            let base = capture(&mut r, 2, 1.);
            assert!(base == capture(&mut r, 3, 0.));
            let shafts = capture(&mut r, 3, 1.);
            let gain = |x: usize| {
                let i = (36 * 128 + x) * 4;
                i32::from(shafts[i + 1]) - i32::from(base[i + 1])
            };
            assert!(gain(96) > 1 && gain(32) < gain(96) / 2,
                "{cascades} cascades, sun volume under roof / in opening: {} / {}", gain(32), gain(96));
            let reference = *open_gain.get_or_insert(gain(96));
            assert!(gain(96).abs_diff(reference) <= 1,
                "{cascades} cascades changed open-air gain from {reference} to {}", gain(96));
        }
        r.set_underground(true);
        assert!(capture(&mut r, 2, 1.) == capture(&mut r, 3, 1.));
    }

    #[test]
    fn local_volume_respects_light_coverage_and_indoor_quality_levels() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let target = Vec3::new(-2., 1., 0.);
        r.views_mut()[0].camera = crate::Camera::look_at(target + Vec3::Z, target, 60.);
        r.set_deferred(true).unwrap();
        r.set_underground(true);
        r.set_contact_shadows(true);
        let capture = |r: &mut Renderer, volume| {
            r.set_ray_options(RayOptions { volume, density: 2., ..Default::default() });
            render_bytes(r, &device, 2)
        };
        assert!(capture(&mut r, 0) == capture(&mut r, 3));
        for (beam, lamp) in [(true, false), (false, true), (true, true)] {
            r.set_flashlight(beam);
            let overhead = [[-2., 3., 1., 6., 1., 1., 1., 0.]];
            r.set_indoor_lamps(if lamp { &overhead } else { &[] });
            let base = capture(&mut r, 0);
            let low = capture(&mut r, 1);
            let high = capture(&mut r, 2);
            assert!(high == capture(&mut r, 3));
            for lit in [&low, &high] {
                assert!(changed_pixels(&base, lit) > 100, "beam={beam}, lamp={lamp}");
                assert!(mean_lum(lit) > mean_lum(&base));
                if !lamp {
                    // Left of the offset lens, the entire ray misses the cone.
                    let i = (36 * 128 + 12) * 4;
                    assert_eq!(&base[i..i + 4], &lit[i..i + 4]);
                }
            }
        }
    }

    #[test]
    fn underground_blocks_weather_and_flashlight_is_reversible() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 256,
            height: 144,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let center = Vec3::new(-2., 1., 0.);
        r.views_mut()[0].camera = crate::Camera::look_at(center + Vec3::Z, center, 60.);
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.set_underground(true);
            let dark = render_bytes(&mut r, &device, 2);
            r.set_environment(Environment {
                ambient: [0.9; 3],
                sun_intensity: 3.,
                fog_density: 0.9,
                ..Environment::default()
            });
            assert!(dark == render_bytes(&mut r, &device, 2), "weather leaked indoors");
            r.set_flashlight(true);
            let lit = render_bytes(&mut r, &device, 2);
            let changed = changed_pixels(&dark, &lit);
            assert!(changed > 500, "torch changed {changed} pixels, deferred={deferred}");
            if deferred {
                r.set_contact_shadows(true);
                local_quad(&mut r, 0.028, false);
                move_local_quad(&mut r, Vec3::new(-1.784, 1., 0.9));
                let shadow = render_bytes(&mut r, &device, 2);
                assert!(changed_pixels(&lit, &shadow) > 100);
                r.set_contact_shadows(false);
                assert!(render_bytes(&mut r, &device, 2) == lit);
                r.set_contact_shadows(true);
                move_local_quad(&mut r, Vec3::new(2., 1., 0.9));
                assert!(render_bytes(&mut r, &device, 2) == lit);
                r.set_skinned_instances(&[]).unwrap();
                r.set_contact_shadows(false);
            }
            r.set_flashlight(false);
            assert!(dark == render_bytes(&mut r, &device, 2));
            r.set_underground(false);
            assert!(changed_pixels(&dark, &render_bytes(&mut r, &device, 2)) > 500);
        }
    }

    #[test]
    fn lamp_penumbra_changes_receiver_with_identical_geometry() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 960,
            height: 540,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mesh, mut textures, mut batches) = test_world();
        textures[0] = solid_texture([215, 215, 215, 255]);
        textures.push(solid_texture([200, 200, 200, 255]));
        batches[0].lightmap = 2;
        batches[0].hemi = 2;
        r.set_underground(true);
        r.set_indoor_lamps(&[[-2., 3., 2., 6., 1., 1., 1., 0.]]);
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let center = Vec3::new(-2., 1., 0.);
        r.views_mut()[0].camera = crate::Camera::look_at(center + Vec3::Z, center, 60.);
        r.set_deferred(true).unwrap();
        r.set_contact_shadows(true);
        local_quad(&mut r, 0.145, false);
        let mut widths = Vec::new();
        for (pose, z) in [("near", 0.22), ("far", 1.0)] {
            move_local_quad(&mut r, Vec3::new(-2., 1. + z, z));
            r.gbuffer[0].local.hard_edges = true;
            let hard = render_bytes(&mut r, &device, 2);
            r.gbuffer[0].local.hard_edges = false;
            let soft = render_bytes(&mut r, &device, 2);
            let edge = |img: &[u8]| img.chunks_exact(4).skip(270*960).take(960)
                .zip(hard.chunks_exact(4).skip(270*960)).filter(|(a,b)| a[0].abs_diff(b[0]) > 2).count();
            widths.push(edge(&soft));
            if let Some(dir) = std::env::var_os("GWE_SHADOW_CAPTURE") {
                for (id, frame) in [("hard", hard), ("soft", soft)] {
                    let path = std::path::Path::new(&dir).join(format!("{pose}-{id}.png"));
                    let mut png = png::Encoder::new(std::fs::File::create(path).unwrap(), 960, 540);
                    png.set_color(png::ColorType::Rgba);
                    png.write_header().unwrap().write_image_data(&frame).unwrap();
                }
            }
        }
        assert!(widths[1] > widths[0] && widths[0] > 0, "{widths:?}");
    }

    #[test]
    fn indoor_lamp_shadow_moves_across_baked_wall_and_clears() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mesh, mut textures, mut batches) = test_world();
        textures.push(solid_texture([96, 96, 96, 255]));
        batches[0].lightmap = 2;
        batches[0].hemi = 2;
        r.set_underground(true);
        r.set_indoor_lamps(&[[-2., 3., 2., 6., 1., 1., 1., 0.]]);
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let center = Vec3::new(-2., 1., 0.);
        r.views_mut()[0].camera = crate::Camera::look_at(center + Vec3::Z, center, 60.);
        r.set_deferred(true).unwrap();
        r.set_contact_shadows(true);
        let empty = render_bytes(&mut r, &device, 2);
        local_quad(&mut r, 0.15, true);
        move_local_quad(&mut r, Vec3::new(-2.2, 2., 1.));
        let left = render_bytes(&mut r, &device, 2);
        move_local_quad(&mut r, Vec3::new(-1.8, 2., 1.));
        let right = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&left, &right) > 100);
        assert!(changed_pixels(&empty, &left) > 100);
        r.set_skinned_instances(&[]).unwrap();
        assert!(render_bytes(&mut r, &device, 2) == empty);

        // Republish a rigid panel behind the camera and between lamp and wall.
        let mut panel = mesh.clone();
        for v in panel.vertices.chunks_exact_mut(WORLD_VERTEX_FLOATS).skip(4) {
            v[0] = -2.0 + (v[0] - 2.0) * 0.2;
            v[2] = 1.15 + (v[1] - 1.0) * 0.15;
            v[1] = 2.15;
        }
        panel.indices[6..].copy_from_slice(&[4,6,5,4,7,6]);
        r.set_world_batches(&panel, &textures, &batches).unwrap();
        let blocked = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&empty, &blocked) > 100);
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        assert!(render_bytes(&mut r, &device, 2) == empty);
    }

    #[test]
    fn snow_cover_respects_normals_roofs_and_quality_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128, height: 72, surface_format: None, hdr: true,
        }).unwrap();
        let (mut mesh, textures, batches) = test_world();
        r.views_mut()[0].camera = crate::Camera::look_at(Vec3::new(0., 1., 4.), Vec3::Y, 60.);
        // Keep one upright control wall. Give the left quad a floor normal.
        for vertex in mesh.vertices[..40].chunks_exact_mut(10) {
            vertex[5..8].copy_from_slice(&[0., 1., 0.]);
        }
        let a = [-8., 4., -8.];
        let b = [8., 4., -8.];
        let c = [8., 4., 8.];
        let d = [-8., 4., 8.];
        let roof = crate::rain_cover::RainCover::from_triangles(
            [-8., 0., -8., 8., 4., 8.], [[a, b, c], [a, c, d]],
        ).unwrap();
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_snow_cover(8., 0, 0.7, 0.8);
            let dry = render_bytes(&mut r, &device, 2);
            r.set_snow_cover(8., 1, 0.7, 0.8);
            let low = render_bytes(&mut r, &device, 2);
            r.set_snow_cover(8., 2, 0.7, 0.8);
            let high = render_bytes(&mut r, &device, 2);
            let pixels = changed_pixels(&dry, &low);
            let red = dry.chunks_exact(4).filter(|p| p[0] > p[2]).count();
            assert!(red > 0, "floor must be visible");
            assert_eq!(pixels, red, "the entire red floor must change, deferred={deferred}");
            assert!(changed_pixels(&low, &high) > red / 2);
            let mut sides = [0usize; 2];
            for (a, b) in dry.chunks_exact(128 * 4).zip(high.chunks_exact(128 * 4)) {
                sides[0] += changed_pixels(&a[..256], &b[..256]);
                sides[1] += changed_pixels(&a[256..], &b[256..]);
            }
            assert_eq!(sides[0].min(sides[1]), 0, "wall stays dry");
            r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&roof)).unwrap();
            assert!(render_bytes(&mut r, &device, 2) == dry);
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_snow_cover(0., 2, 0.7, 0.8);
            assert!(render_bytes(&mut r, &device, 2) == dry);

            let mut canopy = crate::rain_cover::RainCover::from_classified_triangles(
                [-8., 0., -8., 8., 4., 8.], [([a, b, c], true), ([a, c, d], true)],
            ).unwrap();
            canopy.set_foliage_batches(vec![batches[1].index_start]);
            r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&canopy)).unwrap();
            r.set_snow_cover(8., 2, 0., 0.);
            assert!(render_bytes(&mut r, &device, 2) == dry);
            r.set_snow_cover(8., 2, 1., 0.);
            let ground = render_bytes(&mut r, &device, 2);
            assert_eq!(changed_pixels(&dry, &ground), red);
            r.set_snow_cover(8., 2, 1., 1.);
            assert!(changed_pixels(&ground, &render_bytes(&mut r, &device, 2)) > 0);
        }
        r.set_climate_day(Some(200.));
        r.set_sky_controls(crate::celestial::SkyControls { day: 88., ..Default::default() });
        assert_eq!(r.sky_clock.controls.day, 200.);
        r.set_climate_day(None);
        assert_eq!(r.sky_clock.controls.day, 88.);
    }

    #[test]
    fn rain_cover_keeps_sheltered_materials_dry_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, mut batches) = test_world();
        for b in &mut batches {
            b.specular = 0.35;
            b.gloss = 16.0;
        }
        let a = [-8.0, 4.0, -8.0];
        let b = [8.0, 4.0, -8.0];
        let c = [8.0, 4.0, 8.0];
        let d = [-8.0, 4.0, 8.0];
        let roof = crate::rain_cover::RainCover::from_triangles(
            [-8.0, 0.0, -8.0, 8.0, 4.0, 8.0], [[a, b, c], [a, c, d]],
        ).expect("build roof");
        for deferred in [false, true] {
            r.set_deferred(deferred).expect("set renderer path");
            r.set_world_batches(&mesh, &textures, &batches).expect("upload open world");
            r.set_weather_visual(WeatherVisualSettings::default());
            let dry = render_bytes(&mut r, &device, 2);
            r.set_weather_visual(WeatherVisualSettings { wetness: 1.0, ..Default::default() });
            let wet = render_bytes(&mut r, &device, 2);
            assert!(changed_pixels(&dry, &wet) > 500, "open quad must visibly get wet");
            r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&roof))
                .expect("upload world with roof");
            let sheltered = render_bytes(&mut r, &device, 2);
            let mut controls = crate::celestial::SkyControls::default();
            controls.wet_patches = 1.;
            controls.rain_slant = 1.;
            controls.rain_splashes = 1.;
            controls.wet_drying = 1.;
            r.set_sky_controls(controls);
            r.set_rain(RainSettings { wind_velocity: 10., enabled: false, ..Default::default() });
            assert!(r.surface_drying_rate() >= 1.5);
            assert!(sheltered == render_bytes(&mut r, &device, 2));
            r.set_sky_controls(Default::default());
            assert_eq!(r.surface_drying_rate(), 1.);
            assert_eq!(changed_pixels(&dry, &sheltered), 0, "roof must keep quad dry (deferred={deferred})");

            // End the roof halfway across the right panel at x=2.
            let mut half = crate::rain_cover::RainCover::from_triangles(
                [-8.0, 0.0, -8.0, 8.0, 4.0, 8.0], [[a, b, c], [a, c, d]],
            ).unwrap();
            let split = ((2.0 - half.grid[0]) * half.grid[2]) as usize;
            for row in std::sync::Arc::make_mut(&mut half.heights).chunks_exact_mut(half.size[0] as usize) {
                row[split..].fill(0.0);
            }
            r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&half)).unwrap();
            let edge = render_bytes(&mut r, &device, 2);
            let mixed = edge.chunks_exact(4).zip(dry.chunks_exact(4)).zip(wet.chunks_exact(4))
                .filter(|((pixel, dry), wet)| dry != wet && pixel != dry && pixel != wet)
                .count();
            assert!(mixed > 0, "missing partial wetness, deferred={deferred}");
        }
    }

    #[test]
    fn wet_patches_keep_damp_ground_between_puddles_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_primary(device.clone(), RendererConfig {
            width: 128,
            height: 72,
            surface_format: None,
            hdr: true,
        }).unwrap();
        let (mesh, textures, batches) = flat_world_quad(0.0, 0, WorldBlendMode::Opaque);
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.views_mut()[0].camera =
            crate::Camera::look_at(Vec3::new(0.0, 5.0, 5.0), Vec3::ZERO, 48.0);
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.set_sky_controls(Default::default());
            r.set_weather_visual(WeatherVisualSettings { wetness: 1.0, ..Default::default() });
            let wet = render_bytes(&mut r, &device, 2);
            r.set_sky_controls(crate::celestial::SkyControls {
                wet_patches: 1.0,
                ..Default::default()
            });
            let patchy = render_bytes(&mut r, &device, 2);
            assert!(changed_pixels(&wet, &patchy) > 100, "drained ground, deferred={deferred}");

            r.set_weather_visual(Default::default());
            let dry_with_patches = render_bytes(&mut r, &device, 2);
            r.set_sky_controls(Default::default());
            let dry = render_bytes(&mut r, &device, 2);
            assert_eq!(dry_with_patches, dry, "dry ground, deferred={deferred}");
            let pooled = patchy.chunks_exact(4).zip(wet.chunks_exact(4)).zip(dry.chunks_exact(4))
                .filter(|((patch, wet), dry)| patch == wet && wet != dry)
                .count();
            assert!(pooled > 20, "pools retain full wetness, deferred={deferred}");
        }
    }

    #[test]
    fn moving_rain_cover_follows_pose_and_clears_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        let center = Vec3::new(0., 4., 0.);
        let half = Vec3::new(4., 0.1, 0.5);
        let controls = crate::celestial::SkyControls {
            rain_dynamic_cover: 1.,
            ..Default::default()
        };
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            r.set_world_batches(&mesh, &textures, &batches).unwrap();
            r.set_weather_visual(Default::default());
            let dry = render_bytes(&mut r, &device, 2);
            r.set_weather_visual(WeatherVisualSettings { wetness: 1., ..Default::default() });
            let wet = render_bytes(&mut r, &device, 2);
            assert!(changed_pixels(&dry, &wet) > 500);

            // The test panels straddle X=0. A quarter turn uncovers both.
            let roof = (center, half, glam::Quat::IDENTITY);
            r.set_rain_colliders(std::iter::once(roof));
            assert!(render_bytes(&mut r, &device, 2) == wet);
            r.set_sky_controls(controls);
            assert!(render_bytes(&mut r, &device, 2) == dry);
            let turned = glam::Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
            r.set_rain_colliders(std::iter::once((center, half, turned)));
            assert!(render_bytes(&mut r, &device, 2) == wet);
            r.set_rain_colliders(std::iter::once(roof));
            assert!(render_bytes(&mut r, &device, 2) == dry);
            r.set_rain_colliders(std::iter::empty());
            assert!(render_bytes(&mut r, &device, 2) == wet);

            // The roof no longer overlaps either panel in XZ. Rain from
            // +Z at ten degrees reaches it between z=0.88 and z=1.24.
            let shifted = (Vec3::new(0., 7., 1.), half, glam::Quat::IDENTITY);
            r.set_rain_colliders(std::iter::once(shifted));
            assert!(render_bytes(&mut r, &device, 2) == wet);
            r.set_sky_controls(crate::celestial::SkyControls { rain_slant: 1., ..controls });
            r.set_rain(RainSettings {
                enabled: true,
                density: 1.,
                wind_direction: 270.,
                wind_velocity: 20.,
                ..Default::default()
            });
            let slanted = render_bytes(&mut r, &device, 2);
            r.set_weather_visual(Default::default());
            assert!(render_bytes(&mut r, &device, 2) == slanted);
            r.set_rain(Default::default());
            r.set_sky_controls(Default::default());
        }
    }

    #[test]
    fn rain_streaks_do_not_penetrate_static_cover() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        let a = [-100.0, 100.0, -100.0];
        let b = [100.0, 100.0, -100.0];
        let c = [100.0, 100.0, 100.0];
        let d = [-100.0, 100.0, 100.0];
        let roof = crate::rain_cover::RainCover::from_triangles(
            [-100., 0., -100., 100., 100., 100.], [[a, b, c], [a, c, d]],
        ).expect("build roof");
        r.set_world_batches(&mesh, &textures, &batches).expect("open world");
        r.set_time(1.5);
        let dry = render_bytes(&mut r, &device, 2);
        r.set_rain(RainSettings { enabled: true, density: 1.0, ..Default::default() });
        let open = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&dry, &open) > 100, "rain must be visible in the open");
        r.set_sky_controls(crate::celestial::SkyControls {
            rain_dynamic_cover: 1.,
            ..Default::default()
        });
        // Enclose the rain emitter in a moving blocker, then replace the world.
        r.set_rain_colliders(std::iter::once((
            Vec3::Y * 60., Vec3::new(100., 45., 100.), glam::Quat::IDENTITY,
        )));
        assert!(render_bytes(&mut r, &device, 2) == dry);
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        assert!(render_bytes(&mut r, &device, 2) == open);
        r.set_world_batches_with_rain_cover(&mesh, &textures, &batches, Some(&roof))
            .expect("world with cover");
        assert_eq!(render_bytes(&mut r, &device, 2), dry, "no rain pixels below the roof");
        r.set_world_batches(&mesh, &textures, &batches).expect("restore open world");
        assert_eq!(render_bytes(&mut r, &device, 2), open);
    }

    #[test]
    fn wave24_rain_two_layers_and_gusts_are_deterministic() {
        let _gpu = gpu_test_lock();
        let wet_rain = RainSettings {
            enabled: true,
            density: 0.85,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 20.0,
            wind_direction: 0.0,
        };
        let base_quads = rain_quad_count(wet_rain.density);
        // 1 layer (default): baseline frame + legacy quad count.
        let Some((dev1, mut r1)) = test_renderer() else {
            return;
        };
        r1.set_rain(wet_rain);
        r1.set_time(1.5);
        let single = render_bytes(&mut r1, &dev1, 2);
        assert_eq!(r1.rain_quads(), base_quads);
        // Default settings keep the exact legacy rain buffer/frame.
        r1.set_weather_visual(WeatherVisualSettings::default());
        assert_eq!(render_bytes(&mut r1, &dev1, 2), single);

        let two = WeatherVisualSettings {
            rain_layers: 2,
            ..WeatherVisualSettings::default()
        };
        let (n, f) = rain_layer_quads(base_quads, 2);
        // 2 layers: more quads, deterministic per time, changed frame.
        let Some((dev2, mut r2)) = test_renderer() else {
            return;
        };
        r2.set_rain(wet_rain);
        r2.set_time(1.5);
        r2.set_weather_visual(two);
        let layered = render_bytes(&mut r2, &dev2, 2);
        assert_eq!(r2.rain_quads(), n + f);
        assert!(r2.rain_quads() > base_quads, "two layers add quads");
        assert!(
            changed_pixels(&single, &layered) > 500,
            "second rain layer must change the frame"
        );
        let Some((dev3, mut r3)) = test_renderer() else {
            return;
        };
        r3.set_rain(wet_rain);
        r3.set_time(1.5);
        r3.set_weather_visual(two);
        assert_eq!(
            render_bytes(&mut r3, &dev3, 2),
            layered,
            "two-layer rain must be deterministic at a fixed time"
        );
        // Back to 1 layer on the same renderer restores the single-layer frame.
        r2.set_weather_visual(WeatherVisualSettings::default());
        assert_eq!(render_bytes(&mut r2, &dev2, 2), single, "1 layer restores the baseline rain frame");

        // Wind gusts modulate the streaks deterministically (peak at t=1 s
        // for a 4 s period; one layer keeps the legacy quad count).
        let gusty = WeatherVisualSettings {
            wind_gust_factor: 0.8,
            wind_gust_period: 4.0,
            ..WeatherVisualSettings::default()
        };
        let Some((dev4, mut r4)) = test_renderer() else {
            return;
        };
        r4.set_rain(wet_rain);
        r4.set_time(1.5);
        r4.set_weather_visual(gusty);
        let gust_frame = render_bytes(&mut r4, &dev4, 2);
        assert_eq!(r4.rain_quads(), base_quads, "gusts do not change the quad count");
        assert!(changed_pixels(&single, &gust_frame) > 100, "gusts must change the rain frame");
        let Some((dev5, mut r5)) = test_renderer() else {
            return;
        };
        r5.set_rain(wet_rain);
        r5.set_time(1.5);
        r5.set_weather_visual(gusty);
        assert_eq!(render_bytes(&mut r5, &dev5, 2), gust_frame, "gusts deterministic at fixed time");

        // Deferred: the Transparent pass draws both layers in one call.
        let Some((dev_d, mut rd)) = test_renderer() else {
            return;
        };
        rd.set_deferred(true).expect("deferred");
        rd.set_rain(wet_rain);
        rd.set_time(1.5);
        let def_single = render_bytes(&mut rd, &dev_d, 2);
        rd.set_weather_visual(two);
        let def_two = render_bytes(&mut rd, &dev_d, 2);
        assert!(
            changed_pixels(&def_single, &def_two) > 100,
            "second rain layer must draw in the deferred Transparent pass"
        );
        assert_eq!(rd.rain_quads(), n + f);
        // Buffer capacity covers the two-layer total.
        assert!(r2.rain_gpu.vbs.len() == r2.views().len());
    }

    // --- bullet visual FX render core (tracers, muzzle flashes, impacts) ---

    /// Reads the colour target of view `vi` after `frames` frames.
    fn read_view_bytes(
        r: &mut Renderer,
        device: &Arc<dyn Device>,
        vi: usize,
        frames: u32,
    ) -> Vec<u8> {
        for _ in 0..frames {
            r.frame(None).expect("frame");
            device.poll(false);
        }
        device.poll(true);
        let td = device
            .read_texture(r.view_targets[vi].texture.texture())
            .expect("read view target");
        let data = match td.format {
            gwe_rhi::Format::Rgba16Float => {
                let (vw, vh) = (r.view_targets[vi].width, r.view_targets[vi].height);
                decode_f16_rgba_to_u8(&td.data, vw, vh)
            }
            _ => td.data,
        };
        assert!(!data.is_empty(), "empty readback of view {vi}");
        data
    }

    /// Decodes raw `Rgba16Float` texels (`w x h`, 8 bytes per pixel) into
    /// RGBA8 (`0..=255`, clamped) so tests can compare pixels uniformly.
    pub(super) fn decode_f16_rgba_to_u8(data: &[u8], w: u32, h: u32) -> Vec<u8> {
        fn half_to_f32(bits: u16) -> f32 {
            let sign = (bits >> 15) as u32;
            let exp = ((bits >> 10) & 0x1F) as i32;
            let frac = (bits & 0x3FF) as u32;
            let v = if exp == 0 {
                if frac == 0 {
                    0.0
                } else {
                    (frac as f32 / 1024.0) * 2f32.powi(-14)
                }
            } else if exp == 31 {
                if frac == 0 {
                    f32::INFINITY
                } else {
                    f32::NAN
                }
            } else {
                (1.0 + frac as f32 / 1024.0) * 2f32.powi(exp - 15)
            };
            if sign == 1 {
                -v
            } else {
                v
            }
        }
        let px = (w * h) as usize;
        let mut out = vec![0u8; px * 4];
        for i in 0..px {
            for c in 0..4 {
                let off = i * 8 + c * 2;
                if off + 1 >= data.len() {
                    continue;
                }
                let bits = u16::from_le_bytes([data[off], data[off + 1]]);
                let v = half_to_f32(bits);
                out[i * 4 + c] = if v.is_finite() {
                    (v.clamp(0.0, 1.0) * 255.0).round() as u8
                } else {
                    0
                };
            }
        }
        out
    }

    /// Renders `warm` frames and reads the Primary *scene* target
    /// (`view_targets[0]`) — the image the scene / transparent passes draw
    /// into. Unlike `primary_texture()` (the composited LDR output) the HDR
    /// scene target is not overlaid by the secondary-view insets, so bullet
    /// FX placed anywhere in the frame are visible in it. `Rgba16Float` HDR
    /// texels are decoded to RGBA8; the legacy target is RGBA8 already.
    fn render_scene_bytes(r: &mut Renderer, device: &Arc<dyn Device>, warm: u32) -> Vec<u8> {
        for _ in 0..warm {
            r.frame(None).expect("frame");
            device.poll(false);
        }
        device.poll(true);
        let (w, h) = r.primary_size();
        let td = device
            .read_texture(r.view_targets[0].texture.texture())
            .expect("read primary scene target");
        match td.format {
            gwe_rhi::Format::Rgba16Float => decode_f16_rgba_to_u8(&td.data, w, h),
            _ => td.data,
        }
    }

    /// World point `distance` metres from view `vi`'s camera along the ray
    /// that projects to pixel `(px, py)` of a `w x h` view target.
    fn world_at_pixel(
        r: &Renderer,
        vi: usize,
        w: u32,
        h: u32,
        px: f32,
        py: f32,
        distance: f32,
    ) -> [f32; 3] {
        let cam = r.views()[vi].camera;
        let vp = cam.view_proj(w as f32 / h.max(1) as f32);
        let inv = vp.inverse();
        let nx = 2.0 * px / w as f32 - 1.0;
        let ny = 1.0 - 2.0 * py / h as f32;
        let p = inv * glam::Vec4::new(nx, ny, 0.5, 1.0);
        let p = glam::Vec3::new(p.x / p.w, p.y / p.w, p.z / p.w);
        let dir = (p - cam.position).normalize();
        (cam.position + dir * distance).to_array()
    }

    /// Bounding box `(min_x, min_y, max_x, max_y, count)` of pixels that differ
    /// between two frames (any channel) plus the mean absolute diff.
    fn changed_bbox(a: &[u8], b: &[u8], w: u32) -> (usize, usize, usize, usize, usize, f64) {
        assert_eq!(a.len(), b.len());
        let (mut x0, mut y0, mut x1, mut y1, mut n) = (usize::MAX, usize::MAX, 0usize, 0usize, 0usize);
        let mut sum = 0.0f64;
        for (i, (pa, pb)) in a.chunks_exact(4).zip(b.chunks_exact(4)).enumerate() {
            let mut diff = 0i32;
            for c in 0..3 {
                diff += (pa[c] as i32 - pb[c] as i32).abs();
            }
            sum += diff as f64;
            if pa != pb {
                let (x, y) = (i % w as usize, i / w as usize);
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                n += 1;
            }
        }
        let mean = sum / ((a.len() / 4).max(1) * 3) as f64;
        if n == 0 {
            (0, 0, 0, 0, 0, mean)
        } else {
            (x0, y0, x1, y1, n, mean)
        }
    }

    #[test]
    fn bullet_fx_defaults_and_empty_pools_keep_the_frame_identical() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        assert_eq!(r.bullet_fx_quads(), 0, "no bullet FX by default");
        assert_eq!(
            r.bullet_fx_gpu.vbs.len(),
            r.views().len(),
            "one bullet FX VB per view"
        );
        assert_eq!(r.bullet_fx_gpu.uniforms.len(), r.views().len());
        assert_eq!(r.bullet_fx_gpu.view_quads.iter().sum::<u32>(), 0);
        // Explicit default settings (and a non-zero clock) change nothing.
        r.set_bullet_fx_settings(BulletFxSettings::default());
        r.set_time(3.25);
        assert_eq!(r.bullet_fx_settings(), BulletFxSettings::default());
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "default bullet FX settings must be a no-op"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws, "no extra draw calls");
        // Pushed then cleared pools are a no-op again.
        assert!(r.push_tracer(Tracer::new([3.6, 2.5, 0.0], [2.2, 2.5, 0.0])));
        assert!(r.push_muzzle_flash(MuzzleFlash::new([3.0, 2.6, 0.0], [-1.0, 0.0, 0.0])));
        assert!(r.push_bullet_impact(ImpactFx::new([2.6, 2.2, 0.3], [-1.0, 0.0, 0.0], [0.9, 0.8, 0.65])));
        assert_eq!(r.bullet_fx_counts(), (1, 1, 1));
        r.clear_bullet_fx();
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        assert_eq!(render_bytes(&mut r, &device, 2), base);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        // Disabled settings with live items also draw nothing.
        assert!(r.push_tracer(Tracer::new([3.6, 2.5, 0.0], [2.2, 2.5, 0.0])));
        r.advance_bullet_fx(0.02);
        r.set_bullet_fx_settings(BulletFxSettings {
            enabled: false,
            ..BulletFxSettings::default()
        });
        assert_eq!(
            render_bytes(&mut r, &device, 2),
            base,
            "disabled bullet FX must not draw even with live items"
        );
        assert_eq!(r.bullet_fx_quads(), 0);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        r.set_bullet_fx_settings(BulletFxSettings::default());
        r.clear_bullet_fx();
    }

    #[test]
    fn bullet_fx_tracer_draws_along_the_line_and_clears_to_baseline() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (w, h) = r.primary_size();
        // The Primary *scene* target (before the composite overlays the
        // secondary-view insets) shows the whole 128x72 frame.
        let base = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        // Horizontal segment across the Primary view: x = 2.8, y = 2.6,
        // z from -0.7 to +0.7 (perpendicular to the camera at (7, 2.2, 0)).
        let start = [2.8f32, 2.6, -0.7];
        let end = [2.8f32, 2.6, 0.7];
        let mut t = Tracer::new(start, end);
        t.speed = 200.0;
        t.width = 0.14;
        t.life = 0.08;
        assert!(r.push_tracer(t));
        assert_eq!(r.bullet_fx_counts(), (1, 0, 0));
        r.advance_bullet_fx(0.02); // travel 4 m -> full 1.4 m path visible
        let on = render_scene_bytes(&mut r, &device, 2);
        let (x0, y0, x1, y1, changed, mean) = changed_bbox(&base, &on, w);
        // Project the segment endpoints into the 128x72 Primary image and
        // check the changed pixels lie on / around that line.
        let view = &r.views()[0];
        let vp = view.camera.view_proj(w as f32 / h as f32);
        let project = |p: [f32; 3]| -> (f32, f32) {
            let c = vp * glam::Vec4::new(p[0], p[1], p[2], 1.0);
            let nx = c.x / c.w;
            let ny = c.y / c.w;
            ((nx * 0.5 + 0.5) * w as f32, (0.5 - ny * 0.5) * h as f32)
        };
        let pa = project(start);
        let pb = project(end);
        eprintln!(
            "bullet tracer: {changed} px changed, bbox ({x0},{y0})..({x1},{y1}), mean {mean:.3} LSB, projected line ({:.1},{:.1})..({:.1},{:.1})",
            pa.0, pa.1, pb.0, pb.1
        );
        assert!(changed > 0, "tracer must change pixels along the line");
        let bx0 = x0 as f32 >= pa.0.min(pb.0) - 4.0 && x1 as f32 <= pa.0.max(pb.0) + 4.0;
        let by0 = y0 as f32 >= pa.1.min(pb.1) - 5.0 && y1 as f32 <= pa.1.max(pb.1) + 5.0;
        assert!(
            bx0 && by0,
            "changed pixels ({x0},{y0})..({x1},{y1}) must follow the projected tracer line ({:.1},{:.1})..({:.1},{:.1})",
            pa.0, pa.1, pb.0, pb.1
        );
        // One extra additive draw call per active view (3 views on even frames).
        assert_eq!(r.bullet_fx_gpu.view_quads, vec![1, 1, 1]);
        assert_eq!(r.bullet_fx_quads(), 1);
        let on_draws = even_frame_draws(&mut r);
        eprintln!(
            "bullet tracer draw calls: baseline {base_draws}, with FX {on_draws} (+{})",
            on_draws - base_draws
        );
        assert_eq!(
            on_draws,
            base_draws + 3,
            "one bullet FX draw call per rendered view"
        );
        // Advancing past the lifetime expires the item and restores the
        // baseline frame bit-for-bit (0 diff).
        r.advance_bullet_fx(0.2);
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        let after = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(after, base, "expired tracer must return to the baseline frame");
        assert_eq!(even_frame_draws(&mut r), base_draws);
        // Clear drops live items mid-flight as well.
        assert!(r.push_tracer(t));
        r.advance_bullet_fx(0.02);
        let on2 = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&base, &on2) > 0);
        r.clear_bullet_fx();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        assert_eq!(r.bullet_fx_quads(), 0);
    }

    #[test]
    fn bullet_fx_axial_tracer_lights_the_projected_head() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (w, h) = r.primary_size();
        let base = render_scene_bytes(&mut r, &device, 2);
        let (x, y) = (w / 2, h / 2);
        let at = |distance| world_at_pixel(&r, 0, w, h, x as f32 + 0.5, y as f32 + 0.5, distance);
        let mut tracer = Tracer::new(at(0.5), at(4.0));
        tracer.speed = 50.0;
        assert!(r.push_tracer(tracer));
        r.advance_bullet_fx(0.02);
        let on = render_scene_bytes(&mut r, &device, 2);
        let pixel = ((y * w + x) * 4) as usize;
        assert!(
            (pixel..pixel + 3).any(|i| on[i] > base[i]),
            "head must illuminate the target pixel"
        );
        assert_eq!(r.bullet_fx_quads(), 1);
        let (_, _, _, _, count, _) = changed_bbox(&base, &on, w);
        assert!(count <= 16, "head must stay compact ({count} pixels)");
    }

    #[test]
    fn bullet_fx_tracer_is_occluded_by_scene_depth() {
        let _gpu = gpu_test_lock();
        // Hidden tracer behind the central pillar: from the Primary camera at
        // (7, 2.2, 0) the segment (-3, 1.2, -0.6)..(-3, 1.2, 0.6) passes
        // through the pillar (spans x/z +-0.6, y 0..3).
        {
            let Some((device, mut r)) = test_renderer() else {
                return;
            };
            let (w, _h) = r.primary_size();
            let base = render_scene_bytes(&mut r, &device, 2);
            let mut t = Tracer::new([-3.0, 1.2, -0.6], [-3.0, 1.2, 0.6]);
            t.speed = 350.0;
            t.width = 0.3;
            t.life = 0.2;
            t.color = [1.0, 0.9, 0.6];
            assert!(r.push_tracer(t));
            r.advance_bullet_fx(0.01);
            let on = render_scene_bytes(&mut r, &device, 2);
            assert_eq!(
                r.bullet_fx_gpu.view_quads[PRIMARY_VIEW_INDEX],
                1,
                "hidden tracer is still built for the primary view"
            );
            let (_, _, _, _, changed, mean) = changed_bbox(&base, &on, w);
            eprintln!(
                "bullet tracer behind pillar: {changed} px changed, mean {mean:.4} LSB (must be 0)"
            );
            assert_eq!(
                changed, 0,
                "depth test must hide the occluded tracer segment"
            );
            assert_eq!(on, base);
        }
        // Control: the same kind of tracer in front of the geometry is visible,
        // proving the depth test (not a missing draw) is what hides it.
        {
            let Some((device, mut r)) = test_renderer() else {
                return;
            };
            let base = render_scene_bytes(&mut r, &device, 2);
            let mut t = Tracer::new([2.8, 2.6, -0.7], [2.8, 2.6, 0.7]);
            t.speed = 400.0;
            t.width = 0.2;
            t.life = 0.2;
            t.color = [1.0, 0.9, 0.6];
            assert!(r.push_tracer(t));
            r.advance_bullet_fx(0.01);
            let on = render_scene_bytes(&mut r, &device, 2);
            let changed = changed_pixels(&base, &on);
            eprintln!("bullet tracer in front of pillar: {changed} px changed");
            assert!(
                changed > 0,
                "control tracer in front of the scene must be visible"
            );
        }
    }

    #[test]
    fn bullet_fx_flash_has_a_short_hot_core_and_a_stable_seeded_outline() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_scene_bytes(&mut r, &device, 2);
        let draws = r.count_view_draw_calls(0);
        let (w, h) = r.primary_size();
        let center = world_at_pixel(&r, 0, w, h, w as f32 * 0.5, h as f32 * 0.5, 1.0);
        let mut flash = MuzzleFlash::new(center, [0.0; 3]);
        // Isolate the broadband core in blue and the tinted halo in red.
        flash.color = [1.0, 0.0, 0.0];
        flash.seed = 0x0001_4000;
        assert!(r.push_muzzle_flash(flash));
        let hot = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.bullet_fx_quads(), 1);
        assert_eq!(r.count_view_draw_calls(0), draws + 1);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), hot, "paused flare must not flicker");
        let brighter = |img: &[u8], channel: usize| {
            img.chunks_exact(4).zip(base.chunks_exact(4))
                .filter(|(p, b)| p[channel] > b[channel])
                .count()
        };
        assert!(brighter(&hot, 2) > 5);
        r.advance_bullet_fx(flash.life * 0.5);
        let warm = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(brighter(&warm, 2), 0, "core must already be gone");
        assert!(brighter(&warm, 0) > 5, "halo must outlive the core");

        r.clear_bullet_fx();
        flash.seed = 0xffff_4000; // same roll, different jet lengths
        assert!(r.push_muzzle_flash(flash));
        let other = render_scene_bytes(&mut r, &device, 2);
        // Compare the footprint, so merely changing brightness cannot pass.
        let outline = hot.chunks_exact(4).zip(other.chunks_exact(4)).zip(base.chunks_exact(4))
            .filter(|((a, b), bg)| (a[2] > bg[2]) != (b[2] > bg[2]))
            .count();
        assert!(outline > 3, "shot seed must change the hot silhouette");
    }

    #[test]
    fn bullet_fx_flash_and_impact_show_then_expire() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let w = r.primary_size().0;
        let base = render_scene_bytes(&mut r, &device, 2);
        // Muzzle flash: one additive billboard, fades fast.
        let mut f = MuzzleFlash::new([3.0, 2.6, 0.0], [-1.0, 0.0, 0.0]);
        f.size = 0.8;
        f.life = 0.06;
        assert!(r.push_muzzle_flash(f));
        assert_eq!(r.bullet_fx_counts(), (0, 1, 0));
        let flash_img = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.bullet_fx_quads(), 1);
        let (fx0, fy0, fx1, fy1, flash_px, flash_mean) = changed_bbox(&base, &flash_img, w);
        eprintln!("bullet muzzle flash: {flash_px} px changed, bbox ({fx0},{fy0})..({fx1},{fy1}), mean {flash_mean:.3} LSB");
        assert!(flash_px > 20, "muzzle flash must be visible ({flash_px} px)");
        r.advance_bullet_fx(0.1);
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        let smoke_img = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.bullet_fx_quads(), 1);
        assert_eq!(r.bullet_fx_gpu.dust_quads[0], 1);
        assert!(changed_pixels(&base, &smoke_img) > 0, "muzzle smoke must be visible");
        r.advance_bullet_fx(0.2);
        assert_eq!(
            render_scene_bytes(&mut r, &device, 2),
            base,
            "expired muzzle smoke restores the baseline"
        );
        // Impact dust puff.
        let mut d = ImpactFx::new([2.6, 2.2, 0.3], [-1.0, 0.0, 0.0], [0.9, 0.8, 0.65]);
        d.size = 0.6;
        d.life = 0.15;
        assert!(r.push_bullet_impact(d));
        assert_eq!(r.bullet_fx_counts(), (0, 0, 1));
        let dust_img = render_scene_bytes(&mut r, &device, 2);
        let (_, _, _, _, dust_px, dust_mean) = changed_bbox(&base, &dust_img, w);
        eprintln!("bullet impact dust: {dust_px} px changed, mean {dust_mean:.3} LSB");
        assert!(dust_px > 10, "dust impact must be visible ({dust_px} px)");
        r.advance_bullet_fx(0.2);
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        // Impact sparks variant: visible and visibly different from dust.
        let mut s = d;
        s.kind = crate::bullet_fx::ImpactKind::Sparks;
        assert!(r.push_bullet_impact(s));
        let sparks_img = render_scene_bytes(&mut r, &device, 2);
        let (_, _, _, _, sparks_px, sparks_mean) = changed_bbox(&base, &sparks_img, w);
        eprintln!("bullet impact sparks: {sparks_px} px changed, mean {sparks_mean:.3} LSB");
        assert!(sparks_px > 5, "sparks impact must be visible ({sparks_px} px)");
        assert!(
            changed_pixels(&dust_img, &sparks_img) > 0,
            "dust and sparks variants must render differently"
        );
        r.advance_bullet_fx(0.2);
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
    }

    #[test]
    fn bullet_fx_static_mark_rejects_an_intersecting_receiver() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        let center = Vec3::new(-2.0, 1.0, 0.0);
        r.views_mut()[0].camera = crate::Camera::look_at(center + Vec3::Z * 0.5, center, 55.0);
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            let base = render_scene_bytes(&mut r, &device, 2);
            for normal in [Vec3::Z, (Vec3::Z + Vec3::X).normalize()] {
                // Both planes cut the receiver at the hit point. Only the
                // coplanar one should leave a mark after the dust dissipates.
                let mut hit = ImpactFx::new(center.to_array(), normal.to_array(), [0.0; 3]);
                hit.mark = Some(crate::bullet_fx::MarkMaterial::Masonry);
                assert!(r.push_bullet_impact(hit));
                for _ in 0..60 {
                    r.advance_bullet_fx(0.05);
                }
                let marked = render_scene_bytes(&mut r, &device, 2);
                assert_eq!(marked != base, normal == Vec3::Z, "{normal:?}, deferred={deferred}");
                r.clear_bullet_fx();
            }
        }
    }

    #[test]
    fn bullet_fx_glass_survives_without_receiver_depth_but_not_behind_wall() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.views_mut()[0].camera = crate::Camera::look_at(
            Vec3::new(4.0, 1.2, 0.0),
            Vec3::new(0.0, 1.2, 0.0),
            55.0,
        );
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            let base = render_scene_bytes(&mut r, &device, 2);
            for x in [-3.0, 3.0] {
                let mut hit = ImpactFx::new([x, 1.2, 0.0], [1.0, 0.0, 0.0], [0.0; 3]);
                hit.mark = Some(crate::bullet_fx::MarkMaterial::Glass);
                assert!(r.push_bullet_impact(hit));
                for _ in 0..60 {
                    r.advance_bullet_fx(0.05);
                }
                let marked = render_scene_bytes(&mut r, &device, 2);
                assert_eq!(marked != base, x > 0.0, "glass x={x}, deferred={deferred}");
                r.clear_bullet_fx();
            }
        }
    }

    #[test]
    fn bullet_fx_dust_absorbs_light_and_respects_scene_depth() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_scene_bytes(&mut r, &device, 2);
        let draws = r.count_view_draw_calls(0);
        let mut dust = ImpactFx::new([-3.0, 1.2, 0.0], [1.0, 0.0, 0.0], [0.0; 3]);
        dust.size = 0.85;
        assert!(r.push_bullet_impact(dust));
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base, "pillar hides dust");
        assert_eq!(r.count_view_draw_calls(0), draws + 1);
        r.clear_bullet_fx();

        assert!(r.push_muzzle_flash(MuzzleFlash::new(dust.pos, [1.0, 0.0, 0.0])));
        r.advance_bullet_fx(0.10);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base, "pillar hides muzzle smoke");
        assert_eq!(r.bullet_fx_gpu.dust_quads[0], 1);
        r.clear_bullet_fx();

        // A black puff can only darken a bright flash through alpha blending.
        dust.pos = [3.0, 2.6, 0.0];
        let mut flash = MuzzleFlash::new(dust.pos, [-1.0, 0.0, 0.0]);
        flash.size = 0.8;
        assert!(r.push_muzzle_flash(flash));
        let bright = render_scene_bytes(&mut r, &device, 2);
        assert!(r.push_bullet_impact(dust));
        let dim = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.count_view_draw_calls(0), draws + 2);
        let darker = bright.chunks_exact(4).zip(dim.chunks_exact(4))
            .filter(|(a, b)| a[0] > b[0])
            .count();
        assert!(darker > 5, "dust must attenuate the flash ({darker} pixels)");
        r.advance_bullet_fx(0.5);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        assert_eq!(r.count_view_draw_calls(0), draws);
    }

    #[test]
    fn bullet_fx_dust_softens_against_the_pillar_in_both_paths() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        // Look straight at the pillar face so every sample has the same gap.
        r.views[0].camera.target.y = 2.2;
        for deferred in [false, true] {
            r.set_deferred(deferred).expect("render path");
            let base = render_scene_bytes(&mut r, &device, 2);
            let mut delta = |gap: f32| {
                // Initial dust centre is displaced by 12% of the size.
                let mut dust = ImpactFx::new(
                    [0.6 + gap - 0.12, 2.2, 0.0], [1.0, 0.0, 0.0], [4.0, 0.0, 0.0],
                );
                dust.size = 1.0;
                assert!(r.push_bullet_impact(dust));
                let frame = render_scene_bytes(&mut r, &device, 2);
                r.clear_bullet_fx();
                frame.iter().zip(&base).map(|(a, b)| a.abs_diff(*b) as u64).sum::<u64>()
            };
            let hidden = delta(-0.02);
            let partial = delta(0.02);
            let full = delta(0.08);
            assert_eq!(hidden, 0);
            assert!(full > 0 && partial * 4 > full && partial * 4 < full * 3,
                "deferred={deferred}, partial={partial}, full={full}");
        }
    }

    #[test]
    fn bullet_fx_forward_and_deferred_draw_the_same() {
        let _gpu = gpu_test_lock();
        let push_effects = |r: &mut Renderer| {
            let mut t = Tracer::new([2.8, 2.6, -0.7], [2.8, 2.6, 0.7]);
            t.speed = 200.0;
            t.width = 0.14;
            t.life = 0.2;
            assert!(r.push_tracer(t));
            let mut f = MuzzleFlash::new([3.0, 2.6, 0.0], [-1.0, 0.0, 0.0]);
            f.size = 0.6;
            f.life = 0.2;
            assert!(r.push_muzzle_flash(f));
            let mut i = ImpactFx::new([2.6, 2.2, 0.3], [-1.0, 0.0, 0.0], [0.9, 0.8, 0.65]);
            i.size = 0.5;
            i.life = 0.2;
            assert!(r.push_bullet_impact(i));
            r.advance_bullet_fx(0.02);
        };
        let Some((dev_f, mut fwd)) = test_renderer() else {
            return;
        };
        let fbase = render_scene_bytes(&mut fwd, &dev_f, 2);
        push_effects(&mut fwd);
        assert_eq!(fwd.bullet_fx_counts(), (1, 1, 1));
        let fon = render_scene_bytes(&mut fwd, &dev_f, 2);
        let f_changed = changed_pixels(&fbase, &fon);
        assert!(f_changed > 0, "forward path must draw the bullet FX");
        let Some((dev_d, mut def)) = test_renderer() else {
            return;
        };
        def.set_deferred(true).expect("deferred");
        let dbase = render_scene_bytes(&mut def, &dev_d, 2);
        push_effects(&mut def);
        let don = render_scene_bytes(&mut def, &dev_d, 2);
        let d_changed = changed_pixels(&dbase, &don);
        assert!(
            d_changed > 0,
            "deferred Transparent pass must draw the bullet FX"
        );
        let (mean, gt2, gt4, gt8) = image_diff(&fon, &don);
        eprintln!(
            "bullet FX forward/deferred: changed fwd {f_changed} px, def {d_changed} px; parity mean {mean:.3} LSB, >2 {gt2:.2}%, >4 {gt4:.2}%, >8 {gt8:.2}%"
        );
        assert!(
            mean < 3.0,
            "deferred bullet FX must match forward (mean {mean:.3} LSB)"
        );
        assert!(gt8 < 2.0, "at most 2% of pixels may differ by >8 LSB ({gt8:.3}%)");
    }

    #[test]
    fn laser_dot_off_is_zero_cost_and_frame_identical() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        assert_eq!(r.laser_dot(), None, "laser dot is off by default");
        assert_eq!(r.laser_dot_quads(), 0, "no laser dot quads by default");
        assert_eq!(r.laser_dot_gpu.quads, 0);
        assert_eq!(r.laser_dot_gpu.staging.capacity(), 0, "nothing staged while off");
        // Explicit None is a no-op: identical frame and draw calls.
        r.set_laser_dot(None);
        assert_eq!(r.laser_dot(), None);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        // Invalid dots sanitize to off without panicking.
        r.set_laser_dot(Some(LaserDot::new([f32::NAN, 0.0, 0.0])));
        assert_eq!(r.laser_dot(), None);
        let mut zero = LaserDot::new([2.8, 2.6, 0.0]);
        zero.intensity = 0.0;
        r.set_laser_dot(Some(zero));
        assert_eq!(r.laser_dot(), None);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        // Set then clear returns to the baseline bit-for-bit (0 diff).
        r.set_laser_dot(Some(LaserDot::new([2.8, 2.6, 0.0])));
        let _ = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.laser_dot_quads(), 1);
        r.clear_laser_dot();
        assert_eq!(r.laser_dot(), None);
        let after = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(after, base, "clearing the laser dot must restore the baseline frame");
        assert_eq!(r.laser_dot_quads(), 0);
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }

    #[test]
    fn laser_dot_draws_radial_glow_in_primary_only_and_clears() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let (w, h) = r.primary_size();
        let base = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        // Secondary view targets baseline (2 consecutive frames cover the
        // even-frame RearView and the every-frame ScopeLens).
        let _ = render_scene_bytes(&mut r, &device, 2);
        device.poll(true);
        let scope_base = device
            .read_texture(r.view_targets[1].texture.texture())
            .expect("read scope")
            .data;
        let rear_base = device
            .read_texture(r.view_targets[2].texture.texture())
            .expect("read rear")
            .data;
        let (dc0, dc1, dc2) = (
            r.count_view_draw_calls(0),
            r.count_view_draw_calls(1),
            r.count_view_draw_calls(2),
        );
        let mut dot = LaserDot::new([2.8, 2.6, 0.0]);
        dot.radius_m = 1.0;
        dot.intensity = 6.0;
        r.set_laser_dot(Some(dot));
        assert_eq!(r.laser_dot(), Some(dot), "valid dot kept verbatim");
        let on = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(r.laser_dot_quads(), 1);
        assert_eq!(r.laser_dot_gpu.quads, 1);
        let (x0, y0, x1, y1, changed, mean) = changed_bbox(&base, &on, w);
        // Project the world hit into the 128x72 Primary image.
        let view = &r.views()[0];
        let vp = view.camera.view_proj(w as f32 / h as f32);
        let c = vp * glam::Vec4::new(dot.position[0], dot.position[1], dot.position[2], 1.0);
        let cx = (c.x / c.w * 0.5 + 0.5) * w as f32;
        let cy = (0.5 - c.y / c.w * 0.5) * h as f32;
        eprintln!(
            "laser dot: {changed} px changed, bbox ({x0},{y0})..({x1},{y1}), mean {mean:.3} LSB, projected centre ({cx:.1},{cy:.1})"
        );
        assert!(changed > 20, "laser dot must change pixels ({changed})");
        assert!(
            x0 as f32 >= cx - 25.0 && x1 as f32 <= cx + 25.0,
            "changed pixels must stay around the projected hit x {cx:.1}: ({x0}..{x1})"
        );
        assert!(
            y0 as f32 >= cy - 25.0 && y1 as f32 <= cy + 25.0,
            "changed pixels must stay around the projected hit y {cy:.1}: ({y0}..{y1})"
        );
        // Radial profile: compact bright core + soft halo.
        let sample = |img: &[u8], px: usize, py: usize| -> f64 {
            let i = (py * w as usize + px) * 4;
            img[i] as f64 + img[i + 1] as f64 + img[i + 2] as f64
        };
        let (mut core, mut core_n, mut halo, mut halo_n) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for py in 0..h as usize {
            for px in 0..w as usize {
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let rr = (dx * dx + dy * dy).sqrt();
                let d = (sample(&on, px, py) - sample(&base, px, py)).max(0.0);
                if rr <= 3.0 {
                    core += d;
                    core_n += 1.0;
                } else if (8.0..=12.0).contains(&rr) {
                    halo += d;
                    halo_n += 1.0;
                }
            }
        }
        let (core_mean, halo_mean) = (core / core_n.max(1.0), halo / halo_n.max(1.0));
        eprintln!(
            "laser dot radial: core {core_mean:.2} LSB/px, halo {halo_mean:.2} LSB/px"
        );
        assert!(
            core_mean > halo_mean * 2.0,
            "compact bright core must dominate the halo ({core_mean:.2} vs {halo_mean:.2})"
        );
        assert!(halo_mean > 0.0, "the soft halo must be visible");
        // Draw calls: exactly +1 in Primary, unchanged in ScopeLens / RearView.
        assert_eq!(r.count_view_draw_calls(0), dc0 + 1, "Primary +1 draw call");
        assert_eq!(r.count_view_draw_calls(1), dc1, "ScopeLens draw calls unchanged");
        assert_eq!(r.count_view_draw_calls(2), dc2, "RearView draw calls unchanged");
        let on_draws = even_frame_draws(&mut r);
        eprintln!(
            "laser dot draw calls: baseline {base_draws}, with dot {on_draws} (+{})",
            on_draws - base_draws
        );
        assert_eq!(on_draws, base_draws + 1, "one extra draw call, Primary only");
        // Secondary view targets are byte-identical (dot drawn only in Primary).
        device.poll(true);
        let scope_on = device
            .read_texture(r.view_targets[1].texture.texture())
            .expect("read scope")
            .data;
        let rear_on = device
            .read_texture(r.view_targets[2].texture.texture())
            .expect("read rear")
            .data;
        assert_eq!(scope_on, scope_base, "ScopeLens must not draw the laser dot");
        assert_eq!(rear_on, rear_base, "RearView must not draw the laser dot");
        // Clear restores the baseline frame and draw calls.
        r.clear_laser_dot();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
        assert_eq!(r.laser_dot_quads(), 0);
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }

    #[test]
    fn laser_dot_is_occluded_by_scene_depth() {
        let _gpu = gpu_test_lock();
        // Hidden dot behind the central pillar: from the Primary camera at
        // (7, 2.2, 0) the world hit (-3, 1.2, 0) lies behind the pillar
        // (spans x/z +-0.6, y 0..3).
        {
            let Some((device, mut r)) = test_renderer() else {
                return;
            };
            let (w, _h) = r.primary_size();
            let base = render_scene_bytes(&mut r, &device, 2);
            let mut dot = LaserDot::new([-3.0, 1.2, 0.0]);
            dot.radius_m = 0.4;
            dot.intensity = 8.0;
            r.set_laser_dot(Some(dot));
            let on = render_scene_bytes(&mut r, &device, 2);
            assert_eq!(r.laser_dot_quads(), 1, "hidden dot is still built");
            let (_, _, _, _, changed, mean) = changed_bbox(&base, &on, w);
            eprintln!(
                "laser dot behind pillar: {changed} px changed, mean {mean:.4} LSB (must be 0)"
            );
            assert_eq!(changed, 0, "depth test must hide the occluded laser dot");
            assert_eq!(on, base);
        }
        // Control: a dot in front of the scene geometry (between the camera
        // and the pillar) is visible, proving the depth test hides the one above.
        {
            let Some((device, mut r)) = test_renderer() else {
                return;
            };
            let base = render_scene_bytes(&mut r, &device, 2);
            let mut dot = LaserDot::new([2.8, 2.6, 0.0]);
            dot.radius_m = 0.5;
            dot.intensity = 8.0;
            r.set_laser_dot(Some(dot));
            let on = render_scene_bytes(&mut r, &device, 2);
            let changed = changed_pixels(&base, &on);
            eprintln!("laser dot in front of the pillar: {changed} px changed");
            assert!(
                changed > 20,
                "control dot in front of the scene must be visible ({changed} px)"
            );
        }
    }

    #[test]
    fn laser_dot_color_intensity_and_pixel_clamp_change_the_glow() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_scene_bytes(&mut r, &device, 2);
        let mut red = LaserDot::new([2.8, 2.6, 0.0]);
        red.radius_m = 1.5;
        red.color = [1.0, 0.05, 0.05];
        red.intensity = 1.5;
        r.set_laser_dot(Some(red));
        let red_img = render_scene_bytes(&mut r, &device, 2);
        let mut green = red;
        green.color = [0.05, 1.0, 0.05];
        r.set_laser_dot(Some(green));
        let green_img = render_scene_bytes(&mut r, &device, 2);
        let sum_delta = |img: &[u8], ch: usize| -> f64 {
            img.chunks_exact(4)
                .zip(base.chunks_exact(4))
                .map(|(a, b)| (a[ch] as f64 - b[ch] as f64).max(0.0))
                .sum()
        };
        let (rr, rg) = (sum_delta(&red_img, 0), sum_delta(&red_img, 1));
        let (gr, gg) = (sum_delta(&green_img, 0), sum_delta(&green_img, 1));
        eprintln!(
            "laser dot colour: red R+{rr:.0} G+{rg:.0}; green R+{gr:.0} G+{gg:.0}"
        );
        assert!(rr > rg * 1.2, "red dot must add more red than green ({rr:.0} vs {rg:.0})");
        assert!(gg > gr * 1.2, "green dot must add more green than red ({gg:.0} vs {gr:.0})");
        assert!(changed_pixels(&red_img, &green_img) > 10, "colour must change the pixels");
        // Intensity scales the contribution.
        let mut dim = red;
        dim.intensity = 0.5;
        r.set_laser_dot(Some(dim));
        let dim_img = render_scene_bytes(&mut r, &device, 2);
        let mut bright = red;
        bright.intensity = 2.0;
        r.set_laser_dot(Some(bright));
        let bright_img = render_scene_bytes(&mut r, &device, 2);
        let energy = |img: &[u8]| -> f64 {
            img.chunks_exact(4)
                .zip(base.chunks_exact(4))
                .map(|(a, b)| {
                    (a[0] as f64 - b[0] as f64)
                        + (a[1] as f64 - b[1] as f64)
                        + (a[2] as f64 - b[2] as f64)
                })
                .sum()
        };
        let (e_dim, e_bright) = (energy(&dim_img), energy(&bright_img));
        eprintln!("laser dot intensity: energy 0.5 -> {e_dim:.0}, 2.0 -> {e_bright:.0}");
        assert!(
            e_bright > e_dim * 1.5,
            "higher intensity must add more light ({e_bright:.0} vs {e_dim:.0})"
        );
        // min_px keeps a tiny far dot visible.
        let mut tiny = LaserDot::new([2.8, 2.6, 0.0]);
        tiny.radius_m = 0.001;
        tiny.min_px = 8.0;
        tiny.max_px = 8.0;
        r.set_laser_dot(Some(tiny));
        let tiny_img = render_scene_bytes(&mut r, &device, 2);
        let tiny_px = changed_pixels(&base, &tiny_img);
        eprintln!("laser dot min_px 8: {tiny_px} px changed");
        assert!(tiny_px >= 8, "min_px must keep the dot visible ({tiny_px} px)");
        // max_px caps a huge near dot.
        let mut huge = LaserDot::new([2.8, 2.6, 0.0]);
        huge.radius_m = 5.0;
        huge.min_px = 3.0;
        huge.max_px = 12.0;
        huge.intensity = 1.0;
        r.set_laser_dot(Some(huge));
        let huge_img = render_scene_bytes(&mut r, &device, 2);
        let huge_px = changed_pixels(&base, &huge_img);
        eprintln!("laser dot max_px 12: {huge_px} px changed");
        assert!(huge_px < 500, "max_px must cap the close dot ({huge_px} px)");
        // Clear restores the baseline frame.
        r.clear_laser_dot();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
    }

    #[test]
    fn laser_dot_forward_and_deferred_draw_the_same() {
        let _gpu = gpu_test_lock();
        let dot = || {
            let mut d = LaserDot::new([2.8, 2.6, 0.0]);
            d.radius_m = 1.0;
            d.intensity = 5.0;
            d
        };
        let Some((dev_f, mut fwd)) = test_renderer() else {
            return;
        };
        let fbase = render_scene_bytes(&mut fwd, &dev_f, 2);
        fwd.set_laser_dot(Some(dot()));
        let fon = render_scene_bytes(&mut fwd, &dev_f, 2);
        let f_changed = changed_pixels(&fbase, &fon);
        assert!(f_changed > 0, "forward path must draw the laser dot");
        let Some((dev_d, mut def)) = test_renderer() else {
            return;
        };
        def.set_deferred(true).expect("deferred");
        let dbase = render_scene_bytes(&mut def, &dev_d, 2);
        def.set_laser_dot(Some(dot()));
        let don = render_scene_bytes(&mut def, &dev_d, 2);
        let d_changed = changed_pixels(&dbase, &don);
        assert!(d_changed > 0, "deferred Transparent pass must draw the laser dot");
        let (mean, gt2, gt4, gt8) = image_diff(&fon, &don);
        eprintln!(
            "laser dot forward/deferred: changed fwd {f_changed} px, def {d_changed} px; parity mean {mean:.3} LSB, >2 {gt2:.2}%, >4 {gt4:.2}%, >8 {gt8:.2}%"
        );
        assert!(mean < 3.0, "deferred laser dot must match forward (mean {mean:.3} LSB)");
        assert!(gt8 < 2.0, "at most 2% of pixels may differ by >8 LSB ({gt8:.3}%)");
    }

    #[test]
    fn bullet_fx_legacy_ldr_draws_and_expires_to_baseline() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer_mode(false) else {
            return;
        };
        assert!(!r.hdr);
        let (w, h) = r.primary_size();
        let base = render_scene_bytes(&mut r, &device, 2);
        // Legacy composites the secondary-view insets straight into the
        // Primary target; the top-left 28x28 px corner stays free of them, so
        // place the FX there (pixel (14, 14) at 2.2 m from the camera).
        let center = world_at_pixel(&r, 0, w, h, 14.0, 14.0, 2.2);
        let a = world_at_pixel(&r, 0, w, h, 7.0, 14.0, 2.2);
        let b = world_at_pixel(&r, 0, w, h, 21.0, 14.0, 2.2);
        let cam = r.views()[0].camera;
        let dir = (cam.target - cam.position).normalize().to_array();
        let mut t = Tracer::new(a, b);
        t.speed = 200.0;
        t.width = 0.1;
        t.life = 0.1;
        assert!(r.push_tracer(t));
        let mut f = MuzzleFlash::new(center, dir);
        f.size = 0.35;
        f.life = 0.1;
        assert!(r.push_muzzle_flash(f));
        r.advance_bullet_fx(0.02);
        let on = render_scene_bytes(&mut r, &device, 2);
        let (x0, y0, x1, y1, changed, mean) = changed_bbox(&base, &on, w);
        eprintln!(
            "bullet FX legacy LDR: {changed} px changed, bbox ({x0},{y0})..({x1},{y1}), mean {mean:.3} LSB"
        );
        assert!(changed > 0, "legacy LDR path must draw the bullet FX");
        assert!(
            x1 <= 28 && y1 <= 28,
            "corner FX must stay inside the inset-free corner ({x0},{y0})..({x1},{y1})"
        );
        r.advance_bullet_fx(0.4); // includes the smoke phase
        assert_eq!(r.bullet_fx_counts(), (0, 0, 0));
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base);
    }


    fn test_optic_mask() -> WorldTexture {
        let mut data = Vec::new();
        for y in 0..128 {
            for x in 0..128 {
                let px = (x as f32 - 63.5) / 30.;
                let py = (y as f32 - 63.5) / 48.;
                let a = if px * px + py * py < 1. { 0 } else { 255 };
                data.extend_from_slice(&[255, 0, 0, a]);
            }
        }
        WorldTexture::rgba8(128, 128, data)
    }

    #[test]
    fn optic_scale_separates_the_lens_from_clear_padding_but_rejects_a_broken_rim() {
        let mut mask = test_optic_mask();
        let scale = optic_scale(&mask).unwrap();
        for y in 0..128 {
            for x in 0..128 {
                if !(4..124).contains(&x) || !(4..124).contains(&y) {
                    std::sync::Arc::make_mut(&mut mask.data)[(y * 128 + x) * 4 + 3] = 0;
                }
            }
        }
        assert_eq!(optic_scale(&mask), Some(scale));
        for x in 0..65 {
            std::sync::Arc::make_mut(&mut mask.data)[(64 * 128 + x) * 4 + 3] = 0;
        }
        assert_eq!(optic_scale(&mask), None);
    }

    #[test]
    fn optic_scale_rejects_an_opaque_or_unbounded_mask() {
        let mut mask = test_optic_mask();
        let scale = optic_scale(&mask).unwrap();
        assert!((scale[0] / scale[1] - 30. / 48.).abs() < 0.01);
        for alpha in [0, 255] {
            std::sync::Arc::make_mut(&mut mask.data).fill(alpha);
            assert!(optic_scale(&mask).is_none());
        }
        std::sync::Arc::make_mut(&mut mask.data).truncate(3);
        assert!(optic_scale(&mask).is_none());
    }

    #[test]
    fn optic_composite_keeps_a_round_window_and_restores_the_original_frame() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        for (hdr, width, height) in [(true, 224, 96), (false, 128, 96)] {
            let mut r = Renderer::new_primary(
                device.clone(),
                RendererConfig { width, height, surface_format: None, hdr },
            ).unwrap();
            assert!(!r.show_optic(true));
            let original = render_bytes(&mut r, &device, 2);
            let base_mb = r.tracked_memory_mb().0;
            r.set_optic_mask(&test_optic_mask()).unwrap();
            assert_eq!(r.tracked_memory_mb().0, base_mb + 0.0625);
            assert!(r.show_optic(true));
            let masked = render_bytes(&mut r, &device, 2);
            let unchanged = |x: u32, y: u32| {
                let i = ((y * width + x) * 4) as usize;
                original[i..i+3] == masked[i..i+3]
            };
            assert!(unchanged(width / 2, height / 2));
            // Measure along both axes through the same screen centre.
            let radius = |x_step, y_step| (0..height / 2)
                .find(|&d| !unchanged(width / 2 + x_step * d, height / 2 + y_step * d))
                .expect("lens rim");
            let (rx, ry) = (radius(1, 0), radius(0, 1));
            assert!(rx.abs_diff(ry) <= 1 && (37..=40).contains(&rx), "{rx} x {ry}");
            assert_eq!(r.views().len(), 1);
            assert!(!r.show_optic(false));
            assert!(original == render_bytes(&mut r, &device, 2));
            r.clear_hud_skinned(HudLayer::Weapon);
            assert!(!r.show_optic(true));
            assert_eq!(r.tracked_memory_mb().0, base_mb);
        }
    }

    #[test]
    fn optic_materials_only_write_inside_the_visible_mesh_and_switch_with_ads() {
        use crate::Camera;
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let verts = [
            [-0.25, -0.25, -1.0, 0.0, 1.0],
            [0.25, -0.25, -1.0, 1.0, 1.0],
            [0.25, 0.25, -1.0, 1.0, 0.0],
            [-0.25, 0.25, -1.0, 0.0, 0.0],
        ];
        let indices = [0, 1, 2, 0, 2, 3];
        let surface = (&verts[..], &indices[..]);
        let mark = WorldTexture::rgba8(1, 1, vec![255, 0, 0, 255]);
        for hdr in [false, true] {
            let mut r = Renderer::new_optics(device.clone(), RendererConfig {
                width: 128, height: 96, surface_format: None, hdr,
            }).unwrap();
            let pos = Vec3::Y * 20.0;
            r.views_mut()[0].camera = Camera::look_at(pos, pos - Vec3::Z, 90.0);
            let base = render_bytes(&mut r, &device, 2);
            let glass = WorldTexture::rgba8(1, 1, vec![0, 255, 0, 255]);
            r.set_scope_materials(surface, surface, Mat4::IDENTITY, &mark, &glass).unwrap();
            r.set_lens_pose(Some(Mat4::from_translation(pos)));
            r.set_optic_views(true, false);
            let ads = render_bytes(&mut r, &device, 1);
            let center = 4 * (128 * 48 + 64);
            assert!(ads[center] > 128 && ads[center + 1] < 16 && ads[center + 2] < 16);
            r.set_optic_views(false, true);
            let rear = render_bytes(&mut r, &device, 1);
            assert_ne!(&ads[center..center + 3], &rear[center..center + 3]);
            assert!(rear[center + 1] > rear[center], "rear glass must use its own material");
            for i in 0..(128 * 96) {
                if !(52..76).contains(&(i % 128)) || !(36..60).contains(&(i / 128)) {
                    for image in [&ads, &rear] {
                        assert_eq!(&image[i * 4..i * 4 + 4], &base[i * 4..i * 4 + 4]);
                    }
                }
            }
            for _ in 0..3 {
                assert!(!r.view_active(2));
                assert_eq!(render_bytes(&mut r, &device, 1), rear);
            }
            assert!(r.view_active(2));
            render_bytes(&mut r, &device, 1);
            assert!(!r.view_active(2));
            r.views_mut()[2].camera.position.x += 0.2;
            assert!(r.view_active(2));
            render_bytes(&mut r, &device, 1);
            assert!(!r.view_active(2));
            r.set_optic_views(true, false);
            r.set_optic_views(false, true);
            assert!(r.view_active(2));
            r.clear_hud_skinned_instance(HudLayer::Weapon);
            assert_eq!(render_bytes(&mut r, &device, 1), base);
        }
    }

    #[test]
    fn multi_view_shadow_sharing_requires_coverage_and_current_primary() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new(device, RendererConfig {
            width: 96, height: 128, surface_format: None, hdr: true,
        }).unwrap();
        r.set_shadows(ShadowSettings {
            enabled: true, resolution: 256, cascades: 2, ..ShadowSettings::default()
        });
        r.views_mut()[2].frame_interval = 1;
        let primary = r.views()[0].camera;
        r.views_mut()[1].camera = crate::Camera { fov_y_deg: 56.0, ..primary };
        assert!(!r.uses_primary_shadows(1), "lens wider horizontally");
        r.views_mut()[1].camera.fov_y_deg = 28.0;
        r.views_mut()[1].layer_mask = 1;
        assert!(!r.uses_primary_shadows(1));
        r.views_mut()[1].layer_mask = r.views()[0].layer_mask;
        assert!(r.uses_primary_shadows(1));
        assert!(!r.uses_primary_shadows(2));
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            for (enabled, passes) in [(true, 4), (false, 6), (true, 4)] {
                let flags = if enabled { DEFAULT_VISUAL_FLAGS }
                    else { DEFAULT_VISUAL_FLAGS & !VISUAL_SHADOW_SHARE };
                r.set_visual_options(flags, 0);
                r.frame(None).unwrap();
                assert_eq!(r.shadow_frame_stat().passes, passes);
            }
            r.views_mut()[1].camera.position.z += 0.25;
            r.frame(None).unwrap();
            assert_eq!(r.shadow_frame_stat().passes, 6);
            r.views_mut()[1].camera.position = primary.position;
        }
        r.views_mut()[0].priority = crate::view::ViewPriority::High;
        r.views_mut()[0].frame_interval = 2;
        r.frame_index = 1;
        assert!(!r.uses_primary_shadows(1));
    }

    #[test]
    fn aligned_scope_shares_current_cascades_and_falls_back_when_displaced() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        let mut r = Renderer::new_optics(device.clone(), RendererConfig {
            width: 128, height: 96, surface_format: None, hdr: true,
        }).unwrap();
        let primary = r.views()[0].camera;
        r.views_mut()[1].camera = crate::Camera { fov_y_deg: 10.0, ..primary };
        assert!(r.uses_primary_shadows(1));
        assert!(!r.uses_primary_shadows(0));
        assert!(!r.uses_primary_shadows(2));
        r.set_shadows(ShadowSettings {
            enabled: true, resolution: 256, cascades: 2, ..ShadowSettings::default()
        });
        r.set_optic_views(true, false);
        for deferred in [false, true] {
            r.set_deferred(deferred).unwrap();
            render_bytes(&mut r, &device, 1);
            let one = r.shadow_frame_stat();
            assert_eq!(one.passes, 2);
            assert!(one.draw_calls > 0);
            let read = |r: &Renderer| {
                device.read_texture(r.view_targets[1].texture.texture()).unwrap().data
            };
            let warm = read(&r);
            render_bytes(&mut r, &device, 1);
            assert_eq!(warm, read(&r), "first frame sampled stale shadow maps");
            r.views_mut()[1].camera.position.x += 1.0;
            assert!(!r.uses_primary_shadows(1));
            render_bytes(&mut r, &device, 1);
            assert_eq!(r.shadow_frame_stat().passes, 4);
            r.views_mut()[1].camera.position = primary.position;
            render_bytes(&mut r, &device, 1);
            assert_eq!(r.shadow_frame_stat().passes, 2);
            assert_eq!(warm, read(&r));
        }
        r.set_optic_views(false, true);
        render_bytes(&mut r, &device, 1);
        assert_eq!(r.shadow_frame_stat().passes, 4);
        r.set_optic_views(false, false);
        render_bytes(&mut r, &device, 1);
        assert_eq!(r.shadow_frame_stat().passes, 2);
    }

    #[test]
    fn optic_views_start_idle_refresh_immediately_and_never_draw_demo_quads() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        for hdr in [false, true] {
            let mut r = Renderer::new_optics(
                device.clone(),
                RendererConfig { width: 128, height: 96, surface_format: None, hdr },
            ).expect("optical renderer");
            assert!(r.has_optic_views());
            assert_eq!(r.views().len(), 3);
            assert_eq!(r.views()[1].render_size(r.primary_size()), (512, 512));
            assert_eq!(r.views()[2].render_size(r.primary_size()), (256, 256));
            assert_eq!(r.tonemap_quads.len(), usize::from(hdr));
            assert!(r.insert_quads.is_empty());
            assert!(!r.view_active(1) && !r.view_active(2));
            for (forward, rear) in [(false, false), (false, true), (true, false),
                (true, true), (false, false), (true, true)] {
                r.set_optic_views(forward, rear);
                r.set_laser_dot(Some(LaserDot::new([2.8, 2.6, 0.0])));
                let frame = r.frame(None).expect("optical frame");
                assert_eq!(r.dot_for_view(1).is_some(), forward);
                assert!(r.dot_for_view(2).is_none());
                for (i, active) in [true, forward, rear].into_iter().enumerate() {
                    let stat = frame.views.iter().find(|v| v.id == r.views()[i].id).unwrap();
                    assert_eq!(stat.rendered, active);
                }
            }
            device.poll(true);
        }
    }

    #[test]
    fn primary_only_gameplay_uses_one_view_in_hdr_and_ldr() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        for hdr in [true, false] {
            let mut renderer = Renderer::new_primary(
                device.clone(),
                RendererConfig { width: 128, height: 96, surface_format: None, hdr },
            ).expect("primary renderer");
            assert_eq!(renderer.views().len(), 1);
            assert_eq!(renderer.views()[0].id, ViewId::PRIMARY);
            assert_eq!(renderer.view_targets.len(), 1);
            assert_eq!(renderer.tonemap_quads.len(), usize::from(hdr));
            assert!(renderer.insert_quads.is_empty());
            renderer.frame(None).expect("render primary");
            device.poll(true);
        }
    }

    #[test]
    fn bullet_fx_is_built_only_for_due_views() {
        let _gpu = gpu_test_lock();
        // Each default view (Primary, ScopeLens, RearView) gets its own
        // camera-facing quads and uniform: a flash placed 1.2 m down that
        // view's own view axis changes that view's image.
        for vi in 0..3usize {
            let Some((dev_dry, mut dry)) = test_renderer() else {
                return;
            };
            let dry_img = read_view_bytes(&mut dry, &dev_dry, vi, 3);
            let Some((dev_wet, mut wet)) = test_renderer() else {
                return;
            };
            let cam = wet.views()[vi].camera;
            let dir = (cam.target - cam.position).normalize();
            let pos = (cam.position + dir * 1.2).to_array();
            let mut f = MuzzleFlash::new(pos, dir.to_array());
            f.size = 0.35;
            f.life = 0.5;
            assert!(wet.push_muzzle_flash(f));
            wet.frame(None).expect("frame 0: every view is due");
            wet.frame(None).expect("frame 1: the rear view is skipped");
            assert_eq!(wet.bullet_fx_gpu.view_quads, vec![1, 1, 0]);
            let wet_img = read_view_bytes(&mut wet, &dev_wet, vi, 1);
            assert_eq!(
                wet.bullet_fx_gpu.view_quads,
                vec![1, 1, 1],
                "every view builds its own quad list"
            );
            assert_eq!(wet.bullet_fx_quads(), 1);
            let changed = changed_pixels(&dry_img, &wet_img);
            eprintln!(
                "bullet FX view {vi} ({}): {changed} px changed",
                wet.views()[vi].name
            );
            assert!(
                changed > 0,
                "bullet FX must draw in view {vi} ({})",
                wet.views()[vi].name
            );
        }
    }

    // --- HUD-skinned layers (plan 48, wave 2A) -----------------------------

    /// Vertical quad in the YZ plane (x = 0), normal +X: `half_y` tall and
    /// `half_z` wide, one bone, full weight on bone 0.
    fn hud_test_quad(half_y: f32, half_z: f32) -> SkinnedMesh {
        let v = |y: f32, z: f32, u: f32, w: f32| crate::skinned::SkinnedVertex {
            position: [0.0, y, z],
            uv: [u, w],
            normal: [1.0, 0.0, 0.0],
            bones: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        SkinnedMesh {
            vertices: vec![
                v(-half_y, -half_z, 0.0, 1.0),
                v(-half_y, half_z, 1.0, 1.0),
                v(half_y, half_z, 1.0, 0.0),
                v(half_y, -half_z, 0.0, 0.0),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            bone_count: 1,
        }
    }

    /// Raw bytes of view `vi`'s colour target after `frames` frames (format
    /// agnostic: used only for equality comparisons of the same view).
    fn hud_read_view_raw(
        r: &mut Renderer,
        device: &Arc<dyn Device>,
        vi: usize,
        frames: u32,
    ) -> Vec<u8> {
        for _ in 0..frames {
            r.frame(None).expect("frame");
            device.poll(false);
        }
        device.poll(true);
        let data = device
            .read_texture(r.view_targets[vi].texture.texture())
            .expect("read view target")
            .data;
        assert!(!data.is_empty(), "empty readback of view {vi}");
        data
    }

    /// Luminance of one RGBA8 pixel.
    fn hud_lum(px: &[u8]) -> f32 {
        0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32
    }

    /// Counts pixels that got darker / brighter by more than `eps` LSB.
    fn hud_lum_diff(a: &[u8], b: &[u8], eps: f32) -> (usize, usize) {
        let (mut darker, mut brighter) = (0usize, 0usize);
        for i in 0..(a.len() / 4) {
            let la = hud_lum(&a[i * 4..i * 4 + 4]);
            let lb = hud_lum(&b[i * 4..i * 4 + 4]);
            if la - lb > eps {
                darker += 1;
            } else if lb - la > eps {
                brighter += 1;
            }
        }
        (darker, brighter)
    }

    /// Empty HUD slots cost nothing: rejected uploads / instances leave the
    /// frame and the draw-call count bit-identical, a mesh without an instance
    /// draws nothing, and clearing restores the baseline.
    #[test]
    fn hud_skinned_empty_slots_keep_the_frame_and_draw_calls_unchanged() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base = render_bytes(&mut r, &device, 2);
        let base_scene = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        // Both slots are empty by default.
        for layer in HudLayer::ALL {
            assert!(r.hud_skinned_stats(layer).is_none());
            assert!(!r.hud_skinned_casts_shadow(layer));
        }
        // An instance / shadow flag without an uploaded mesh is a clean error.
        let unit = SkinnedInstance {
            model: Mat4::IDENTITY,
            tint: [1.0, 1.0, 1.0, 1.0],
            skin: &[Mat4::IDENTITY],
        };
        assert!(r.set_hud_skinned_instance(HudLayer::Weapon, &unit).is_err());
        assert!(r.set_hud_skinned_instance(HudLayer::Body, &unit).is_err());
        assert!(r.set_hud_skinned_cast_shadow(HudLayer::Body, true).is_err());
        // Invalid meshes / textures are rejected without touching the slots.
        let (mesh, tex, _instances) = skinned_test_quad();
        let mut bad_mesh = mesh.clone();
        bad_mesh.indices[0] = 99;
        assert!(r
            .set_hud_skinned_mesh(HudLayer::Weapon, &bad_mesh, &tex)
            .is_err());
        let mut no_bones = mesh.clone();
        no_bones.bone_count = 0;
        assert!(r
            .set_hud_skinned_mesh(HudLayer::Weapon, &no_bones, &tex)
            .is_err());
        let bad_tex = WorldTexture::rgba8(2, 2, vec![0u8; 3]);
        assert!(r
            .set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &bad_tex)
            .is_err());
        for layer in HudLayer::ALL {
            assert!(r.hud_skinned_stats(layer).is_none());
        }
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);

        // A mesh without an instance draws nothing: zero cost, frame identical.
        let stats = r
            .set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &tex)
            .expect("hud mesh");
        assert_eq!(
            (
                stats.vertices,
                stats.indices,
                stats.triangles,
                stats.bones,
                stats.instances
            ),
            (4, 6, 2, 1, 0)
        );
        assert_eq!((stats.texture_width, stats.texture_height), (2, 2));
        assert!(!stats.casts_shadow);
        assert_eq!(r.hud_skinned_stats(HudLayer::Weapon), Some(stats));
        assert!(r.hud_skinned_stats(HudLayer::Body).is_none());
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);

        // Invalid instances are rejected and keep the slot without an instance.
        let too_many: Vec<Mat4> = vec![Mat4::IDENTITY; crate::skinned::SKIN_MAX_BONES + 1];
        assert!(r
            .set_hud_skinned_instance(
                HudLayer::Weapon,
                &SkinnedInstance {
                    model: Mat4::IDENTITY,
                    tint: [1.0; 4],
                    skin: &too_many,
                }
            )
            .is_err());
        let nan_mat = Mat4::from_cols_array(&[f32::NAN; 16]);
        assert!(r
            .set_hud_skinned_instance(
                HudLayer::Weapon,
                &SkinnedInstance {
                    model: nan_mat,
                    tint: [1.0; 4],
                    skin: &[Mat4::IDENTITY],
                }
            )
            .is_err());
        assert!(r
            .set_hud_skinned_instance(
                HudLayer::Weapon,
                &SkinnedInstance {
                    model: Mat4::IDENTITY,
                    tint: [f32::INFINITY, 1.0, 1.0, 1.0],
                    skin: &[Mat4::IDENTITY],
                }
            )
            .is_err());
        assert!(r
            .set_hud_skinned_instance(
                HudLayer::Weapon,
                &SkinnedInstance {
                    model: Mat4::IDENTITY,
                    tint: [1.0; 4],
                    skin: &[nan_mat],
                }
            )
            .is_err());
        assert_eq!(
            r.hud_skinned_stats(HudLayer::Weapon).map(|s| s.instances),
            Some(0)
        );
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_bytes(&mut r, &device, 2), base);

        // Clearing an already empty slot is a no-op.
        r.clear_hud_skinned(HudLayer::Body);
        r.clear_hud_skinned_instance(HudLayer::Body);
        assert!(r.hud_skinned_stats(HudLayer::Body).is_none());
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_bytes(&mut r, &device, 2), base);
        // Clearing the uploaded mesh slot restores the baseline as well.
        r.clear_hud_skinned(HudLayer::Weapon);
        assert!(r.hud_skinned_stats(HudLayer::Weapon).is_none());
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);
    }

    /// One HUD layer draws in the Primary view only (one extra draw call),
    /// respects the scene depth buffer, and clearing it restores the frame.
    #[test]
    fn hud_skinned_layer_draws_in_the_primary_view_only_and_respects_depth() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base_scene = render_scene_bytes(&mut r, &device, 2);
        let base_bytes = render_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        // Secondary views (ScopeLens, RearView) with no HUD layer.
        let base_scope = hud_read_view_raw(&mut r, &device, 1, 2);
        let base_rear = hud_read_view_raw(&mut r, &device, 2, 2);

        let mesh = hud_test_quad(0.35, 0.5);
        let tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        let stats = r
            .set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &tex)
            .expect("hud mesh");
        assert_eq!((stats.vertices, stats.triangles, stats.bones), (4, 2, 1));
        // Vertical quad 1.5 m in front of the Primary camera (7, 2.2, 0).
        let visible = SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(5.5, 2.0, 0.0)),
            tint: [1.0, 1.0, 1.0, 1.0],
            skin: &[Mat4::IDENTITY],
        };
        r.set_hud_skinned_instance(HudLayer::Weapon, &visible)
            .expect("hud instance");
        assert_eq!(
            r.hud_skinned_stats(HudLayer::Weapon).map(|s| s.instances),
            Some(1)
        );
        let on = render_scene_bytes(&mut r, &device, 2);
        let changed = changed_pixels(&base_scene, &on);
        eprintln!("hud weapon layer in front of the camera: {changed} px changed");
        assert!(
            changed > 200,
            "the HUD layer must draw visible pixels ({changed})"
        );
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 1,
            "one HUD layer adds exactly one draw call (Primary only, not per view)"
        );
        // Primary only: neither secondary view draws the layer.
        assert_eq!(
            hud_read_view_raw(&mut r, &device, 1, 2),
            base_scope,
            "ScopeLens must not draw the HUD layer"
        );
        assert_eq!(
            hud_read_view_raw(&mut r, &device, 2, 2),
            base_rear,
            "RearView must not draw the HUD layer"
        );

        // Depth test: the same layer behind the central pillar (pillar spans
        // x/z +-0.6, y 0..3) is depth-rejected — still one draw call, frame
        // bit-identical to the baseline.
        let hidden = SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(0.0, 1.5, 0.0)),
            tint: [1.0, 1.0, 1.0, 1.0],
            skin: &[Mat4::IDENTITY],
        };
        r.set_hud_skinned_instance(HudLayer::Weapon, &hidden)
            .expect("hidden instance");
        let occluded = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(
            occluded, base_scene,
            "geometry in front of the HUD layer must occlude it (depth test)"
        );
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 1,
            "the occluded layer is still drawn (depth-rejected, not skipped)"
        );

        // Control: the visible placement draws again, and clearing the
        // instance / the slot restores the baseline frame and draw count.
        r.set_hud_skinned_instance(HudLayer::Weapon, &visible)
            .expect("visible again");
        let visible_again = render_scene_bytes(&mut r, &device, 2);
        assert_eq!(visible_again, on, "the same instance must draw the same frame");
        r.clear_hud_skinned_instance(HudLayer::Weapon);
        assert_eq!(
            r.hud_skinned_stats(HudLayer::Weapon).map(|s| s.instances),
            Some(0)
        );
        assert_eq!(
            render_scene_bytes(&mut r, &device, 2),
            base_scene,
            "clearing the HUD instance must restore the baseline frame"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws);
        r.set_hud_skinned_instance(HudLayer::Weapon, &visible)
            .expect("visible again");
        let _ = render_scene_bytes(&mut r, &device, 2);
        r.clear_hud_skinned(HudLayer::Weapon);
        assert!(r.hud_skinned_stats(HudLayer::Weapon).is_none());
        assert_eq!(
            render_scene_bytes(&mut r, &device, 2),
            base_scene,
            "clearing the HUD slot must restore the baseline frame"
        );
        assert_eq!(render_bytes(&mut r, &device, 2), base_bytes);
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }

    /// The HUD layer is shaded by the world: CSM shadows darken it and the
    /// shared environment uniform tints it. `HudLayer::Body` is receiver-only
    /// by default and casts a shadow only through the opt-in flag (existing
    /// per-instance skinned shadow pipeline, Primary cascades only).
    #[test]
    fn hud_skinned_layer_receives_csm_and_environment() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let shadows_on = ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        };
        r.set_shadows(shadows_on);
        let base_draws = even_frame_draws(&mut r);
        let base_scene = render_scene_bytes(&mut r, &device, 4);
        let base_stat = r.shadow_frame_stat();

        // Body layer: the 6x6 horizontal quad lifted to y = 3.5 above
        // (2, 0, 0); its shadow covers the ground around (2, 0, -1.4).
        let (mesh, tex, _instances) = skinned_test_quad();
        let body_model = Mat4::from_translation(Vec3::new(2.0, 3.5, 0.0));
        r.set_hud_skinned_mesh(HudLayer::Body, &mesh, &tex)
            .expect("body mesh");
        r.set_hud_skinned_instance(
            HudLayer::Body,
            &SkinnedInstance {
                model: body_model,
                tint: [1.0, 1.0, 1.0, 1.0],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("body instance");

        // Default: receiver only — no shadow draw call, no shadow triangles.
        let receiver_only = render_scene_bytes(&mut r, &device, 4);
        let stat_receiver = r.shadow_frame_stat();
        assert_eq!(
            stat_receiver.draw_calls, base_stat.draw_calls,
            "HUD layers are receiver-only by default (no shadow draw calls)"
        );
        assert_eq!(stat_receiver.triangles, base_stat.triangles);

        // Opt-in caster: one extra shadow draw call per Primary cascade
        // (2 cascades) and 2 triangles per cascade — no extra pass or map.
        r.set_hud_skinned_cast_shadow(HudLayer::Body, true)
            .expect("body caster");
        assert!(r.hud_skinned_casts_shadow(HudLayer::Body));
        assert_eq!(
            r.hud_skinned_stats(HudLayer::Body).map(|s| s.casts_shadow),
            Some(true)
        );
        assert!(!r.hud_skinned_casts_shadow(HudLayer::Weapon));
        let body_only = render_scene_bytes(&mut r, &device, 4);
        let stat_cast = r.shadow_frame_stat();
        assert_eq!(
            stat_cast.draw_calls,
            base_stat.draw_calls + 2,
            "one HUD caster adds one shadow draw call per Primary cascade"
        );
        assert_eq!(
            stat_cast.triangles,
            base_stat.triangles + 2 * 2,
            "2 triangles per Primary cascade"
        );
        let (cast_darkened, cast_brightened) = hud_lum_diff(&receiver_only, &body_only, 4.0);
        eprintln!(
            "hud body caster: {cast_darkened} px darkened, {cast_brightened} px brightened"
        );
        assert!(
            cast_darkened > 30,
            "the HUD Body caster must cast a visible shadow ({cast_darkened} px darkened)"
        );

        // Weapon layer: a 0.9x0.9 m ground quad sitting in the Body shadow.
        let weapon_model = Mat4::from_translation(Vec3::new(2.0, 0.03, -1.4))
            * Mat4::from_scale(Vec3::new(0.15, 1.0, 0.15));
        r.set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &tex)
            .expect("weapon mesh");
        r.set_hud_skinned_instance(
            HudLayer::Weapon,
            &SkinnedInstance {
                model: weapon_model,
                tint: [1.0, 1.0, 1.0, 1.0],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("weapon instance");
        let both = render_scene_bytes(&mut r, &device, 4);
        // 1 scene draw per layer (2) + 1 shadow draw per Primary cascade for
        // the casting Body layer (2 cascades) = 4 extra draw calls.
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 2 + 2,
            "one draw call per HUD layer in the Primary view + one shadow draw per Primary cascade"
        );
        let quad_px: Vec<usize> = (0..both.len() / 4)
            .filter(|&i| both[i * 4..i * 4 + 4] != body_only[i * 4..i * 4 + 4])
            .collect();
        eprintln!("hud weapon ground quad: {} px", quad_px.len());
        assert!(
            quad_px.len() > 20,
            "the Weapon HUD layer must draw visible pixels ({})",
            quad_px.len()
        );

        // CSM receiver: with shadows disabled the very same quad pixels are
        // brighter (the shadow visibility term of `skinned.wgsl` drops).
        r.set_shadows(ShadowSettings::default());
        let no_shadow = render_scene_bytes(&mut r, &device, 4);
        r.set_shadows(shadows_on);
        let (mut darker, mut brighter) = (0usize, 0usize);
        for &i in &quad_px {
            let lb = hud_lum(&both[i * 4..i * 4 + 4]);
            let ln = hud_lum(&no_shadow[i * 4..i * 4 + 4]);
            if ln - lb > 4.0 {
                darker += 1;
            } else if lb - ln > 4.0 {
                brighter += 1;
            }
        }
        eprintln!(
            "hud layer CSM: {darker} px darker with shadows on, {brighter} px brighter (of {})",
            quad_px.len()
        );
        assert!(
            darker > 10,
            "the HUD layer must receive CSM shadows ({darker} px darker)"
        );
        assert_eq!(brighter, 0, "shadows must only darken the HUD layer");

        // Environment: the layer reads the shared environment uniform — a red
        // ambient tints its pixels red.
        let env = r.environment();
        r.set_environment(Environment {
            ambient: [0.9, 0.1, 0.1],
            ..env
        });
        let warm = render_scene_bytes(&mut r, &device, 4);
        r.set_environment(env);
        let mut changed_env = 0usize;
        let (mut rg_both, mut rg_warm) = (0.0f64, 0.0f64);
        for &i in &quad_px {
            if both[i * 4..i * 4 + 4] != warm[i * 4..i * 4 + 4] {
                changed_env += 1;
            }
            rg_both += both[i * 4] as f64 - both[i * 4 + 1] as f64;
            rg_warm += warm[i * 4] as f64 - warm[i * 4 + 1] as f64;
        }
        let n = quad_px.len() as f64;
        eprintln!(
            "hud layer environment: {changed_env} px changed, R-G {:.2} -> {:.2}",
            rg_both / n,
            rg_warm / n
        );
        assert!(
            changed_env > 0,
            "the HUD layer must read the shared environment uniform"
        );
        assert!(
            rg_warm / n > rg_both / n + 5.0,
            "a red ambient must tint the HUD layer red"
        );

        // Clearing both layers restores the baseline frame, draw calls and
        // shadow statistics.
        r.clear_hud_skinned(HudLayer::Weapon);
        r.clear_hud_skinned(HudLayer::Body);
        assert!(r.hud_skinned_stats(HudLayer::Weapon).is_none());
        assert!(r.hud_skinned_stats(HudLayer::Body).is_none());
        let after = render_scene_bytes(&mut r, &device, 4);
        assert_eq!(after, base_scene, "clearing the HUD layers must restore the baseline frame");
        assert_eq!(r.shadow_frame_stat().draw_calls, base_stat.draw_calls);
        assert_eq!(r.shadow_frame_stat().triangles, base_stat.triangles);
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }

    /// The HUD layers are drawn in the deferred-lite G-buffer pass as well
    /// (one draw call, shaded by the deferred lighting pass) and clearing
    /// restores the frame.
    #[test]
    fn hud_skinned_layer_draws_in_deferred_like_forward() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        r.set_deferred(true).expect("enable deferred");
        let base = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        let mesh = hud_test_quad(0.35, 0.5);
        let tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        r.set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &tex)
            .expect("hud mesh");
        r.set_hud_skinned_instance(
            HudLayer::Weapon,
            &SkinnedInstance {
                model: Mat4::from_translation(Vec3::new(5.5, 2.0, 0.0)),
                tint: [1.0, 1.0, 1.0, 1.0],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("hud instance");
        let on = render_scene_bytes(&mut r, &device, 2);
        let changed = changed_pixels(&base, &on);
        eprintln!("hud layer in deferred mode: {changed} px changed");
        assert!(
            changed > 200,
            "the HUD layer must draw in the deferred G-buffer pass ({changed} px)"
        );
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 1,
            "one HUD layer = one draw call in the deferred G-buffer pass"
        );
        r.clear_hud_skinned(HudLayer::Weapon);
        assert_eq!(
            render_scene_bytes(&mut r, &device, 2),
            base,
            "clearing the HUD slot must restore the deferred baseline frame"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }

    /// The additive offhand slot (plan 48, wave 2C-2): an empty slot is free,
    /// one active layer adds exactly one draw call in the Primary view only,
    /// respects the scene depth buffer, stacks with the weapon slot and
    /// clearing restores the baseline frame / draw calls.
    #[test]
    fn hud_skinned_offhand_slot_is_additive_in_the_primary_view() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let base_scene = render_scene_bytes(&mut r, &device, 2);
        let base_draws = even_frame_draws(&mut r);
        let base_scope = hud_read_view_raw(&mut r, &device, 1, 2);
        let base_rear = hud_read_view_raw(&mut r, &device, 2, 2);
        // Empty offhand slot: zero cost, bit-identical frame.
        assert!(r.hud_skinned_stats(HudLayer::Offhand).is_none());
        let unit = SkinnedInstance {
            model: Mat4::IDENTITY,
            tint: [1.0; 4],
            skin: &[Mat4::IDENTITY],
        };
        assert!(r.set_hud_skinned_instance(HudLayer::Offhand, &unit).is_err());
        assert!(r.set_hud_skinned_cast_shadow(HudLayer::Offhand, true).is_err());
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);

        let mesh = hud_test_quad(0.35, 0.5);
        let tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        let stats = r
            .set_hud_skinned_mesh(HudLayer::Offhand, &mesh, &tex)
            .expect("offhand mesh");
        assert_eq!((stats.vertices, stats.triangles, stats.bones), (4, 2, 1));
        assert_eq!(stats.instances, 0);
        // Uploaded mesh without an instance: still nothing drawn.
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);

        // Offhand quad on the left of the Primary camera (camera at (7, 2.2, 0)).
        let offhand_visible = SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(5.5, 2.0, -0.6)),
            tint: [1.0; 4],
            skin: &[Mat4::IDENTITY],
        };
        r.set_hud_skinned_instance(HudLayer::Offhand, &offhand_visible)
            .expect("offhand instance");
        assert_eq!(
            r.hud_skinned_stats(HudLayer::Offhand).map(|s| s.instances),
            Some(1)
        );
        let offhand_on = render_scene_bytes(&mut r, &device, 2);
        let changed = changed_pixels(&base_scene, &offhand_on);
        eprintln!("hud offhand layer: {changed} px changed");
        assert!(
            changed > 100,
            "the offhand layer must draw visible pixels ({changed})"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws + 1);
        assert_eq!(hud_read_view_raw(&mut r, &device, 1, 2), base_scope);
        assert_eq!(hud_read_view_raw(&mut r, &device, 2, 2), base_rear);

        // Depth test: behind the central pillar the layer is occluded.
        r.set_hud_skinned_instance(
            HudLayer::Offhand,
            &SkinnedInstance {
                model: Mat4::from_translation(Vec3::new(0.0, 1.5, 0.0)),
                tint: [1.0; 4],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("occluded offhand");
        assert_eq!(
            render_scene_bytes(&mut r, &device, 2),
            base_scene,
            "scene geometry in front of the offhand layer must occlude it"
        );
        assert_eq!(even_frame_draws(&mut r), base_draws + 1);

        // Weapon + offhand active together: two independent HUD layers.
        r.set_hud_skinned_mesh(HudLayer::Weapon, &mesh, &tex)
            .expect("weapon mesh");
        r.set_hud_skinned_instance(
            HudLayer::Weapon,
            &SkinnedInstance {
                model: Mat4::from_translation(Vec3::new(5.5, 2.0, 0.6)),
                tint: [1.0; 4],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("weapon instance");
        r.set_hud_skinned_instance(HudLayer::Offhand, &offhand_visible)
            .expect("offhand again");
        let both = render_scene_bytes(&mut r, &device, 2);
        assert!(
            changed_pixels(&offhand_on, &both) > 100,
            "the weapon slot must draw its own pixels next to the offhand"
        );
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 2,
            "two HUD layers = two draw calls in the Primary view"
        );

        // Clearing the offhand slot leaves the weapon layer and its frame.
        r.clear_hud_skinned_instance(HudLayer::Offhand);
        r.clear_hud_skinned(HudLayer::Offhand);
        assert!(r.hud_skinned_stats(HudLayer::Offhand).is_none());
        assert_eq!(even_frame_draws(&mut r), base_draws + 1);
        r.clear_hud_skinned(HudLayer::Weapon);
        assert_eq!(even_frame_draws(&mut r), base_draws);
        assert_eq!(render_scene_bytes(&mut r, &device, 2), base_scene);
    }

    #[test]
    fn hud_weapon_optic_follows_weapon_visibility_and_lifetime() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let mesh = hud_test_quad(0.35, 0.3);
        let tex = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        let local = Mat4::from_translation(Vec3::Z);
        let weapon = HudLayer::Weapon;
        let pose = SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(5.5, 2.0, -0.5)),
            tint: [1.0; 4],
            skin: &[Mat4::IDENTITY],
        };
        assert!(r.set_hud_weapon_optic(&mesh, &tex, local).is_err());
        r.set_hud_skinned_mesh(weapon, &mesh, &tex).unwrap();
        r.set_hud_skinned_instance(weapon, &pose).unwrap();
        let single = render_scene_bytes(&mut r, &device, 2);
        let bytes = r.hud_skinned.geometry_bytes();
        r.set_hud_weapon_optic(&mesh, &tex, local).unwrap();
        r.set_hud_skinned_instance(weapon, &pose).unwrap();
        assert_eq!(r.hud_skinned.geometry_bytes(), 2 * bytes);
        assert_eq!(r.hud_skinned.scene_draw_calls(), 2);
        let both = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&single, &both) > 100);
        let laser = Mat4::from_translation(Vec3::Y);
        r.set_hud_weapon_laser(&mesh, &tex, laser).unwrap();
        r.set_hud_skinned_instance(weapon, &pose).unwrap();
        assert_eq!(r.hud_skinned.geometry_bytes(), 3 * bytes);
        assert_eq!(r.hud_skinned.scene_draw_calls(), 3);
        let all = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&both, &all) > 100);
        r.clear_hud_skinned_instance(weapon);
        assert_eq!(r.hud_skinned.scene_draw_calls(), 0);
        r.set_hud_skinned_instance(weapon, &pose).unwrap();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), all);
        r.clear_hud_weapon_laser();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), both);
        let red = WorldTexture::rgba8(1, 1, vec![255, 0, 0, 255]);
        let before = r.hud_skinned.resident();
        r.set_optic_albedos(true, &[(3, None), (6, Some(red))]).unwrap();
        assert_eq!(r.hud_skinned.scene_draw_calls(), 3);
        assert_eq!(r.hud_skinned.geometry_bytes(), 2 * bytes);
        assert_eq!(r.hud_skinned.resident().texture_bytes, before.texture_bytes + 4);
        let split = render_scene_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&both, &split) > 20);
        for bad in [2, 3, 9] {
            assert!(r.set_optic_albedos(true, &[(bad, None)]).is_err());
        }
        assert_eq!(render_scene_bytes(&mut r, &device, 2), split);
        r.set_optic_albedos(true, &[(6, None)]).unwrap();
        assert_eq!(render_scene_bytes(&mut r, &device, 2), both);
        r.clear_hud_skinned_instance(weapon);
        assert_eq!(r.hud_skinned.scene_draw_calls(), 0);
        r.set_hud_skinned_instance(weapon, &pose).unwrap();
        assert_eq!(r.hud_skinned.scene_draw_calls(), 2);
        r.set_hud_skinned_mesh(weapon, &mesh, &tex).unwrap();
        assert_eq!(r.hud_skinned.geometry_bytes(), bytes);
        r.set_hud_weapon_optic(&mesh, &tex, local).unwrap();
        r.clear_hud_skinned(weapon);
        assert_eq!(r.hud_skinned.geometry_bytes(), 0);
    }

    #[test]
    fn hud_skinned_hands_updates_transform_and_pose_independently() {
        let _gpu = gpu_test_lock();
        let Some((device, mut renderer)) = test_renderer() else {
            return;
        };
        let base = render_scene_bytes(&mut renderer, &device, 2);
        let draws = even_frame_draws(&mut renderer);
        let mesh = hud_test_quad(0.35, 0.3);
        let texture = WorldTexture::rgba8(2, 2, vec![230, 230, 230, 255].repeat(4));
        renderer.set_hud_skinned_mesh(HudLayer::Hands, &mesh, &texture).expect("hands mesh");
        let mut hands = SkinnedInstance {
            model: Mat4::from_translation(Vec3::new(5.5, 2.0, -0.5)),
            tint: [1.0; 4],
            skin: &[Mat4::IDENTITY],
        };
        renderer.set_hud_skinned_instance(HudLayer::Hands, &hands).expect("initial pose");
        let first = render_scene_bytes(&mut renderer, &device, 2);
        assert!(changed_pixels(&base, &first) > 100);
        assert_eq!(even_frame_draws(&mut renderer), draws + 1);

        hands.model = Mat4::from_translation(Vec3::new(5.5, 2.0, 0.5));
        renderer.set_hud_skinned_instance(HudLayer::Hands, &hands).expect("moved instance");
        let moved = render_scene_bytes(&mut renderer, &device, 2);
        assert!(changed_pixels(&first, &moved) > 100);

        let new_pose = [Mat4::from_translation(Vec3::new(0.0, 0.3, 0.0))];
        hands.skin = &new_pose;
        renderer.set_hud_skinned_instance(HudLayer::Hands, &hands).expect("changed pose");
        assert!(changed_pixels(&moved, &render_scene_bytes(&mut renderer, &device, 2)) > 100);
        renderer.clear_hud_skinned_instance(HudLayer::Hands);
        assert_eq!(render_scene_bytes(&mut renderer, &device, 2), base);
        assert_eq!(even_frame_draws(&mut renderer), draws);
    }

    /// The offhand layer is shaded by the world exactly like the other slots:
    /// it casts through the opt-in shadow flag, receives CSM shadows and reads
    /// the shared environment uniform.
    #[test]
    fn hud_skinned_offhand_layer_receives_csm_and_environment() {
        let _gpu = gpu_test_lock();
        let Some((device, mut r)) = test_renderer() else {
            return;
        };
        let shadows_on = ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        };
        r.set_shadows(shadows_on);
        let base_draws = even_frame_draws(&mut r);
        let base_scene = render_scene_bytes(&mut r, &device, 4);
        let base_stat = r.shadow_frame_stat();
        let (mesh, tex, _instances) = skinned_test_quad();
        let caster_model = Mat4::from_translation(Vec3::new(2.0, 3.5, 0.0));
        r.set_hud_skinned_mesh(HudLayer::Offhand, &mesh, &tex)
            .expect("offhand mesh");
        r.set_hud_skinned_instance(
            HudLayer::Offhand,
            &SkinnedInstance {
                model: caster_model,
                tint: [1.0; 4],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("offhand caster instance");
        // Receiver only by default.
        let receiver_only = render_scene_bytes(&mut r, &device, 4);
        assert_eq!(r.shadow_frame_stat().draw_calls, base_stat.draw_calls);
        assert_eq!(r.shadow_frame_stat().triangles, base_stat.triangles);
        // Opt-in caster: one shadow draw per Primary cascade.
        r.set_hud_skinned_cast_shadow(HudLayer::Offhand, true)
            .expect("offhand caster flag");
        assert!(r.hud_skinned_casts_shadow(HudLayer::Offhand));
        let offhand_casts = render_scene_bytes(&mut r, &device, 4);
        let stat_cast = r.shadow_frame_stat();
        assert_eq!(stat_cast.draw_calls, base_stat.draw_calls + 2);
        assert_eq!(stat_cast.triangles, base_stat.triangles + 2 * 2);
        let (darkened, brightened) = hud_lum_diff(&receiver_only, &offhand_casts, 4.0);
        eprintln!(
            "hud offhand caster: {darkened} px darkened, {brightened} px brightened"
        );
        assert!(
            darkened > 30,
            "the offhand caster must cast a visible shadow ({darkened} px)"
        );

        // Receiver: the offhand becomes a ground quad under the Body caster.
        // The Body caster renders alone first (offhand instance cleared).
        let ground_model = Mat4::from_translation(Vec3::new(2.0, 0.03, -1.4))
            * Mat4::from_scale(Vec3::new(0.15, 1.0, 0.15));
        r.set_hud_skinned_cast_shadow(HudLayer::Offhand, false)
            .expect("offhand receiver");
        r.clear_hud_skinned_instance(HudLayer::Offhand);
        r.set_hud_skinned_mesh(HudLayer::Body, &mesh, &tex)
            .expect("body mesh");
        r.set_hud_skinned_instance(
            HudLayer::Body,
            &SkinnedInstance {
                model: caster_model,
                tint: [1.0; 4],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("body instance");
        r.set_hud_skinned_cast_shadow(HudLayer::Body, true)
            .expect("body caster");
        let body_only = render_scene_bytes(&mut r, &device, 4);
        let body_shadow_stat = r.shadow_frame_stat();
        // Now add the offhand ground quad: it sits inside the Body shadow.
        r.set_hud_skinned_instance(
            HudLayer::Offhand,
            &SkinnedInstance {
                model: ground_model,
                tint: [1.0; 4],
                skin: &[Mat4::IDENTITY],
            },
        )
        .expect("offhand ground instance");
        let both = render_scene_bytes(&mut r, &device, 4);
        let quad_px: Vec<usize> = (0..both.len() / 4)
            .filter(|&i| both[i * 4..i * 4 + 4] != body_only[i * 4..i * 4 + 4])
            .collect();
        eprintln!("hud offhand ground quad: {} px", quad_px.len());
        assert!(
            quad_px.len() > 20,
            "the offhand layer must draw visible pixels ({})",
            quad_px.len()
        );
        assert_eq!(
            even_frame_draws(&mut r),
            base_draws + 2 + 2,
            "two scene layers + one shadow caster over two cascades"
        );
        assert_eq!(r.shadow_frame_stat().draw_calls, body_shadow_stat.draw_calls);

        // CSM receiver: with shadows disabled the same pixels are brighter.
        r.set_shadows(ShadowSettings::default());
        let no_shadow = render_scene_bytes(&mut r, &device, 4);
        r.set_shadows(shadows_on);
        let (mut darker, mut brighter) = (0usize, 0usize);
        for &i in &quad_px {
            let lb = hud_lum(&both[i * 4..i * 4 + 4]);
            let ln = hud_lum(&no_shadow[i * 4..i * 4 + 4]);
            if ln - lb > 4.0 {
                darker += 1;
            } else if lb - ln > 4.0 {
                brighter += 1;
            }
        }
        eprintln!(
            "hud offhand CSM: {darker} px darker with shadows on, {brighter} px brighter"
        );
        assert!(
            darker > 10,
            "the offhand layer must receive CSM shadows ({darker} px darker)"
        );
        assert_eq!(brighter, 0, "shadows must only darken the offhand layer");

        // Environment: a red ambient tints the offhand pixels red.
        let env = r.environment();
        r.set_environment(Environment {
            ambient: [0.9, 0.1, 0.1],
            ..env
        });
        let warm = render_scene_bytes(&mut r, &device, 4);
        r.set_environment(env);
        let mut changed_env = 0usize;
        let (mut rg_both, mut rg_warm) = (0.0f64, 0.0f64);
        for &i in &quad_px {
            if both[i * 4..i * 4 + 4] != warm[i * 4..i * 4 + 4] {
                changed_env += 1;
            }
            rg_both += both[i * 4] as f64 - both[i * 4 + 1] as f64;
            rg_warm += warm[i * 4] as f64 - warm[i * 4 + 1] as f64;
        }
        let n = quad_px.len() as f64;
        assert!(
            changed_env > 0,
            "the offhand layer must read the shared environment uniform"
        );
        assert!(
            rg_warm / n > rg_both / n + 5.0,
            "a red ambient must tint the offhand layer red"
        );

        // Clearing every layer restores the baseline.
        r.clear_hud_skinned(HudLayer::Offhand);
        r.clear_hud_skinned(HudLayer::Body);
        assert!(r.hud_skinned_stats(HudLayer::Offhand).is_none());
        assert!(r.hud_skinned_stats(HudLayer::Body).is_none());
        assert_eq!(render_scene_bytes(&mut r, &device, 4), base_scene);
        assert_eq!(r.shadow_frame_stat().draw_calls, base_stat.draw_calls);
        assert_eq!(r.shadow_frame_stat().triangles, base_stat.triangles);
        assert_eq!(even_frame_draws(&mut r), base_draws);
    }


    /// Renders frames until one encodes every view (even frame index) and
    /// returns its report (the test-scene counters describe that frame).
    fn render_full_frame(r: &mut Renderer) -> FrameReport {
        for _ in 0..3 {
            let rep = r.frame(None).expect("frame");
            if rep.views.iter().filter(|v| v.rendered).count() == r.views().len() {
                return rep;
            }
        }
        panic!("no frame with all views due");
    }

    /// Plan 52 §4.2: the procedural test scene must be explicitly selected
    /// instead of always being drawn next to a loaded level. With a world the
    /// test geometry is not drawn, uploaded or counted in the view pass, the
    /// deferred G-buffer and the shadow cascades; the world's own draws stay
    /// identical to an explicit `Off`; without a world the test scene is
    /// still there; `On` restores the old combined scene with exactly the
    /// test-scene draws added. Skipped without a GPU device.
    #[test]
    fn test_scene_is_replaced_by_a_loaded_world() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        let objects = (scene_objects().len() + 1) as u32; // + ground plane
        let views = r.views().len() as u32;
        assert_eq!(r.test_scene_mode(), TestSceneMode::Auto);
        assert!(r.test_scene_active(), "no world: the test scene is active");

        // --- no world (demo / failed load): test scene drawn as before ------
        let rep_test = render_full_frame(&mut r);
        let st_test = r.test_scene_frame_stat();
        assert!(st_test.active);
        assert_eq!(
            st_test.scene_draws,
            views * objects,
            "one scene draw per test object in every view"
        );
        assert_eq!(st_test.scene_uniform_writes, views * objects);
        assert_eq!(
            st_test.shadow_draws,
            views * 2 * objects,
            "test cubes cast into both cascades of every view"
        );
        assert_eq!(st_test.shadow_uniform_writes, views * 2 * objects);

        // --- a loaded level replaces the test scene in every pass -----------
        let (mesh, textures, batches) = flat_world_quad(3.5, 0, WorldBlendMode::Opaque);
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("world");
        assert!(!r.test_scene_active(), "world loaded: test scene inactive");
        let rep_world = render_full_frame(&mut r);
        let st_world = r.test_scene_frame_stat();
        assert!(!st_world.active);
        assert_eq!(st_world.scene_draws, 0, "no test-scene draw with a level");
        assert_eq!(st_world.shadow_draws, 0, "no test-shadow draw with a level");
        assert_eq!(st_world.scene_uniform_writes, 0, "no scene uniform writes");
        assert_eq!(
            st_world.shadow_uniform_writes, 0,
            "no shadow uniform writes"
        );
        assert!(
            rep_world.draw_calls < rep_test.draw_calls,
            "level frame {} draw calls vs test scene {}",
            rep_world.draw_calls,
            rep_test.draw_calls
        );

        // The world draw list is unchanged: `Auto` with a loaded level emits
        // exactly the same draw calls as an explicit `Off`.
        r.set_test_scene_mode(TestSceneMode::Off);
        assert!(!r.test_scene_active());
        let rep_off = render_full_frame(&mut r);
        let st_off = r.test_scene_frame_stat();
        assert_eq!(st_off.scene_draws + st_off.shadow_draws, 0);
        assert_eq!(
            rep_off.draw_calls, rep_world.draw_calls,
            "Auto (level) and Off must record the same world draws"
        );
        let shadow_off = r.shadow_frame_stat();
        r.set_test_scene_mode(TestSceneMode::Auto);
        render_full_frame(&mut r);
        let shadow_auto = r.shadow_frame_stat();
        assert_eq!(
            shadow_auto.draw_calls, shadow_off.draw_calls,
            "shadow caster draw calls do not depend on the test scene"
        );
        assert_eq!(
            shadow_auto.triangles, shadow_off.triangles,
            "shadow caster triangles do not include the test cubes"
        );

        // Explicit `On`: the old combined scene comes back and adds exactly
        // the test-scene scene + shadow draws on top of the world draws.
        r.set_test_scene_mode(TestSceneMode::On);
        let rep_on = render_full_frame(&mut r);
        let st_on = r.test_scene_frame_stat();
        assert!(st_on.active);
        assert_eq!(st_on.scene_draws, views * objects);
        assert_eq!(st_on.shadow_draws, views * 2 * objects);
        assert_eq!(
            rep_on.draw_calls,
            rep_world.draw_calls + st_on.scene_draws + st_on.shadow_draws,
            "the forced test scene adds exactly its scene + shadow draws"
        );

        // --- deferred-lite G-buffer pass makes the same selection -----------
        r.set_test_scene_mode(TestSceneMode::Auto);
        r.set_deferred(true).expect("deferred on");
        let rep_def = render_full_frame(&mut r);
        let st_def = r.test_scene_frame_stat();
        assert!(!st_def.active);
        assert_eq!(
            st_def.scene_draws + st_def.shadow_draws + st_def.scene_uniform_writes,
            0,
            "GBuffer pass must not draw or upload the test scene"
        );
        assert_eq!(
            rep_def.draw_calls,
            rep_world.draw_calls + views,
            "deferred adds one lighting draw per view and no test-scene draws"
        );
        r.set_test_scene_mode(TestSceneMode::On);
        render_full_frame(&mut r);
        let st_def_on = r.test_scene_frame_stat();
        assert_eq!(
            st_def_on.scene_draws,
            views * objects,
            "forced On draws the test objects in the GBuffer pass too"
        );
        r.set_deferred(false).expect("deferred off");

        // --- clearing the world brings the test scene back ------------------
        r.set_test_scene_mode(TestSceneMode::Auto);
        r.clear_world();
        assert!(r.test_scene_active(), "clear_world: test scene returns");
        let rep_clear = render_full_frame(&mut r);
        assert_eq!(r.test_scene_frame_stat().scene_draws, views * objects);
        assert_eq!(
            rep_clear.draw_calls, rep_test.draw_calls,
            "clearing the world restores the original test-scene frame"
        );
    }

    // --- plan 62/G1 (62A): Composite reads the secondary views updated in
    //     the same frame ---------------------------------------------------

    /// Submit order of the per-view command buffers for the default views
    /// (`Primary` interval 1, `ScopeLens` 1, `RearView` 2) on frames 0..=3:
    /// every due secondary view runs before Primary, so the Primary Composite
    /// pass samples the image rendered in the same frame (a skipped RearView
    /// keeps its last even-frame image). The present blit stays after all
    /// views and the view indices / GPU mark slots are not permuted.
    #[test]
    fn view_submit_order_puts_secondary_views_before_primary_on_frames_0_to_3() {
        let views = crate::view::default_views((128, 72));
        let active = |f: u64| -> Vec<usize> {
            views
                .iter()
                .enumerate()
                .filter(|(_, v)| v.is_due(f))
                .map(|(i, _)| i)
                .collect()
        };
        assert_eq!(active(0), vec![0, 1, 2], "frame 0: every view is due");
        assert_eq!(active(1), vec![0, 1], "frame 1: RearView (interval 2) skipped");
        assert_eq!(active(2), vec![0, 1, 2]);
        assert_eq!(active(3), vec![0, 1]);
        for f in 0..4u64 {
            let a = active(f);
            let order = view_submit_order(&a);
            let expected: Vec<usize> = a
                .iter()
                .copied()
                .filter(|&vi| vi != 0)
                .chain(a.iter().copied().filter(|&vi| vi == 0))
                .collect();
            assert_eq!(order, expected, "frame {f}");
            assert_eq!(order.len(), a.len(), "frame {f}: every active view once");
            assert_eq!(order.last(), Some(&0), "frame {f}: Primary submitted last");
        }
        // Degenerate active sets: nothing due / Primary only / secondaries only.
        assert_eq!(view_submit_order(&[]), Vec::<usize>::new());
        assert_eq!(view_submit_order(&[0]), vec![0]);
        assert_eq!(view_submit_order(&[1, 2]), vec![1, 2]);
    }

    /// Frame-number colour of the solid world quads ([`solid_quad_world`]):
    /// frames 0..3 render Red / Green / Blue / Yellow into a view.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum QuadColor {
        Red,
        Green,
        Blue,
        Yellow,
    }

    impl QuadColor {
        fn of_frame(f: u64) -> Self {
            match f % 4 {
                0 => QuadColor::Red,
                1 => QuadColor::Green,
                2 => QuadColor::Blue,
                _ => QuadColor::Yellow,
            }
        }

        /// `true` when `px` is this pure colour: only the albedo channels are
        /// set (the default environment light is achromatic).
        fn shows_in(self, px: [u8; 3]) -> bool {
            let [r, g, b] = px;
            match self {
                QuadColor::Red => r >= 20 && g <= 8 && b <= 8,
                QuadColor::Green => g >= 20 && r <= 8 && b <= 8,
                QuadColor::Blue => b >= 20 && r <= 8 && g <= 8,
                QuadColor::Yellow => r >= 20 && g >= 20 && b <= 8,
            }
        }
    }

    /// Five coplanar huge quads in the `z = 0` plane, each with its own solid
    /// colour texture, covering the whole view of a camera on the +Z axis:
    /// batches 0..=3 are the frame colours Red / Green / Blue / Yellow,
    /// batch 4 is Cyan (Primary's own scene). A view changes its entire image
    /// by switching its draw range to another batch.
    fn solid_quad_world() -> (WorldMesh, Vec<WorldTexture>, Vec<MaterialBatch>) {
        let colors: [[u8; 4]; 5] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
        ];
        let mut vertices: Vec<f32> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        for bi in 0..colors.len() {
            let base = (bi * 4) as u32;
            for (x, y, u, v) in [
                (-40.0f32, -40.0f32, 0.0f32, 0.0f32),
                (40.0, -40.0, 1.0, 0.0),
                (40.0, 40.0, 1.0, 1.0),
                (-40.0, 40.0, 0.0, 1.0),
            ] {
                vertices.extend_from_slice(&[
                    x, y, 0.0, // position
                    u, v, // uv
                    0.0, 0.0, 1.0, // normal (faces the +Z camera)
                    0.0, 0.0, // lightmap uv
                ]);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        let textures: Vec<WorldTexture> = colors.iter().map(|&c| solid_texture(c)).collect();
        let batches: Vec<MaterialBatch> = (0..colors.len())
            .map(|bi| MaterialBatch {
                index_start: (bi as u32) * 6,
                index_count: 6,
                texture: bi as u32,
                ..Default::default()
            })
            .collect();
        (WorldMesh { vertices, indices }, textures, batches)
    }

    /// Plan 62/G1: the Primary Composite pass reads the secondary view colour
    /// targets updated in the *same* frame. Every frame switches the
    /// ScopeLens (interval 1) and RearView (interval 2) draw ranges to the
    /// solid-colour batch of its frame number and checks frames 0..=3:
    /// * ScopeLens shows frame `f`'s colour on frame `f` (same-frame update,
    ///   not the previous frame's image);
    /// * RearView shows the last even frame's colour, is skipped on odd
    ///   frames (`rendered == false`) and its target is not rewritten there;
    /// * frame 0 already composites the images rendered in frame 0 (the old
    ///   submit order read the never-written targets and showed black);
    /// * frames without a swapchain present (`frame(None)`, headless / present
    ///   skipped) behave the same.
    /// Matrix: HDR + legacy, forward + deferred, sequential + parallel encode.
    #[test]
    fn composite_reads_secondary_views_updated_in_the_same_frame() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else {
            return;
        };
        let (mesh, textures, batches) = solid_quad_world();
        let range = |bi: u32| WorldDrawRange {
            index_start: bi * 6,
            index_count: 6,
            texture: bi,
        };
        for hdr in [true, false] {
            for deferred in [false, true] {
                for (parallel, missing_pool, inline) in [
                    (false, false, false), (true, false, false),
                    (true, false, true), (true, true, true),
                ] {
                    let mode = format!("hdr={hdr} deferred={deferred} parallel={parallel} missing_pool={missing_pool}");
                    let mut r = Renderer::new(
                        device.clone(),
                        RendererConfig {
                            width: 128,
                            height: 72,
                            surface_format: None,
                            hdr,
                        },
                    )
                    .expect("renderer");
                    // Same +Z camera for every view: the solid quads cover
                    // each view target completely.
                    for v in r.views_mut() {
                        v.camera.position = Vec3::new(0.0, 1.0, 6.0);
                        v.camera.target = Vec3::new(0.0, 1.0, 0.0);
                        v.camera.fov_y_deg = 60.0;
                        v.camera.near = 0.05;
                        v.camera.far = 100.0;
                    }
                    r.set_world_batches(&mesh, &textures, &batches)
                        .expect("upload world");
                    // Primary draws Cyan (batch 4) everywhere: distinct from
                    // every frame colour, so an unwritten secondary target
                    // cannot accidentally match the expected inset colour
                    // (legacy composite blends over the Primary image).
                    r.set_world_view_ranges(0, &[range(4)])
                        .expect("primary range");
                    if deferred {
                        r.set_deferred(true).expect("deferred");
                    }
                    r.set_parallel_encoding(parallel);
                    if inline {
                        r.set_visual_options(DEFAULT_VISUAL_FLAGS | VISUAL_ENCODE_PRIMARY, 60);
                    }
                    if missing_pool {
                        // A failed private pool must never dispatch into the simulation pool.
                        r.encode_pool = None;
                    }
                    for f in 0..4u64 {
                        let scope_color = QuadColor::of_frame(f);
                        let rear_color = QuadColor::of_frame(f & !1);
                        r.set_world_view_ranges(1, &[range(f as u32 % 4)])
                            .expect("scope range");
                        r.set_world_view_ranges(2, &[range((f & !1) as u32 % 4)])
                            .expect("rear range");
                        if parallel {
                            // Start above the adaptive encode threshold so
                            // the parallel branch runs.
                            r.last_draw_hint = 700;
                        }
                        let rep = r.frame(None).expect("frame");
                        let rendered = |id: ViewId| {
                            rep.views
                                .iter()
                                .find(|s| s.id == id)
                                .expect("view stat")
                                .rendered
                        };
                        assert!(rendered(ViewId::PRIMARY), "{mode} f{f}: Primary");
                        assert!(
                            rendered(ViewId::SCOPE_LENS),
                            "{mode} f{f}: ScopeLens (interval 1) every frame"
                        );
                        assert_eq!(
                            rendered(ViewId::REAR_VIEW),
                            f % 2 == 0,
                            "{mode} f{f}: RearView (interval 2) only on even frames"
                        );

                        device.poll(true);
                        let primary = device
                            .read_texture(r.primary_texture())
                            .expect("read primary")
                            .data;
                        assert_eq!(primary.len(), 128 * 72 * 4, "{mode} f{f}");
                        let at = |img: &[u8], w: usize, x: usize, y: usize| -> [u8; 3] {
                            let i = (y * w + x) * 4;
                            [img[i], img[i + 1], img[i + 2]]
                        };
                        // Inset-only pixels of the 128x72 Primary image:
                        // ScopeLens covers x<100 && y>=28, RearView covers
                        // x>=28 && y<44 and is composited after ScopeLens.
                        let scope_px = at(&primary, 128, 12, 55);
                        assert!(
                            scope_color.shows_in(scope_px),
                            "{mode} f{f}: scope inset {scope_px:?} must show {scope_color:?} (same frame)"
                        );
                        let rear_px = at(&primary, 128, 114, 15);
                        assert!(
                            rear_color.shows_in(rear_px),
                            "{mode} f{f}: rear inset {rear_px:?} must show {rear_color:?} (last even frame)"
                        );
                        // Raw view targets: ScopeLens is rewritten every
                        // frame, RearView only on even frames (a rewrite on
                        // an odd frame shows up in its target here).
                        let scope_img = read_view_bytes(&mut r, &device, 1, 0);
                        let scope_tpx = at(&scope_img, 320, 160, 160);
                        assert!(
                            scope_color.shows_in(scope_tpx),
                            "{mode} f{f}: ScopeLens target {scope_tpx:?} must be {scope_color:?}"
                        );
                        let rear_img = read_view_bytes(&mut r, &device, 2, 0);
                        let rear_tpx = at(&rear_img, 320, 160, 90);
                        assert!(
                            rear_color.shows_in(rear_tpx),
                            "{mode} f{f}: RearView target {rear_tpx:?} must stay {rear_color:?}"
                        );
                    }
                }
            }
        }
    }

    /// Delegating RHI device for the plan 68 §7 W1 failure-injection tests:
    /// forwards everything to a real device, fails one `create_texture` /
    /// `create_bind_group` whose label contains the armed substring (one
    /// shot) and can report a synthetic allocator budget.
    struct FaultDevice {
        inner: Arc<dyn Device>,
        fail_texture: std::sync::Mutex<Option<String>>,
        fail_bind_group: std::sync::Mutex<Option<String>>,
        texture_calls: std::sync::atomic::AtomicUsize,
        bind_group_calls: std::sync::atomic::AtomicUsize,
        report: std::sync::Mutex<Option<gwe_rhi::MemoryReport>>,
    }

    impl FaultDevice {
        fn new(inner: Arc<dyn Device>) -> Self {
            Self {
                inner,
                fail_texture: std::sync::Mutex::new(None),
                fail_bind_group: std::sync::Mutex::new(None),
                texture_calls: std::sync::atomic::AtomicUsize::new(0),
                bind_group_calls: std::sync::atomic::AtomicUsize::new(0),
                report: std::sync::Mutex::new(None),
            }
        }

        fn arm_texture_failure(&self, label_part: &str) {
            *self.fail_texture.lock().unwrap() = Some(label_part.to_owned());
        }

        fn arm_bind_group_failure(&self, label_part: &str) {
            *self.fail_bind_group.lock().unwrap() = Some(label_part.to_owned());
        }

        fn set_report(&self, report: Option<gwe_rhi::MemoryReport>) {
            *self.report.lock().unwrap() = report;
        }

        fn texture_calls(&self) -> usize {
            self.texture_calls.load(Ordering::SeqCst)
        }

        fn bind_group_calls(&self) -> usize {
            self.bind_group_calls.load(Ordering::SeqCst)
        }

        fn take_fault(slot: &std::sync::Mutex<Option<String>>, label: &str) -> bool {
            let mut guard = slot.lock().unwrap();
            match guard.as_ref() {
                Some(part) if label.contains(part.as_str()) => {
                    *guard = None;
                    true
                }
                _ => false,
            }
        }
    }

    impl Device for FaultDevice {
        fn adapter_info(&self) -> gwe_rhi::AdapterInfo {
            self.inner.adapter_info()
        }

        fn capabilities(&self) -> gwe_rhi::Capabilities {
            self.inner.capabilities()
        }

        fn create_buffer(&self, desc: &BufferDesc) -> Result<Buffer, RhiError> {
            self.inner.create_buffer(desc)
        }

        fn write_buffer(&self, buffer: &Buffer, offset: u64, data: &[u8]) {
            self.inner.write_buffer(buffer, offset, data)
        }

        fn create_texture(&self, desc: &TextureDesc) -> Result<TextureResource, RhiError> {
            self.texture_calls.fetch_add(1, Ordering::SeqCst);
            if Self::take_fault(&self.fail_texture, &desc.label) {
                return Err(RhiError::Backend(format!(
                    "injected texture failure: {}",
                    desc.label
                )));
            }
            self.inner.create_texture(desc)
        }

        fn create_texture_with_data(
            &self,
            desc: &TextureDesc,
            data: &[u8],
        ) -> Result<TextureResource, RhiError> {
            self.texture_calls.fetch_add(1, Ordering::SeqCst);
            if Self::take_fault(&self.fail_texture, &desc.label) {
                return Err(RhiError::Backend(format!(
                    "injected texture failure: {}",
                    desc.label
                )));
            }
            self.inner.create_texture_with_data(desc, data)
        }

        fn create_texture_with_mips(
            &self,
            desc: &TextureDesc,
            mips: &[TextureMipData<'_>],
        ) -> Result<TextureResource, RhiError> {
            self.texture_calls.fetch_add(1, Ordering::SeqCst);
            if Self::take_fault(&self.fail_texture, &desc.label) {
                return Err(RhiError::Backend(format!(
                    "injected texture failure: {}",
                    desc.label
                )));
            }
            self.inner.create_texture_with_mips(desc, mips)
        }

        fn create_sampler(&self, desc: &SamplerDesc) -> Result<Sampler, RhiError> {
            self.inner.create_sampler(desc)
        }

        fn create_shader(&self, desc: &ShaderDesc) -> Result<Shader, RhiError> {
            self.inner.create_shader(desc)
        }

        fn create_bind_group_layout(
            &self,
            desc: &BindGroupLayoutDesc,
        ) -> Result<BindGroupLayout, RhiError> {
            self.inner.create_bind_group_layout(desc)
        }

        fn create_bind_group(&self, desc: &BindGroupDesc) -> Result<BindGroup, RhiError> {
            self.bind_group_calls.fetch_add(1, Ordering::SeqCst);
            if Self::take_fault(&self.fail_bind_group, &desc.label) {
                return Err(RhiError::Backend(format!(
                    "injected bind group failure: {}",
                    desc.label
                )));
            }
            self.inner.create_bind_group(desc)
        }

        fn create_pipeline(&self, desc: &PipelineDesc) -> Result<Pipeline, RhiError> {
            self.inner.create_pipeline(desc)
        }

        fn begin_encoder(&self, label: &str) -> Result<Box<dyn CommandEncoder>, RhiError> {
            self.inner.begin_encoder(label)
        }

        fn submit(&self, commands: Vec<gwe_rhi::FinishedCommands>) -> Result<(), RhiError> {
            self.inner.submit(commands)
        }

        fn poll(&self, wait: bool) {
            self.inner.poll(wait)
        }

        fn allocator_report(&self) -> Option<gwe_rhi::MemoryReport> {
            if let Some(report) = self.report.lock().unwrap().as_ref() {
                return Some(*report);
            }
            self.inner.allocator_report()
        }

        fn read_texture(&self, texture: &gwe_rhi::Texture) -> Result<gwe_rhi::TextureData, RhiError> {
            self.inner.read_texture(texture)
        }

        fn configure_surface(
            &self,
            surface: &gwe_rhi::Surface,
            width: u32,
            height: u32,
            vsync: bool,
        ) -> Result<Format, RhiError> {
            self.inner.configure_surface(surface, width, height, vsync)
        }

        fn acquire_frame(&self, surface: &gwe_rhi::Surface) -> Result<SurfaceFrame, RhiError> {
            self.inner.acquire_frame(surface)
        }

        fn present(&self, frame: SurfaceFrame) -> Result<(), RhiError> {
            self.inner.present(frame)
        }

        fn pipeline_cache_supported(&self) -> bool {
            self.inner.pipeline_cache_supported()
        }

        fn set_pipeline_cache(&self, blob: Option<&[u8]>) -> bool {
            self.inner.set_pipeline_cache(blob)
        }

        fn pipeline_cache_data(&self) -> Option<Vec<u8>> {
            self.inner.pipeline_cache_data()
        }
    }

    fn fault_test_renderer() -> Option<(Arc<FaultDevice>, Arc<dyn Device>, Renderer)> {
        let device = test_device()?;
        let fault = Arc::new(FaultDevice::new(device));
        let handle: Arc<dyn Device> = fault.clone();
        let renderer = Renderer::new(
            handle.clone(),
            RendererConfig {
                width: 128,
                height: 72,
                surface_format: None,
                hdr: true,
            },
        )
        .ok()?;
        Some((fault, handle, renderer))
    }

    /// Plan 68 §7 W1: a texture creation failure for the second view keeps
    /// the working `xray` configuration effective (no half-built `high` set),
    /// the frame still renders, the status carries the reason and repeating
    /// the same command retries and succeeds.
    #[test]
    fn w1_high_texture_failure_keeps_xray_and_repeat_retries() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_water(true);
        let xray = render_bytes(&mut r, &device, 2);
        assert_eq!(r.water_mode(), WaterMode::Xray);
        // Fail the depth-copy texture of the second view (v1).
        fault.arm_texture_failure("water-depth-copy-v1");
        let err = r
            .set_water_mode(WaterMode::High)
            .expect_err("injected texture failure must surface");
        assert!(
            err.to_string().contains("water-depth-copy-v1"),
            "unexpected error: {err}"
        );
        let st = r.water_status();
        assert_eq!(st.requested, WaterMode::High, "request is recorded");
        assert_eq!(st.effective, WaterMode::Xray, "xray stays effective");
        assert!(st.is_failed(), "failure reason recorded");
        assert!(
            st.error
                .as_deref()
                .is_some_and(|e| e.contains("water-depth-copy-v1")),
            "reason: {:?}",
            st.error
        );
        assert!(!r.water_high_active(), "no half-built high set is active");
        assert_eq!(r.water_high_bytes(), 0);
        // Frames keep rendering through the working xray path, pixel-identical.
        let after_fail = render_bytes(&mut r, &device, 2);
        assert_eq!(after_fail, xray, "fallback renders the xray water path");
        // The same command again retries the preparation and succeeds.
        let textures_before = fault.texture_calls();
        r.set_water_mode(WaterMode::High)
            .expect("repeat after failure retries");
        assert!(
            fault.texture_calls() > textures_before,
            "retry must rebuild the resources"
        );
        let st = r.water_status();
        assert_eq!(st.requested, WaterMode::High);
        assert_eq!(st.effective, WaterMode::High);
        assert!(!st.is_failed(), "reason cleared on success");
        assert!(r.water_high_active());
        assert!(r.water_high_bytes() > 0);
        // An idempotent repeat allocates nothing and changes nothing.
        let tex = fault.texture_calls();
        let bg = fault.bind_group_calls();
        r.set_water_mode(WaterMode::High).expect("idempotent high");
        assert_eq!(fault.texture_calls(), tex, "no texture recreated");
        assert_eq!(fault.bind_group_calls(), bg, "no bind group recreated");
        let high = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&xray, &high) > 100, "high water draws");
        // Back to xray: effective xray, no high resources.
        r.set_water_mode(WaterMode::Xray).expect("xray");
        let st = r.water_status();
        assert_eq!(st.effective, WaterMode::Xray);
        assert!(!st.is_failed());
        assert!(!r.water_high_active() && r.water_high_bytes() == 0);
        assert_eq!(render_bytes(&mut r, &device, 2), xray);
    }

    /// Plan 68 §7 W1: a bind-group creation failure for the second view
    /// leaves no partial set active and never fails the frame.
    #[test]
    fn w1_high_bind_group_failure_keeps_xray_and_repeat_retries() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_water(true);
        let xray = render_bytes(&mut r, &device, 2);
        fault.arm_bind_group_failure("water-high-bg-1");
        let err = r
            .set_water_mode(WaterMode::High)
            .expect_err("injected bind group failure must surface");
        assert!(
            err.to_string().contains("water-high-bg-1"),
            "unexpected error: {err}"
        );
        let st = r.water_status();
        assert_eq!(st.requested, WaterMode::High);
        assert_eq!(st.effective, WaterMode::Xray);
        assert!(st.is_failed());
        assert!(!r.water_high_active() && r.water_high_bytes() == 0);
        // The frame after the failed preparation still renders in xray.
        let frame = r.frame(None);
        assert!(frame.is_ok(), "recoverable failure must not fail the frame: {:?}", frame.err());
        assert_eq!(render_bytes(&mut r, &device, 2), xray);
        // Repeat retries: high becomes effective.
        r.set_water_mode(WaterMode::High)
            .expect("repeat after bind group failure retries");
        assert_eq!(r.water_mode(), WaterMode::High);
        assert!(r.water_high_active());
        assert!(r.water_status().error.is_none());
        let high = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&xray, &high) > 100);
    }

    /// Plan 68 §7 W1: deferred <-> forward switches rebuild the complete set
    /// at the frame boundary; a failed forward-depth allocation falls back to
    /// xray with the reason instead of failing the frame, and repeating the
    /// command restores high.
    #[test]
    fn w1_high_rebinds_recreated_depth_and_skips_unsubmitted_retirements() {
        let _gpu = gpu_test_lock();
        let Some((_fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches).unwrap();
        r.set_water(true);
        r.set_deferred(true).unwrap();
        r.set_water_mode(WaterMode::High).unwrap();
        let _ = render_bytes(&mut r, &device, 2);
        let old = r.water_generation();
        r.set_deferred(true).unwrap();
        assert!(r.water_generation_matches(&old));
        r.set_deferred(false).unwrap();
        r.set_deferred(true).unwrap();
        assert!(!r.water_generation_matches(&old));
        assert!(r.water_status().is_preparing());
        let _ = render_bytes(&mut r, &device, 1);
        assert!(r.water_high_active());
        assert!(!r.water_status().is_preparing());
        r.set_water_mode(WaterMode::Xray).unwrap();
        let retained = r.water_high_retired.len();
        assert!(retained > 0);
        for _ in 0..3 {
            r.set_water_mode(WaterMode::High).unwrap();
            r.set_water_mode(WaterMode::Xray).unwrap();
        }
        assert_eq!(r.water_high_retired.len(), retained);
    }

    #[test]
    fn w1_high_deferred_switch_rebuilds_and_failure_falls_back() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_water(true);
        r.set_water_mode(WaterMode::High).expect("high forward");
        let high_fwd = render_bytes(&mut r, &device, 2);
        assert!(r.water_high_active());
        let fwd_bytes = r.water_high_bytes();
        // Deferred switch: the installed forward set is stale until the next
        // frame boundary (preparing), the old set stays effective until then.
        r.set_deferred(true).expect("deferred on");
        let st = r.water_status();
        assert_eq!(st.effective, WaterMode::High, "old set stays until boundary");
        assert_eq!(st.preparing, Some(WaterMode::High), "rebuild pending");
        assert!(st.is_preparing());
        let high_def = render_bytes(&mut r, &device, 2);
        assert_eq!(r.water_mode(), WaterMode::High);
        assert!(r.water_high_active());
        let def_bytes = r.water_high_bytes();
        assert!(
            def_bytes < fwd_bytes,
            "deferred set has no forward depth targets: {def_bytes} vs {fwd_bytes}"
        );
        assert!(r.water_status().preparing.is_none(), "rebuild done");
        assert!(
            changed_pixels(&high_fwd, &high_def) > 0,
            "deferred and forward high water differ"
        );
        // Forward switch with an injected forward-depth failure for view 1.
        fault.arm_texture_failure("water-forward-depth-v1");
        r.set_deferred(false).expect("forward again");
        let st = r.water_status();
        assert_eq!(st.effective, WaterMode::High, "old set stays until boundary");
        assert_eq!(st.preparing, Some(WaterMode::High));
        let frame = r.frame(None);
        assert!(
            frame.is_ok(),
            "recoverable forward depth failure must not fail the frame: {:?}",
            frame.err()
        );
        let st = r.water_status();
        assert_eq!(st.requested, WaterMode::High);
        assert_eq!(st.effective, WaterMode::Xray, "fell back to xray");
        assert!(st.is_failed());
        assert!(
            st.error
                .as_deref()
                .is_some_and(|e| e.contains("water-forward-depth-v1")),
            "reason: {:?}",
            st.error
        );
        assert!(!r.water_high_active() && r.water_high_bytes() == 0);
        assert!(!r.water_status().is_preparing() || r.water_status().is_failed());
        let xray = render_bytes(&mut r, &device, 2);
        assert!(!xray.is_empty());
        // Repeat the same command: retries the forward set and succeeds.
        r.set_water_mode(WaterMode::High)
            .expect("repeat after switch failure");
        assert_eq!(r.water_mode(), WaterMode::High);
        assert!(r.water_high_active());
        assert_eq!(r.water_high_bytes(), fwd_bytes, "forward set restored");
        let high_fwd_again = render_bytes(&mut r, &device, 2);
        assert!(changed_pixels(&xray, &high_fwd_again) > 100);
    }

    /// Plan 68 §7 W1: a view-size change while a rebuild is pending discards
    /// the stale generation and builds the set for the current sizes; the old
    /// set is retired (not dropped while a frame may still use it).
    #[test]
    fn w1_high_view_size_change_rebuilds_for_the_current_generation() {
        let _gpu = gpu_test_lock();
        let Some((_fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_water(true);
        r.set_water_mode(WaterMode::High).expect("high");
        let _ = render_bytes(&mut r, &device, 2);
        let original_sizes = r.water_generation().sizes;
        let original_bytes = r.water_high_bytes();
        assert!(original_bytes > 0);
        // Simulate a target resize of the second view while high is active:
        // the installed set is stale and the status reports preparing.
        let old_size = original_sizes[1];
        let new_size = (old_size.0 / 2, old_size.1 / 2);
        r.view_targets[1].width = new_size.0;
        r.view_targets[1].height = new_size.1;
        let st = r.water_status();
        assert_eq!(st.effective, WaterMode::High);
        assert_eq!(st.preparing, Some(WaterMode::High), "stale set -> preparing");
        assert!(!st.is_failed());
        // The boundary step rebuilds the complete set for the new sizes.
        r.water_frame_boundary();
        let wh = r.water_high.as_ref().expect("high set rebuilt");
        assert_eq!(wh.generation.sizes, r.water_generation().sizes);
        assert_eq!(wh.generation.sizes[1], new_size, "built for the current size");
        assert_eq!(wh.depth_copies.len(), original_sizes.len());
        assert_eq!(wh.water_bind_groups.len(), original_sizes.len());
        assert_eq!(wh.depth_copy_bind_groups.len(), original_sizes.len());
        assert_eq!(r.water_mode(), WaterMode::High);
        assert!(!r.water_status().is_preparing(), "rebuild committed");
        let expected_delta = 2 * 4
            * ((old_size.0 as u64 * old_size.1 as u64)
                - (new_size.0 as u64 * new_size.1 as u64));
        assert_eq!(
            r.water_high_bytes(),
            original_bytes - expected_delta,
            "depth copy + forward depth follow the new size"
        );
        // The replaced set is retired, not dropped at the boundary that
        // replaced it (one frame of in-flight GPU work).
        assert!(
            !r.water_high_retired.is_empty(),
            "old set retired until a later frame boundary"
        );
        // Restore the size: the next boundary rebuilds back.
        r.view_targets[1].width = old_size.0;
        r.view_targets[1].height = old_size.1;
        r.water_frame_boundary();
        assert_eq!(r.water_high.as_ref().unwrap().generation.sizes, original_sizes);
        assert_eq!(r.water_high_bytes(), original_bytes);
        let _ = render_bytes(&mut r, &device, 2);
    }

    /// Plan 68 §7 W1: with a tight memory budget (old + new set do not fit)
    /// the old high set is dropped for real first (cheap xray configuration)
    /// and the new high set is then built alone.
    #[test]
    fn w1_high_budget_shortage_drops_old_set_before_rebuild() {
        let _gpu = gpu_test_lock();
        let Some((fault, device, mut r)) = fault_test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = water_test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        r.set_water(true);
        r.set_water_mode(WaterMode::High).expect("high");
        let _ = render_bytes(&mut r, &device, 2);
        assert!(r.water_high_active());
        r.water_high_retired.clear();
        // Budget can hold the existing allocations plus one new set, but not
        // the old and the new set together. The rebuild target is the deferred
        // generation (`deferred: true`), so size the budget for that need.
        let forward_gen = r.water_generation();
        assert!(!forward_gen.deferred);
        let deferred_gen = WaterGeneration {
            deferred: true,
            ..forward_gen.clone()
        };
        let need = Renderer::water_high_need_bytes(&deferred_gen);
        let base = 1_000_000u64;
        fault.set_report(Some(gwe_rhi::MemoryReport {
            allocated_bytes: base,
            allocation_count: 1,
            block_count: 1,
            reserved_bytes: None,
            budget_bytes: Some(base + need - 1),
        }));
        assert!(!r.water_budget_allows(need), "budget is tight for two sets");
        // Deferred switch forces a rebuild of the set.
        r.set_deferred(true).expect("deferred on");
        r.water_frame_boundary();
        assert_eq!(r.water_mode(), WaterMode::High, "high rebuilt after drop");
        assert!(r.water_high_active());
        assert!(
            r.water_high_retired.is_empty(),
            "budget path drops the old set immediately instead of retiring it"
        );
        fault.set_report(None);
        let _ = render_bytes(&mut r, &device, 2);
    }

    /// Plan 92 R2 / R3: batch-number range resolution with world generation,
    /// atomic cascade install (a bad cascade rejects the whole set, previous
    /// cascades stay), conservative shadow fallback over the whole world and
    /// generation invalidation on world re-publication.
    #[test]
    fn batch_ranges_resolve_by_generation_and_shadow_cascades_install_atomically() {
        let _gpu = gpu_test_lock();
        let Some((_device, mut r)) = test_renderer() else {
            return;
        };
        let (mesh, textures, batches) = test_world();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world");
        let by_batch: Vec<WorldBatchRange> = batches
            .iter()
            .enumerate()
            .map(|(bi, b)| WorldBatchRange {
                index_start: b.index_start,
                index_count: b.index_count,
                batch: bi as u32,
            })
            .collect();
        // Direct batch resolution: the stored list resolves the batch material
        // and carries the world generation.
        r.set_world_view_batches(0, &by_batch)
            .expect("batch ranges");
        let world = r.world.as_ref().expect("world");
        let generation = world.resolver.generation();
        let list = world.view_ranges[0].as_ref().expect("stored list");
        assert_eq!(list.len(), by_batch.len());
        assert_eq!(list.generation(), generation);
        for i in 0..list.len() {
            let r0 = &list[i];
            let entry = world.resolver.batch(r0.batch).expect("batch");
            assert_eq!(r0.material, entry.material);
        }
        // A range outside its batch / unknown batch is rejected and the
        // previous list survives intact.
        for bad in [
            WorldBatchRange {
                index_start: 0,
                index_count: 6,
                batch: 99,
            },
            WorldBatchRange {
                index_start: 0,
                index_count: 12,
                batch: 0,
            },
        ] {
            assert!(
                r.set_world_view_batches(0, &[bad]).is_err(),
                "bad range {bad:?} must be rejected"
            );
        }
        assert_eq!(
            r.world.as_ref().unwrap().view_ranges[0]
                .as_ref()
                .unwrap()
                .len(),
            by_batch.len()
        );
        // Atomic cascade install: a bad second cascade rejects the whole set
        // and keeps the previous cascades (no mixed old/new lists).
        r.set_world_shadow_cascades(0, &[by_batch.clone(), by_batch.clone()])
            .expect("cascade set");
        let bad = vec![WorldBatchRange {
            index_start: 0,
            index_count: 6,
            batch: 99,
        }];
        assert!(r
            .set_world_shadow_cascades(0, &[by_batch.clone(), bad])
            .is_err());
        let kept: Vec<usize> = (0..2)
            .map(|c| {
                r.world.as_ref().unwrap().shadow_ranges[0][c]
                    .as_ref()
                    .map(|l| l.len())
                    .unwrap_or(0)
            })
            .collect();
        assert_eq!(kept, vec![by_batch.len(), by_batch.len()]);
        // The conservative shadow fallback draws the whole opaque world, not
        // the camera view's visible range list.
        r.set_shadows(ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 2,
            ..ShadowSettings::default()
        });
        r.clear_world_shadow_ranges_view(0);
        r.clear_world_view_ranges(0);
        let full = r.view_shadow_counts(0);
        r.set_world_view_batches(0, &by_batch[..1])
            .expect("one batch view");
        let restricted = r.view_shadow_counts(0);
        assert_eq!(
            restricted, full,
            "without per-cascade lists the shadow fallback uses all opaque world batches"
        );
        assert!(full.0 > 0);
        // Re-publishing the world bumps the generation and drops the stored
        // lists (lists of an older generation are never drawn).
        let gen_before = r.world.as_ref().unwrap().resolver.generation();
        r.set_world_batches(&mesh, &textures, &batches)
            .expect("upload world again");
        let world = r.world.as_ref().unwrap();
        assert_eq!(world.resolver.generation(), gen_before + 1);
        assert!(world.view_ranges[0].is_none());
        assert!(world.shadow_ranges[0].iter().all(|s| s.is_none()));
    }
}

struct WaterRetirement {
    frame: u64,
    done: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl WaterRetirement {
    fn ready(&self, now: u64) -> bool {
        match &self.done {
            Some(done) => done.load(std::sync::atomic::Ordering::Acquire),
            None => now.saturating_sub(self.frame) >= 2,
        }
    }
}

#[test]
fn w1_high_completion_overrides_cpu_frame_age() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    let done = Arc::new(AtomicBool::new(false));
    let marker = WaterRetirement { frame: 3, done: Some(done.clone()) };
    assert!(!marker.ready(99));
    done.store(true, Ordering::Release);
    assert!(marker.ready(99));
    let fallback = WaterRetirement { frame: 3, done: None };
    assert!(!fallback.ready(4));
    assert!(fallback.ready(5));
}

mod crowd_hiz;
