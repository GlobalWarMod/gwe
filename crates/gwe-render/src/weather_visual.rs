//! Weather visual features v2 (plan 38 §2): height fog, wet surfaces and the
//! second rain layer with wind gusts.
//!
//! Pure CPU settings + reference math shared with the canonical WGSL
//! (`shaders/gwe/env.wgsl`, `world.wgsl`, `world_gbuffer.wgsl`, `lighting.wgsl`,
//! `sky.wgsl`). Every feature defaults **off**; [`WeatherVisualSettings::default`]
//! leaves the frame bit-identical to a renderer without the system.
//!
//! * **Height fog** — analytic exponential height fog integrated along the
//!   view ray (density `density` at `base_height` 1/m, exponential `falloff`
//!   1/m, height profile clamped to `base_height..=top_height`) plus a
//!   Henyey-Greenstein sun in-scattering term. Uses `far_plane` as the
//!   distance clamp when positive. When enabled it replaces the legacy
//!   per-view-depth exponential fog (`Environment::fog_density`) in the world
//!   / deferred lighting / sky shaders; when disabled those shaders run the
//!   exact legacy formula.
//! * **Wet surfaces** — a `0..=1` wetness factor darkens the albedo,
//!   increases gloss and the Blinn-Phong specular weight and adds a subtle
//!   animated world-space ripple normal. Applied identically in the forward
//!   world shader and the deferred G-buffer shader (lighting reads the
//!   stored wet albedo / gloss / normal / specular weight).
//! * **Second rain layer + gusts** — the CPU rain cloud is split into a near
//!   layer and a thinner, longer, wider-distributed far veil (all in one
//!   vertex buffer, still one draw call per view) and an optional periodic
//!   wind gust envelope modulates speed, opacity and slant.
//!
//! The per-frame `EnvironmentUniform` grows from 4 to 9 `vec4` (64 -> 144
//! bytes): the original 4 `vec4` keep their layout, the 5 appended `vec4`
//! carry wetness/time, height fog, fog colour, sun-scatter colour and phase
//! parameters. Disabled features pack zeros there.

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::environment::Environment;
use crate::renderer::{
    RainSettings, RAIN_DROP_LENGTH, RAIN_DROP_WIDTH, RAIN_SOURCE_OFFSET, RAIN_SOURCE_RADIUS,
};
use crate::shadow::TonemapSettings;

pub(crate) const DYNAMIC_COVER_START: usize = ATMOSPHERE_START + crate::atmosphere::FLOATS;
/// Size of the shared environment uniform (`EnvironmentUniform` in WGSL):
/// Weather prefix, torch pose, light count and two vec4 per point light.
/// Surface parameters follow the lamps, then the sky LUT and moving rain cover.
pub const ENV_UNIFORM_BYTES: u64 = (DYNAMIC_COVER_START + crate::rain_cover::DYNAMIC_FLOATS) as u64 * 4;
pub(crate) const ATMOSPHERE_START: usize = 48 + 8 * MAX_INDOOR_LAMPS + 4;
pub(crate) const MAX_INDOOR_LAMPS: usize = 32;
/// Floats in the environment uniform.
pub const ENV_UNIFORM_FLOATS: usize = ENV_UNIFORM_BYTES as usize / 4;

/// Wet-surface albedo darkening at full wetness (WGSL `WET_ALBEDO_DARKEN`):
/// `albedo *= 1 - WET_ALBEDO_DARKEN * wetness` (= 0.85 at wetness 1).
pub const WET_ALBEDO_DARKEN: f32 = 0.15;
/// Gloss gain at full wetness (WGSL `WET_GLOSS_GAIN`):
/// `gloss *= 1 + WET_GLOSS_GAIN * wetness`, clamped to `1..=256`.
pub const WET_GLOSS_GAIN: f32 = 1.5;
/// Blinn-Phong specular weight added at full wetness (WGSL `WET_SPEC_ADD`).
pub const WET_SPEC_ADD: f32 = 0.55;
/// World-space ripple normal amplitude at full wetness (WGSL `WET_RIPPLE`).
pub const WET_RIPPLE: f32 = 0.06;
/// Direction cosine below which the height-fog integral uses the horizontal
/// approximation (WGSL `HEIGHT_FOG_EPS`).
pub const HEIGHT_FOG_EPS: f32 = 1e-3;
/// Maximum optical depth the shader integrates (clamps `exp(-tau)` safely;
/// WGSL `80.0`).
pub const HEIGHT_FOG_MAX_TAU: f32 = 80.0;
/// Distance the sky shader integrates height fog along when no `far_plane`
/// is supplied (`far_plane <= 0`), in metres.
pub const SKY_FOG_DISTANCE: f32 = 1000.0;
/// Capacity of the per-view rain vertex / index buffers with the second
/// layer enabled: `2500 * 1.2 = 3000` quads (the two layers together never
/// exceed this; the single-layer path still uses at most
/// [`crate::renderer::RAIN_MAX_QUADS`]).
pub const RAIN_TWO_LAYER_MAX_QUADS: usize = 3000;
/// Fraction of the base rain quad count given to the near (large streak)
/// layer when the second layer is enabled.
pub const RAIN_NEAR_FRACTION: f32 = 0.65;
/// Extra fraction of the base rain quad count given to the far veil layer
/// (so the two-layer total is `~1.2x` the single-layer count).
pub const RAIN_FAR_FRACTION: f32 = 0.55;
/// Hash seed offset for the far-layer streaks (independent of the near
/// layer's `rain_hash(i, k)` stream).
const RAIN_FAR_SEED: u32 = 0x8000;
/// Far-layer gust speed modulation at full gust factor (`+30 %`).
const GUST_SPEED_GAIN: f32 = 0.30;
/// Far/near gust opacity modulation at full gust factor (`+35 %`).
const GUST_ALPHA_GAIN: f32 = 0.35;
/// Gust slant modulation at full gust factor (degrees added to the wind
/// pitch).
const GUST_TILT_DEG: f32 = 9.0;

/// Analytic height-fog parameters (plan 38 §2).
///
/// Density profile: `sigma(y) = density * exp(-falloff * (clamp(y, base,
/// top) - base))` (1/m). Below `base_height` the density is constant
/// `density`; above `top_height` it stays at the floor value
/// `density * exp(-falloff * (top - base))`. Default is disabled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightFogSettings {
    /// Master switch. `false` (default) keeps the legacy exponential fog
    /// (`Environment::fog_density`) with zero shader cost.
    pub enabled: bool,
    /// Extinction coefficient at `base_height` in 1/m (clamped `0..=1`).
    pub density: f32,
    /// Exponential height falloff in 1/m (clamped `0..=10`); `0` = uniform
    /// density `density` at every height.
    pub falloff: f32,
    /// Reference / start height in metres (`y <= base_height` has the full
    /// `density`).
    pub base_height: f32,
    /// Maximum height clamp in metres (`top_height >= base_height`); above
    /// it the density stays at the floor value.
    pub top_height: f32,
    /// Linear RGB ambient fog colour (in-scatter toward `color`).
    pub color: [f32; 3],
    /// Linear RGB colour of the sun in-scattering term.
    pub sun_scatter_color: [f32; 3],
    /// Sun in-scattering strength (`0` = no sun glow in the fog).
    pub sun_scatter_intensity: f32,
    /// Henyey-Greenstein anisotropy `g` clamped to `-0.95..=0.95` (`0` =
    /// isotropic phase 1.0, positive = forward scattering toward the sun).
    pub anisotropy: f32,
    /// Weather `far_plane` in metres: when `> 0` clamps the ray distance the
    /// fog is integrated over (also used for the sky background). `0` = no
    /// clamp (sky uses [`SKY_FOG_DISTANCE`]).
    pub far_plane: f32,
}

impl Default for HeightFogSettings {
    /// Disabled, sensible storm-fog defaults ready for `enabled = true`.
    fn default() -> Self {
        Self {
            enabled: false,
            density: 0.004,
            falloff: 0.12,
            base_height: 0.0,
            top_height: 300.0,
            color: [0.55, 0.62, 0.70],
            sun_scatter_color: [1.0, 0.93, 0.78],
            sun_scatter_intensity: 0.6,
            anisotropy: 0.6,
            far_plane: 0.0,
        }
    }
}

impl HeightFogSettings {
    /// Clamps every field into a sane range (non-finite floats fall back to
    /// the default of that field).
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let clean = |v: f32, def: f32| if v.is_finite() { v } else { def };
        let color = |c: [f32; 3], def: [f32; 3]| -> [f32; 3] {
            [
                clean(c[0], def[0]).clamp(0.0, 8.0),
                clean(c[1], def[1]).clamp(0.0, 8.0),
                clean(c[2], def[2]).clamp(0.0, 8.0),
            ]
        };
        let base = clean(self.base_height, d.base_height).clamp(-1000.0, 5000.0);
        let top = clean(self.top_height, d.top_height).clamp(base, 10000.0);
        let far_raw = clean(self.far_plane, 0.0);
        let far = if far_raw <= 0.0 {
            0.0
        } else {
            far_raw.clamp(1.0, 1_000_000.0)
        };
        Self {
            enabled: self.enabled,
            density: clean(self.density, d.density).clamp(0.0, 1.0),
            falloff: clean(self.falloff, d.falloff).clamp(0.0, 10.0),
            base_height: base,
            top_height: top,
            color: color(self.color, d.color),
            sun_scatter_color: color(self.sun_scatter_color, d.sun_scatter_color),
            sun_scatter_intensity: clean(self.sun_scatter_intensity, d.sun_scatter_intensity)
                .clamp(0.0, 8.0),
            anisotropy: clean(self.anisotropy, d.anisotropy).clamp(-0.95, 0.95),
            far_plane: far,
        }
    }
}

/// All weather-visual v2 settings in one struct (plan 38 §2). Defaults are
/// off (`fog.enabled = false`, `wetness = 0`, `rain_layers = 1`,
/// `wind_gust_factor = 0`): the frame is bit-identical to a renderer built
/// without this module.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherVisualSettings {
    /// Analytic height fog (replaces the legacy exponential fog when
    /// enabled).
    pub fog: HeightFogSettings,
    /// Wet-surface factor `0..=1` (`0` = dry, the default). Applies the
    /// albedo darkening, gloss / specular boost and ripple normal of
    /// `world.wgsl` / `world_gbuffer.wgsl`.
    pub wetness: f32,
    /// Rain layer count: `1` (default, legacy single layer) or `2` (near
    /// streaks + far thin veil).
    pub rain_layers: u8,
    /// Length multiplier of the far rain streaks (`2.0` = twice as long).
    pub rain_far_length_scale: f32,
    /// Width multiplier of the far rain streaks (`0.4` = thinner).
    pub rain_far_width_scale: f32,
    /// Opacity multiplier of the far rain veil (`0.35` = translucent).
    pub rain_far_opacity: f32,
    /// Fall speed multiplier of the far rain streaks.
    pub rain_far_speed_scale: f32,
    /// Wind gust strength `0..=1` (`0` = no gusts, the default). Modulates
    /// rain fall speed, opacity and slant periodically.
    pub wind_gust_factor: f32,
    /// Gust period in seconds (clamped `0.25..=60`).
    pub wind_gust_period: f32,
}

impl Default for WeatherVisualSettings {
    fn default() -> Self {
        Self {
            fog: HeightFogSettings::default(),
            wetness: 0.0,
            rain_layers: 1,
            rain_far_length_scale: 2.0,
            rain_far_width_scale: 0.4,
            rain_far_opacity: 0.35,
            rain_far_speed_scale: 0.85,
            wind_gust_factor: 0.0,
            wind_gust_period: 4.0,
        }
    }
}

impl WeatherVisualSettings {
    /// Clamps every field into its documented range; non-finite floats fall
    /// back to the default of that field.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let clean = |v: f32, def: f32| if v.is_finite() { v } else { def };
        Self {
            fog: self.fog.sanitized(),
            wetness: clean(self.wetness, d.wetness).clamp(0.0, 1.0),
            rain_layers: self.rain_layers.clamp(1, 2),
            rain_far_length_scale: clean(self.rain_far_length_scale, d.rain_far_length_scale)
                .clamp(0.25, 8.0),
            rain_far_width_scale: clean(self.rain_far_width_scale, d.rain_far_width_scale)
                .clamp(0.05, 2.0),
            rain_far_opacity: clean(self.rain_far_opacity, d.rain_far_opacity).clamp(0.0, 1.0),
            rain_far_speed_scale: clean(self.rain_far_speed_scale, d.rain_far_speed_scale)
                .clamp(0.1, 4.0),
            wind_gust_factor: clean(self.wind_gust_factor, d.wind_gust_factor).clamp(0.0, 1.0),
            wind_gust_period: clean(self.wind_gust_period, d.wind_gust_period).clamp(0.25, 60.0),
        }
    }

    /// `true` when any weather-visual feature is enabled (the environment
    /// uniform then carries non-zero extended fields / is refreshed per
    /// frame).
    pub fn active(&self) -> bool {
        self.fog.enabled
            || self.wetness > 0.0
            || self.rain_layers >= 2
            || self.wind_gust_factor > 0.0
    }

    /// `true` when the extended environment uniform fields are non-zero
    /// (wetness or height fog active).
    pub fn affects_env(&self) -> bool {
        self.fog.enabled || self.wetness > 0.0
    }
}

// ---------------------------------------------------------------------------
// Height fog reference math (mirrors `env.wgsl` bit-for-bit in operations)
// ---------------------------------------------------------------------------

/// Antiderivative `G(y)` of the clamped exponential height profile:
/// `dG/dy = density * exp(-falloff * (clamp(y, base, top) - base))`.
/// `integral over y0..y1 = G(y1) - G(y0)`.
pub fn height_fog_antiderivative(fh: HeightFogSettings, y: f32) -> f32 {
    let density = fh.density.max(0.0);
    let falloff = fh.falloff.max(0.0);
    let base = fh.base_height;
    let top = fh.top_height.max(base);
    if falloff <= 1e-6 {
        return density * y;
    }
    if y <= base {
        return density * (y - base);
    }
    if y <= top {
        return density * (1.0 - (-falloff * (y - base)).exp()) / falloff;
    }
    let span = density * (1.0 - (-falloff * (top - base)).exp()) / falloff;
    span + density * (-falloff * (top - base)).exp() * (y - top)
}

/// Analytic optical depth of the height fog along a ray from height `cam_y`
/// with unit direction vertical component `dir_y` over `distance` metres
/// (same formula as `height_fog_optical_depth` in `env.wgsl`).
pub fn height_fog_optical_depth(
    fh: HeightFogSettings,
    cam_y: f32,
    dir_y: f32,
    distance: f32,
) -> f32 {
    let density = fh.density.max(0.0);
    let falloff = fh.falloff.max(0.0);
    let dist = distance.max(0.0);
    if density <= 0.0 || dist <= 0.0 {
        return 0.0;
    }
    if falloff <= 1e-6 {
        return density * dist;
    }
    if dir_y.abs() < HEIGHT_FOG_EPS {
        let base = fh.base_height;
        let top = fh.top_height.max(base);
        let yc = cam_y.clamp(base, top);
        return density * (-falloff * (yc - base)).exp() * dist;
    }
    let y0 = cam_y;
    let y1 = cam_y + dir_y * dist;
    let g0 = height_fog_antiderivative(fh, y0);
    let g1 = height_fog_antiderivative(fh, y1);
    ((g1 - g0) / dir_y).max(0.0)
}

/// Transmittance `exp(-tau)` of the height fog (`tau` clamped to
/// `0..=HEIGHT_FOG_MAX_TAU` like the shader).
pub fn height_fog_transmittance(
    fh: HeightFogSettings,
    cam_y: f32,
    dir_y: f32,
    distance: f32,
) -> f32 {
    let tau = height_fog_optical_depth(fh, cam_y, dir_y, distance).clamp(0.0, HEIGHT_FOG_MAX_TAU);
    (-tau).exp()
}

/// Normalized Henyey-Greenstein phase function (`1.0` when isotropic `g = 0`,
/// forward-peaked toward `cos_theta = 1` for positive `g`). Matches
/// `height_fog_phase` in `env.wgsl`.
pub fn henyey_greenstein_phase(cos_theta: f32, anisotropy: f32) -> f32 {
    let g = anisotropy.clamp(-0.95, 0.95);
    let c = cos_theta.clamp(-1.0, 1.0);
    let denom = (1.0 + g * g - 2.0 * g * c).max(1e-4);
    (1.0 - g * g) / denom.powf(1.5)
}

/// CPU reference of `height_fog_mix` (`env.wgsl`): mixes `color` toward the
/// height-fog colour plus sun in-scattering over `distance` metres along the
/// unit `view_dir` from a camera at height `cam_y` (using `sun_dir` for the
/// phase term and the `fog` settings).
pub fn height_fog_mix_cpu(
    color: [f32; 3],
    fog: HeightFogSettings,
    cam_y: f32,
    view_dir: [f32; 3],
    distance: f32,
    sun_dir: [f32; 3],
) -> [f32; 3] {
    let dist = if fog.far_plane > 0.0 {
        distance.max(0.0).min(fog.far_plane)
    } else {
        distance.max(0.0)
    };
    let dir_y = view_dir[1];
    let tau = height_fog_optical_depth(fog, cam_y, dir_y, dist);
    let trans = (-tau.clamp(0.0, HEIGHT_FOG_MAX_TAU)).exp();
    let amount = 1.0 - trans;
    let sl = (sun_dir[0] * sun_dir[0] + sun_dir[1] * sun_dir[1] + sun_dir[2] * sun_dir[2]).sqrt();
    let sun = if sl > 1e-6 {
        [sun_dir[0] / sl, sun_dir[1] / sl, sun_dir[2] / sl]
    } else {
        [0.0, 1.0, 0.0]
    };
    let cos = (view_dir[0] * sun[0] + view_dir[1] * sun[1] + view_dir[2] * sun[2]).clamp(-1.0, 1.0);
    let phase = henyey_greenstein_phase(cos, fog.anisotropy);
    let sun_vis = smoothstep(-0.08, 0.12, sun[1]);
    let scatter = fog.sun_scatter_intensity * phase * sun_vis;
    let mut out = [0.0f32; 3];
    for k in 0..3 {
        let fog_col = fog.color[k] + fog.sun_scatter_color[k] * scatter;
        out[k] = color[k] * trans + fog_col * amount;
    }
    out
}

/// Smoothstep matching the WGSL builtin for `edge0 < edge1`.
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

// ---------------------------------------------------------------------------
// Wet surface reference math (mirrors the WGSL helpers in `env.wgsl`)
// ---------------------------------------------------------------------------

/// Move toward the rainfall equilibrium at a rate measured in simulation seconds.
pub(crate) fn step_puddle_level(previous: f32, target: f32, dt: f32, seconds: f32) -> f32 {
    if seconds <= 0.0 {
        return target;
    }
    let step = dt.max(0.0) / seconds;
    previous + (target - previous).clamp(-step, step)
}

/// Albedo multiplier for a wetness factor: `1 - WET_ALBEDO_DARKEN * wetness`
/// (`1.0` dry, `0.85` at full wetness).
pub fn wet_albedo_factor(wetness: f32) -> f32 {
    let w = if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    1.0 - w * WET_ALBEDO_DARKEN
}

/// Gloss exponent after wetting: `clamp(gloss * (1 + WET_GLOSS_GAIN *
/// wetness), 1, 256)`.
pub fn wet_gloss(gloss: f32, wetness: f32) -> f32 {
    let w = if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let g = if gloss.is_finite() { gloss } else { 1.0 };
    (g * (1.0 + w * WET_GLOSS_GAIN)).clamp(1.0, 256.0)
}

/// Blinn-Phong specular weight after wetting: `spec + WET_SPEC_ADD * wetness`.
pub fn wet_spec_weight(spec: f32, wetness: f32) -> f32 {
    let w = if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let s = if spec.is_finite() { spec } else { 0.0 };
    s + w * WET_SPEC_ADD
}

/// World-space ripple gradient in XZ (matches `wet_ripple` in `env.wgsl`).
pub fn wet_ripple(world_x: f32, world_z: f32, time: f32) -> [f32; 2] {
    let a = (world_x * 7.5 + time * 6.0).sin() * (world_z * 5.5 - time * 4.0).cos();
    let b = ((world_x + world_z) * 4.0 - time * 5.0).sin();
    [a * 0.6 + b * 0.4, a * 0.35 - b * 0.5]
}

/// Perturbs a world-space normal for a wet surface (`wet_normal` in
/// `env.wgsl`): `normalize(n + (ripple.x, 0, ripple.y) * wetness * WET_RIPPLE)`.
pub fn wet_normal(n: [f32; 3], world_pos: [f32; 3], time: f32, wetness: f32) -> [f32; 3] {
    let w = if wetness.is_finite() {
        wetness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if w <= 0.0 {
        return n;
    }
    let r = wet_ripple(world_pos[0], world_pos[2], time);
    let amp = w * WET_RIPPLE;
    let mut v = [n[0] + r[0] * amp, n[1], n[2] + r[1] * amp];
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        v = [v[0] / len, v[1] / len, v[2] / len];
    }
    v
}

// ---------------------------------------------------------------------------
// Rain layers + wind gusts
// ---------------------------------------------------------------------------

/// Splits the base rain quad count ([`crate::renderer::rain_quad_count`])
/// into `(near, far)` quads. One layer returns `(base, 0)` (the legacy
/// buffer); two layers give ~65 % to the near layer and add ~55 % for the
/// far veil, capped at [`RAIN_TWO_LAYER_MAX_QUADS`].
pub fn rain_layer_quads(base_quads: u32, layers: u8) -> (u32, u32) {
    if base_quads == 0 {
        return (0, 0);
    }
    if layers < 2 {
        return (base_quads, 0);
    }
    let near = ((base_quads as f32) * RAIN_NEAR_FRACTION).round() as u32;
    let far = ((base_quads as f32) * RAIN_FAR_FRACTION).round() as u32;
    let cap = RAIN_TWO_LAYER_MAX_QUADS as u32;
    let near = near.min(cap);
    let far = far.min(cap - near);
    (near, far)
}

/// Periodic gust envelope in `0..=1` (starts at 0 at `time = 0`, peaks at
/// half a `period`, smooth cosine). Non-finite / non-positive period yields
/// `0.0`.
pub fn wind_gust_envelope(time: f32, period: f32) -> f32 {
    if !time.is_finite() || !period.is_finite() || period <= 0.0 {
        return 0.0;
    }
    let phi = (time / period) * TAU;
    0.5 * (1.0 - phi.cos())
}

/// Effective gust strength `factor * envelope` in `0..=factor`; `factor <= 0`
/// (the default) is an exact `0.0` (no vertex change).
pub fn wind_gust(time: f32, factor: f32, period: f32) -> f32 {
    if !factor.is_finite() || factor <= 0.0 {
        return 0.0;
    }
    factor.clamp(0.0, 1.0) * wind_gust_envelope(time, period)
}

/// Deterministic hash of a rain item index (`0..=1`), identical to
/// `rain_hash` in `renderer.rs`.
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

/// Parameters of one rain layer.
struct LayerParams {
    seed: u32,
    quads: u32,
    radius: f32,
    length: f32,
    width: f32,
    speed_scale: f32,
    opacity: f32,
}

/// Appends one rain layer's camera-facing streak quads to `out`
/// (`pos.xyz`, `uv`, `color.rgba`; [`crate::renderer::RAIN_VERTEX_FLOATS`]
/// floats per vertex). Same math as the legacy `build_rain_vertices`, plus
/// optional gust modulation (speed / opacity / slant) and per-layer
/// dimensions.
fn push_rain_layer(
    out: &mut Vec<f32>,
    cam: [f32; 3],
    time: f32,
    s: &RainSettings,
    p: &LayerParams,
    gust: f32,
) {
    if p.quads == 0 {
        return;
    }
    let density = s.density.clamp(0.0, 1.0);
    let factor_visual = density / 2.0 + 0.5;
    let streak = p.length * factor_visual;
    let fall_distance = RAIN_SOURCE_OFFSET * 1.25;
    let wind_heading = s.wind_direction.to_radians();
    let k = (s.wind_velocity.max(0.0) / 20.0).clamp(0.0, 1.0);
    let speed_scale = 1.0 + GUST_SPEED_GAIN * gust;
    let alpha_scale = 1.0 + GUST_ALPHA_GAIN * gust;
    let tilt_extra = GUST_TILT_DEG.to_radians() * gust;
    let base_pitch = 10f32.to_radians() * k + tilt_extra - FRAC_PI_2;
    let cone = 3f32.to_radians();
    let color = [
        if s.color[0].is_finite() { s.color[0].max(0.0) } else { 1.0 },
        if s.color[1].is_finite() { s.color[1].max(0.0) } else { 1.0 },
        if s.color[2].is_finite() { s.color[2].max(0.0) } else { 1.0 },
        (factor_visual * p.opacity * alpha_scale).min(1.0),
    ];
    out.reserve(p.quads as usize * 4 * crate::renderer::RAIN_VERTEX_FLOATS);
    const UV: [[f32; 8]; 2] = [
        [0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0],
        [1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0],
    ];
    for q in 0..p.quads {
        let i = q + p.seed;
        let angle = rain_hash(i, 1) * TAU;
        let dist = rain_hash(i, 2).sqrt() * p.radius;
        let x = dist * angle.cos();
        let z = dist * angle.sin();
        let heading = wind_heading + (rain_hash(i, 3) * 2.0 - 1.0) * cone;
        let pitch = base_pitch + (rain_hash(i, 4) * 2.0 - 1.0) * cone;
        let cp = pitch.cos();
        let d = [cp * heading.cos(), pitch.sin(), cp * heading.sin()];
        let speed = (40.0 + 40.0 * rain_hash(i, 5)) * p.speed_scale * speed_scale;
        let birth = [
            cam[0] + x - d[0] * RAIN_SOURCE_OFFSET,
            cam[1] + RAIN_SOURCE_OFFSET,
            cam[2] + z - d[2] * RAIN_SOURCE_OFFSET,
        ];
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
        let sl = (side[0] * side[0] + side[1] * side[1] + side[2] * side[2])
            .sqrt()
            .max(1e-6);
        let w = p.width / sl;
        let side = [side[0] * w, side[1] * w, side[2] * w];
        let uv = &UV[if rain_hash(i, 7) > 0.5 { 1 } else { 0 }];
        let corners = [
            [trail[0] - side[0], trail[1] - side[1], trail[2] - side[2]],
            [trail[0] + side[0], trail[1] + side[1], trail[2] + side[2]],
            [head[0] - side[0], head[1] - side[1], head[2] - side[2]],
            [head[0] + side[0], head[1] + side[1], head[2] + side[2]],
        ];
        for (c, pt) in corners.iter().enumerate() {
            out.extend_from_slice(&[
                pt[0], pt[1], pt[2], uv[c * 2], uv[c * 2 + 1], color[0], color[1], color[2], color[3],
            ]);
        }
    }
}

/// Builds one frame of rain vertices honoring [`WeatherVisualSettings`]
/// (`rain_layers` 1|2 + wind gusts). With `rain_layers <= 1` and
/// `wind_gust_factor == 0` (the defaults) it calls the legacy
/// [`crate::renderer::build_rain_vertices`] directly, so the vertex buffer is
/// bit-identical to the pre-v2 rain. Returns the number of quads written
/// (`near + far`, `0` when nothing is drawn).
pub fn build_rain_vertices_visual(
    out: &mut Vec<f32>,
    base_quads: u32,
    cam: [f32; 3],
    time: f32,
    s: &RainSettings,
    v: &WeatherVisualSettings,
) -> u32 {
    let vis = v.sanitized();
    out.clear();
    if base_quads == 0 || !s.density.is_finite() || s.density <= 1e-4 || !time.is_finite() {
        return 0;
    }
    if vis.rain_layers < 2 && vis.wind_gust_factor <= 0.0 {
        // Legacy path: byte-identical vertices.
        crate::renderer::build_rain_vertices(out, base_quads, cam, time, s);
        return base_quads;
    }
    let (near, far) = rain_layer_quads(base_quads, vis.rain_layers);
    let gust = wind_gust(time, vis.wind_gust_factor, vis.wind_gust_period);
    push_rain_layer(
        out,
        cam,
        time,
        s,
        &LayerParams {
            seed: 0,
            quads: near,
            radius: RAIN_SOURCE_RADIUS,
            length: RAIN_DROP_LENGTH,
            width: RAIN_DROP_WIDTH,
            speed_scale: 1.0,
            opacity: 1.0,
        },
        gust,
    );
    if far > 0 {
        push_rain_layer(
            out,
            cam,
            time,
            s,
            &LayerParams {
                seed: RAIN_FAR_SEED,
                quads: far,
                radius: RAIN_SOURCE_RADIUS * 2.2,
                length: RAIN_DROP_LENGTH * vis.rain_far_length_scale,
                width: RAIN_DROP_WIDTH * vis.rain_far_width_scale,
                speed_scale: vis.rain_far_speed_scale,
                opacity: vis.rain_far_opacity,
            },
            gust,
        );
    }
    near + far
}

// ---------------------------------------------------------------------------
// Environment uniform packing
// ---------------------------------------------------------------------------

/// Packs the environment prefix (36 floats): the historical 16 floats from
/// [`crate::shadow::pack_environment_with_tonemap`] followed by the weather
/// visual fields:
/// * `visual` = `(wetness, time, height_fog_enabled, 0)` — all zero when dry
///   and height fog is off;
/// * `fog_height` = `(density, falloff, base_height, top_height)`;
/// * `fog_color_h` = height-fog ambient colour `rgb + 0`;
/// * `fog_sun` = sun-scatter colour `rgb + intensity`;
/// * `fog_phase` = `(anisotropy, far_plane, 0, 0)`.
///
/// With default settings the appended 80 bytes are exactly zero, so the
/// disabled path is byte-identical to the old 64-byte uniform.
pub fn pack_env_uniform(
    env: &Environment,
    tonemap: &TonemapSettings,
    visual: &WeatherVisualSettings,
    time: f32,
) -> [f32; ENV_UNIFORM_FLOATS] {
    let mut out = [0.0f32; ENV_UNIFORM_FLOATS];
    let base = crate::shadow::pack_environment_with_tonemap(env, tonemap);
    out[..16].copy_from_slice(&base);
    let v = visual.sanitized();
    let w = if v.wetness > 0.0 { v.wetness } else { 0.0 };
    if w > 0.0 {
        out[16] = w;
        out[17] = if time.is_finite() && time >= 0.0 {
            time
        } else {
            0.0
        };
    }
    if v.fog.enabled {
        out[18] = 1.0;
        out[20] = v.fog.density;
        out[21] = v.fog.falloff;
        out[22] = v.fog.base_height;
        out[23] = v.fog.top_height;
        out[24..27].copy_from_slice(&v.fog.color);
        out[28..31].copy_from_slice(&v.fog.sun_scatter_color);
        out[31] = v.fog.sun_scatter_intensity;
        out[32] = v.fog.anisotropy;
        out[33] = v.fog.far_plane;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::build_rain_vertices;

    fn storm_fog() -> HeightFogSettings {
        HeightFogSettings {
            enabled: true,
            density: 0.05,
            falloff: 0.1,
            base_height: 0.0,
            top_height: 200.0,
            color: [0.5, 0.6, 0.7],
            sun_scatter_color: [1.0, 0.9, 0.8],
            sun_scatter_intensity: 0.8,
            anisotropy: 0.5,
            far_plane: 100.0,
        }
    }

    #[test]
    fn defaults_are_off_and_pack_zero_tail() {
        let v = WeatherVisualSettings::default();
        assert!(!v.fog.enabled);
        assert_eq!(v.wetness, 0.0);
        assert_eq!(v.rain_layers, 1);
        assert_eq!(v.wind_gust_factor, 0.0);
        assert!(!v.active());
        assert!(!v.affects_env());
        let env = Environment::default();
        let tm = TonemapSettings::default();
        let packed = pack_env_uniform(&env, &tm, &v, 12.0);
        assert_eq!(packed.len(), 48 + 32 * 8 + 4 + 72 * 4 + 4 + 8 * 16);
        assert_eq!(
            &packed[..16],
            &crate::shadow::pack_environment_with_tonemap(&env, &tm)[..],
            "historical environment prefix stays bit-identical"
        );
        assert!(
            packed[16..].iter().all(|f| *f == 0.0),
            "disabled weather visual must pack exact zeros: {:?}",
            &packed[16..]
        );
    }

    #[test]
    fn sanitize_clamps_every_field_and_recovers_non_finite() {
        let bad = WeatherVisualSettings {
            fog: HeightFogSettings {
                enabled: true,
                density: f32::INFINITY,
                falloff: -3.0,
                base_height: f32::NAN,
                top_height: 10.0,
                color: [f32::NAN, -1.0, 100.0],
                sun_scatter_color: [2.0, f32::INFINITY, 99.0],
                sun_scatter_intensity: 100.0,
                anisotropy: 5.0,
                far_plane: -4.0,
            },
            wetness: 7.0,
            rain_layers: 0,
            rain_far_length_scale: 100.0,
            rain_far_width_scale: f32::NAN,
            rain_far_opacity: 4.0,
            rain_far_speed_scale: 0.0,
            wind_gust_factor: 3.0,
            wind_gust_period: 0.0,
        }
        .sanitized();
        let d = WeatherVisualSettings::default();
        assert!(bad.fog.enabled);
        assert_eq!(bad.fog.density, d.fog.density, "NaN/inf -> default density");
        assert_eq!(bad.fog.falloff, 0.0, "negative falloff clamps to 0");
        assert_eq!(bad.fog.base_height, d.fog.base_height);
        assert_eq!(bad.fog.top_height, 10.0, "top above the default base stays");
        assert_eq!(bad.fog.color, [d.fog.color[0], 0.0, 8.0]);
        assert_eq!(bad.fog.sun_scatter_color, [2.0, d.fog.sun_scatter_color[1], 8.0]);
        assert_eq!(bad.fog.sun_scatter_intensity, 8.0);
        assert_eq!(bad.fog.anisotropy, 0.95);
        assert_eq!(bad.fog.far_plane, 0.0, "negative far plane disables the clamp");
        assert_eq!(bad.wetness, 1.0);
        assert_eq!(bad.rain_layers, 1);
        assert_eq!(bad.rain_far_length_scale, 8.0);
        assert!((bad.rain_far_width_scale - d.rain_far_width_scale).abs() < 1e-6);
        assert_eq!(bad.rain_far_opacity, 1.0);
        assert_eq!(bad.rain_far_speed_scale, 0.1);
        assert_eq!(bad.wind_gust_factor, 1.0);
        assert_eq!(bad.wind_gust_period, 0.25);

        // top_height below base_height clamps up to base.
        let clamped_top = HeightFogSettings {
            base_height: 50.0,
            top_height: 10.0,
            ..HeightFogSettings::default()
        }
        .sanitized();
        assert_eq!(clamped_top.top_height, 50.0);
        // layers clamp to 1..=2 and small far plane clamps to 1 m.
        assert_eq!(WeatherVisualSettings { rain_layers: 9, ..d }.sanitized().rain_layers, 2);
        assert_eq!(
            HeightFogSettings { far_plane: 0.01, ..d.fog }.sanitized().far_plane,
            1.0
        );
    }

    #[test]
    fn height_fog_analytic_matches_closed_form() {
        // Vertical ray down from y=10 to y=0, base 0, no top clamp:
        // integral_0^10 d * exp(-b y) dy = d * (1 - exp(-b*10)) / b.
        let fh = HeightFogSettings {
            density: 0.05,
            falloff: 0.1,
            base_height: 0.0,
            top_height: 500.0,
            ..storm_fog()
        };
        let tau = height_fog_optical_depth(fh, 10.0, -1.0, 10.0);
        let expect = 0.05 * (1.0 - (-0.1f32 * 10.0).exp()) / 0.1;
        assert!((tau - expect).abs() < 1e-6, "tau {tau} vs {expect}");

        // Upward ray from y=0 to y=10 gives the same column integral.
        let up = height_fog_optical_depth(fh, 0.0, 1.0, 10.0);
        assert!((up - expect).abs() < 1e-6, "upward tau {up} vs {expect}");

        // Horizontal ray at 3 m: sigma(3) * distance.
        let sigma3 = 0.05 * (-0.1f32 * 3.0).exp();
        let horiz = height_fog_optical_depth(fh, 3.0, 0.0, 20.0);
        assert!((horiz - sigma3 * 20.0).abs() < 1e-6);
        // Small vertical component below HEIGHT_FOG_EPS uses the horizontal approx.
        let near_horiz = height_fog_optical_depth(fh, 3.0, 0.0005, 20.0);
        assert!((near_horiz - horiz).abs() < 1e-5);

        // Below base_height the density is constant `density`.
        let below = height_fog_optical_depth(fh, -5.0, 0.0, 4.0);
        assert!((below - 0.05 * 4.0).abs() < 1e-6);

        // Above top_height the density stays at the floor value.
        let floor = 0.05 * (-0.1f32 * (50.0 - 0.0)).exp();
        let above = HeightFogSettings {
            base_height: 0.0,
            top_height: 50.0,
            ..fh
        };
        let tau_high = height_fog_optical_depth(above, 100.0, 0.0, 10.0);
        assert!((tau_high - floor * 10.0).abs() < 1e-6, "floor tau {tau_high}");

        // Crossing the top clamp along a vertical ray equals the analytic sum:
        // 0..50 exponential integral + 50..60 floor.
        let cross = height_fog_optical_depth(above, 0.0, 1.0, 60.0);
        let expect_cross = 0.05 * (1.0 - (-0.1f32 * 50.0).exp()) / 0.1 + floor * 10.0;
        assert!((cross - expect_cross).abs() < 1e-5, "cross {cross} vs {expect_cross}");

        // Zero falloff: uniform density.
        let uniform = HeightFogSettings {
            falloff: 0.0,
            ..fh
        };
        assert!((height_fog_optical_depth(uniform, 7.0, -0.5, 30.0) - 0.05 * 30.0).abs() < 1e-6);

        // Falloff thins the fog with camera height: high camera sees less.
        let low_cam = height_fog_optical_depth(fh, 1.0, 0.0, 50.0);
        let high_cam = height_fog_optical_depth(fh, 30.0, 0.0, 50.0);
        assert!(high_cam < low_cam, "higher camera must see thinner fog ({high_cam} < {low_cam})");

        // Transmittance stays in (0, 1].
        let t = height_fog_transmittance(fh, 10.0, -1.0, 10.0);
        assert!(t > 0.0 && t < 1.0);
        assert!((t - (-expect).exp()).abs() < 1e-6);
    }

    #[test]
    fn height_fog_mix_blends_color_and_sun_phase() {
        let mut fog = storm_fog();
        fog.sun_scatter_intensity = 0.0;
        // Looking straight down at the ground through thick fog: tends to the fog color.
        let dim = height_fog_mix_cpu([0.0, 0.0, 0.0], fog, 0.0, [0.0, -1.0, 0.0], 1.0, [0.0, 1.0, 0.0]);
        let t = (-height_fog_optical_depth(fog, 0.0, -1.0, 1.0)).exp();
        for k in 0..3 {
            let expect = fog.color[k] * (1.0 - t);
            assert!((dim[k] - expect).abs() < 1e-6, "channel {k}: {} vs {expect}", dim[k]);
        }
        // Sun scatter adds brightness when looking toward the sun.
        fog.sun_scatter_intensity = 1.0;
        let toward = height_fog_mix_cpu([0.0; 3], fog, 0.0, [0.0, 1.0, 0.0], 10.0, [0.0, 1.0, 0.0]);
        let away = height_fog_mix_cpu([0.0; 3], fog, 0.0, [0.0, -1.0, 0.0], 10.0, [0.0, 1.0, 0.0]);
        assert!(toward[0] > away[0], "forward scattering toward the sun is brighter");
        // far_plane clamps the distance: fog beyond far_plane is ignored.
        let far = HeightFogSettings { far_plane: 10.0, ..fog };
        let clamped = height_fog_mix_cpu([0.0; 3], far, 0.0, [0.0, 0.0, 1.0], 500.0, [0.0, 1.0, 0.0]);
        let at_far = height_fog_mix_cpu([0.0; 3], fog, 0.0, [0.0, 0.0, 1.0], 10.0, [0.0, 1.0, 0.0]);
        assert!((clamped[0] - at_far[0]).abs() < 1e-6);
    }

    #[test]
    fn henyey_greenstein_limits_and_anisotropy() {
        for c in [-1.0, -0.5, 0.0, 0.5, 1.0] {
            assert!((henyey_greenstein_phase(c, 0.0) - 1.0).abs() < 1e-6);
        }
        let fwd = henyey_greenstein_phase(1.0, 0.6);
        let back = henyey_greenstein_phase(-1.0, 0.6);
        assert!(fwd > 1.0 && back < 1.0 && fwd > back);
        // Negative anisotropy mirrors forward/backward.
        assert!(
            (henyey_greenstein_phase(1.0, -0.6) - back).abs() < 1e-4,
            "g -> -g swaps forward and backward"
        );
        // Clamped anisotropy.
        assert!(henyey_greenstein_phase(1.0, 9.0).is_finite());
    }

    #[test]
    fn puddles_fill_and_evaporate_at_independent_rates() {
        let quarter = step_puddle_level(0.0, 1.0, 3.0, 12.0);
        assert_eq!(quarter, 0.25);
        let full = step_puddle_level(quarter, 1.0, 9.0, 12.0);
        assert_eq!(full, 1.0);
        let half = step_puddle_level(full, 0.0, 22.5, 45.0);
        assert_eq!(half, 0.5);
        let split = (0..5).fold(full, |level, _| step_puddle_level(level, 0.0, 4.5, 45.0));
        assert!((split - half).abs() < 1e-6);
        assert_eq!(step_puddle_level(half, 0.0, 30.0, 45.0), 0.0);
        assert_eq!(step_puddle_level(half, 0.35, 30.0, 45.0), 0.35);
        assert_eq!(step_puddle_level(half, 0.0, 0.0, 0.0), 0.0);
    }

    #[test]
    fn wetness_mapping_darkens_and_boosts_specular() {
        assert_eq!(wet_albedo_factor(0.0), 1.0);
        assert!((wet_albedo_factor(1.0) - 0.85).abs() < 1e-6, "x0.85 at full wetness");
        assert!((wet_albedo_factor(0.5) - 0.925).abs() < 1e-6);
        assert_eq!(wet_albedo_factor(f32::NAN), 1.0);
        assert_eq!(wet_albedo_factor(5.0), 0.85, "wetness clamps to 1");
        assert_eq!(wet_gloss(100.0, 0.0), 100.0);
        assert_eq!(wet_gloss(100.0, 1.0), 250.0);
        assert_eq!(wet_gloss(200.0, 1.0), 256.0, "gloss caps at 256");
        assert_eq!(wet_spec_weight(0.0, 0.0), 0.0);
        assert!((wet_spec_weight(0.0, 1.0) - WET_SPEC_ADD).abs() < 1e-6);
        assert!((wet_spec_weight(0.27, 0.5) - (0.27 + WET_SPEC_ADD * 0.5)).abs() < 1e-6);
        // Ripple: zero wetness keeps the normal, wet perturbs and normalizes.
        let n = [0.0, 0.0, 1.0];
        assert_eq!(wet_normal(n, [1.0, 0.0, 2.0], 0.7, 0.0), n);
        let wn = wet_normal(n, [1.2, 0.0, -0.7], 1.3, 1.0);
        let len = (wn[0] * wn[0] + wn[1] * wn[1] + wn[2] * wn[2]).sqrt();
        assert!((len - 1.0).abs() < 1e-5);
        assert!(wn[0] != 0.0 || wn[2] != 0.0, "wet ripple perturbs the normal");
        let wn2 = wet_normal(n, [1.2, 0.0, -0.7], 2.6, 1.0);
        assert_ne!(wn, wn2, "ripple animates with time");
    }

    #[test]
    fn rain_layers_split_and_cap() {
        assert_eq!(rain_layer_quads(0, 1), (0, 0));
        assert_eq!(rain_layer_quads(0, 2), (0, 0));
        assert_eq!(rain_layer_quads(2312, 1), (2312, 0));
        let (n1, f1) = rain_layer_quads(2312, 2);
        assert!(f1 > 0, "second layer gets quads");
        assert_eq!(n1 + f1, 2775);
        assert!(n1 + f1 > 2312, "two layers add quads ({n1}+{f1} vs 2312)");
        let (n_max, f_max) = rain_layer_quads(2500, 2);
        assert_eq!(n_max + f_max, RAIN_TWO_LAYER_MAX_QUADS as u32);
        // Cap is never exceeded even for absurd base counts.
        let (nc, fc) = rain_layer_quads(9999, 2);
        assert!(nc + fc <= RAIN_TWO_LAYER_MAX_QUADS as u32);
        let (n85, f85) = rain_layer_quads(crate::renderer::rain_quad_count(0.85), 2);
        assert_eq!((n85, f85), (n1, f1));
    }

    #[test]
    fn rain_visual_defaults_match_legacy_and_layers_add_vertices() {
        let rain = RainSettings {
            enabled: true,
            density: 0.85,
            color: [0.62, 0.66, 0.76],
            wind_velocity: 20.0,
            wind_direction: 30.0,
        };
        let cam = [10.0, 2.0, -5.0];
        let base_quads = crate::renderer::rain_quad_count(rain.density);
        let mut legacy = Vec::new();
        build_rain_vertices(&mut legacy, base_quads, cam, 1.5, &rain);
        let mut with_defaults = Vec::new();
        let written =
            build_rain_vertices_visual(&mut with_defaults, base_quads, cam, 1.5, &rain, &WeatherVisualSettings::default());
        assert_eq!(written, base_quads);
        assert_eq!(with_defaults, legacy, "defaults must keep the legacy rain buffer bit-identical");

        // Two layers: more quads, deterministic per time, far layer thinner/translucent.
        let two = WeatherVisualSettings {
            rain_layers: 2,
            ..WeatherVisualSettings::default()
        };
        let mut layered = Vec::new();
        let total = build_rain_vertices_visual(&mut layered, base_quads, cam, 1.5, &rain, &two);
        let expect_total = rain_layer_quads(base_quads, 2);
        assert_eq!(total, expect_total.0 + expect_total.1);
        assert!(total > base_quads);
        assert_eq!(
            layered.len(),
            total as usize * 4 * crate::renderer::RAIN_VERTEX_FLOATS
        );
        let near_verts = expect_total.0 as usize * 4 * crate::renderer::RAIN_VERTEX_FLOATS;
        assert_eq!(&layered[..near_verts], &legacy[..near_verts], "near layer unchanged");
        // Far layer alpha is lower than the near layer's.
        let near_alpha = legacy[8];
        let far_alpha = layered[near_verts + 8];
        assert!((near_alpha - 0.925).abs() < 1e-6);
        assert!((far_alpha - 0.925 * 0.35).abs() < 1e-5, "far alpha {far_alpha}");
        // Same time -> identical vertices.
        let mut again = Vec::new();
        build_rain_vertices_visual(&mut again, base_quads, cam, 1.5, &rain, &two);
        assert_eq!(layered, again, "rain vertices are a pure function of time");
        // Later time moves the far layer too.
        let mut later = Vec::new();
        build_rain_vertices_visual(&mut later, base_quads, cam, 1.9, &rain, &two);
        assert!(later[near_verts..] != layered[near_verts..]);
    }

    #[test]
    fn wind_gust_is_periodic_deterministic_and_zero_by_default() {
        assert_eq!(wind_gust_envelope(0.0, 4.0), 0.0);
        assert_eq!(wind_gust_envelope(2.0, 4.0), 1.0);
        assert_eq!(wind_gust_envelope(4.0, 4.0), 0.0);
        assert!((wind_gust(1.0, 0.8, 4.0) - wind_gust(5.0, 0.8, 4.0)).abs() < 1e-5);
        assert_eq!(wind_gust(3.0, 0.0, 4.0), 0.0);
        assert_eq!(wind_gust(f32::NAN, 0.8, 4.0), 0.0);
        let g = wind_gust(1.0, 0.8, 4.0);
        assert!(g > 0.0 && g <= 0.8);

        let rain = RainSettings {
            enabled: true,
            density: 0.85,
            color: [1.0, 1.0, 1.0],
            wind_velocity: 12.0,
            wind_direction: 0.0,
        };
        let cam = [0.0, 2.0, 0.0];
        let base_quads = crate::renderer::rain_quad_count(rain.density);
        let gusty = WeatherVisualSettings {
            wind_gust_factor: 0.8,
            wind_gust_period: 4.0,
            ..WeatherVisualSettings::default()
        };
        let mut plain = Vec::new();
        build_rain_vertices(&mut plain, base_quads, cam, 1.0, &rain);
        let mut a = Vec::new();
        let mut b = Vec::new();
        build_rain_vertices_visual(&mut a, base_quads, cam, 1.0, &rain, &gusty);
        build_rain_vertices_visual(&mut b, base_quads, cam, 1.0, &rain, &gusty);
        assert_eq!(a, b, "gusts are deterministic at a fixed time");
        assert_ne!(a, plain, "gust at peak changes the streaks");
        // The gust envelope repeats every `wind_gust_period`; the streak
        // positions differ with the clock, so compare the envelope itself.
        let g1 = wind_gust(1.0, 0.8, 4.0);
        let g5 = wind_gust(5.0, 0.8, 4.0);
        assert!((g1 - g5).abs() < 1e-5, "gust envelope is periodic ({g1} vs {g5})");
        assert!(g1 > 0.0 && g1 < 0.8);
        // At the zero of the envelope the gusty buffer equals the plain one
        // (t = 0 starts at envelope 0).
        let mut z = Vec::new();
        build_rain_vertices_visual(&mut z, base_quads, cam, 0.0, &rain, &gusty);
        let mut z_plain = Vec::new();
        build_rain_vertices(&mut z_plain, base_quads, cam, 0.0, &rain);
        assert_eq!(z, z_plain, "zero gust envelope is an exact no-op");
    }

    #[test]
    fn pack_env_uniform_fills_extended_slots_when_enabled() {
        let env = Environment {
            fog_color: [0.2, 0.3, 0.4],
            fog_density: 0.01,
            ..Environment::default()
        };
        let tm = TonemapSettings::default();
        let mut vis = WeatherVisualSettings::default();
        vis.fog = storm_fog();
        vis.wetness = 0.6;
        let p = pack_env_uniform(&env, &tm, &vis, 3.5);
        assert_eq!(p[16], 0.6, "wetness");
        assert_eq!(p[17], 3.5, "time");
        assert_eq!(p[18], 1.0, "height fog flag");
        assert_eq!(&p[20..24], &[0.05, 0.1, 0.0, 200.0]);
        assert_eq!(&p[24..27], &[0.5, 0.6, 0.7]);
        assert_eq!(&p[28..32], &[1.0, 0.9, 0.8, 0.8]);
        assert_eq!(&p[32..34], &[0.5, 100.0]);
        // Wetness only: fog slots stay zero.
        let dry_fog_off = pack_env_uniform(
            &env,
            &tm,
            &WeatherVisualSettings {
                wetness: 0.25,
                ..WeatherVisualSettings::default()
            },
            1.0,
        );
        assert_eq!(&dry_fog_off[16..18], &[0.25, 1.0]);
        assert!(dry_fog_off[18..].iter().all(|f| *f == 0.0));
    }
}
