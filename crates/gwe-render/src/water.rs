//! Own water implementation ("GWE water v2", `--water high`).
//!
//! Separate from the Wave 20B X-Ray port (`water_wgsl` in `shaders.rs`):
//! this module holds the mode selector, the pure parameter/optics helpers
//! (unit-tested on the CPU) and the extra WGSL sources:
//!
//! * [`water_high_wgsl`] — the `high` water surface shader: three normal-map
//!   scroll taps, three analytic capillary waves driven by weather wind +
//!   rain, Schlick Fresnel (`F0 = 0.02`), roughness-damped sky reflection,
//!   normalised Blinn-Phong sun glint, depth-based absorption / shoreline
//!   fade / foam from the linear depth copy, distance fog;
//! * [`water_depth_copy_wgsl`] — the cheap full-screen pass that converts
//!   the scene `Depth32Float` into linear view depth in an `R32Float` copy
//!   (depth cannot be sampled while it is a pass attachment).
//!
//! The `xray` mode keeps the old shader untouched (default).

use crate::shaders::{ENV_STRUCT, SKY_SAMPLING};

/// Water shader mode (`--water xray|high`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WaterMode {
    /// Wave 20B port of the X-Ray `water_soft` shader (default: keeps the
    /// default screenshots / parity unchanged).
    #[default]
    Xray,
    /// GWE water v2: wind waves, Schlick Fresnel, sun glint, soft depth
    /// (absorption / shoreline fade / foam).
    High,
}

impl WaterMode {
    /// Parses a CLI value (`xray`, `low` = `xray`, `high`).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "xray" | "low" => Some(WaterMode::Xray),
            "high" => Some(WaterMode::High),
            _ => None,
        }
    }

    /// Canonical CLI name.
    pub fn as_str(self) -> &'static str {
        match self {
            WaterMode::Xray => "xray",
            WaterMode::High => "high",
        }
    }

    pub fn is_high(self) -> bool {
        matches!(self, WaterMode::High)
    }
}

/// Floats of the per-frame `WaterUniform` (8 `vec4` = 128 bytes ≤ 256 budget).
pub const WATER_UNIFORM_FLOATS: usize = 32;
/// Size in bytes of the per-frame `WaterUniform`.
pub const WATER_UNIFORM_BYTES: u64 = (WATER_UNIFORM_FLOATS * 4) as u64;
/// Size of the per-view depth-copy uniform (`view_proj` + `inv_view_proj`).
pub const WATER_DEPTH_UNIFORM_BYTES: u64 = 128;

/// Fresnel reflectance at normal incidence for water (Schlick `F0`).
pub const WATER_F0: f32 = 0.02;

/// Wave / surface parameters derived from the weather (`rain`, wind) and
/// `water_intensity`; also uploaded to the shader (`WaterUniform.wave` and
/// `misc`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterWaveParams {
    /// Effective surface wind (m/s): weather `wind_velocity` plus a calm-air
    /// ripple floor and the rain contribution.
    pub wind_speed: f32,
    /// Wind direction in world XZ (unit vector, `cos`/`sin` of
    /// `wind_direction`; `(1, 0)` for a missing/zero direction).
    pub wind_dir: [f32; 2],
    /// Capillary / wave gradient amplitude multiplier (calm ~0.2, storm ~1).
    pub amplitude: f32,
    /// Surface roughness `0..1`: damps reflection, widens the sun glint.
    pub roughness: f32,
    /// Foam amount `0..1` (wind crests + rain).
    pub foam: f32,
    /// Absorption scale (`water_intensity`, clamped to a sane range).
    pub absorb_scale: f32,
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// Derives the `high` water surface parameters from the weather inputs.
///
/// * `wind_velocity` — weather `wind_velocity` (m/s); clamped `0..=40`.
/// * `wind_direction` — weather `wind_direction` (degrees).
/// * `rain_density` — weather `rain_density` (clamped `0..=1`).
/// * `water_intensity` — weather `water_intensity` (default `1.0`).
pub fn water_wave_params(
    wind_velocity: f32,
    wind_direction: f32,
    rain_density: f32,
    water_intensity: f32,
) -> WaterWaveParams {
    let wind = finite_or(wind_velocity, 0.0).clamp(0.0, 40.0);
    let rain = finite_or(rain_density, 0.0).clamp(0.0, 1.0);
    // Calm air still has a small capillary ripple; rain whips the surface.
    let wind_speed = wind + 1.5 + 8.0 * rain;
    let dir_rad = finite_or(wind_direction, 0.0).to_radians();
    let mut wind_dir = [dir_rad.cos(), dir_rad.sin()];
    if wind <= 1e-3 && rain <= 1e-3 {
        // No weather wind: keep a fixed deterministic ripple direction.
        wind_dir = [0.8, 0.6];
    }
    let amplitude = (0.18 + 0.028 * wind_speed).clamp(0.18, 1.1);
    let roughness = (0.12 + 0.03 * wind_speed + 0.25 * rain).clamp(0.0, 1.0);
    let wind_foam = ((wind - 9.0) / 14.0).clamp(0.0, 1.0);
    let foam = (wind_foam * 0.8 + rain * 0.9).clamp(0.0, 1.0);
    let absorb_scale = finite_or(water_intensity, 1.0).clamp(0.05, 4.0);
    WaterWaveParams {
        wind_speed,
        wind_dir,
        amplitude,
        roughness,
        foam,
        absorb_scale,
    }
}

/// Schlick Fresnel: `F = F0 + (1 - F0) * (1 - cos)^5`.
pub fn fresnel_schlick(cos_theta: f32, f0: f32) -> f32 {
    let c = cos_theta.clamp(0.0, 1.0);
    let m = 1.0 - c;
    f0 + (1.0 - f0) * m * m * m * m * m
}

/// RGB absorption per metre of the water column (red is absorbed fastest:
/// shallow water looks turquoise, deep water dark blue-green).
pub const WATER_ABSORPTION_RGB: [f32; 3] = [0.55, 0.16, 0.11];

/// Exponential transmittance `exp(-thickness * absorption * scale)`.
pub fn water_transmittance(thickness_m: f32, absorb_scale: f32) -> [f32; 3] {
    let t = finite_or(thickness_m, 0.0).max(0.0);
    let s = finite_or(absorb_scale, 1.0).max(0.0);
    [
        (-t * WATER_ABSORPTION_RGB[0] * s).exp(),
        (-t * WATER_ABSORPTION_RGB[1] * s).exp(),
        (-t * WATER_ABSORPTION_RGB[2] * s).exp(),
    ]
}

/// Body opacity from the water column thickness: transparent at the shore,
/// opaque from a few metres of depth (`1 - exp(-0.55 * thickness)`).
pub fn water_depth_opacity(thickness_m: f32) -> f32 {
    let t = finite_or(thickness_m, 0.0).max(0.0);
    (1.0 - (-t * 0.55).exp()).clamp(0.0, 1.0)
}

/// Shoreline alpha fade: `0` where the water meets geometry, `1` from 9 cm
/// of thickness on.
pub fn water_shoreline_fade(thickness_m: f32) -> f32 {
    let t = finite_or(thickness_m, 0.0).max(0.0);
    let x = (t / 0.09).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Places a fragment of the `water_high_wgsl` shader: the template with the
/// shared environment / sky blocks and the HDR or legacy `finish_color`.
pub fn water_high_wgsl(hdr: bool) -> String {
    let finish_body = if hdr {
        "return c;"
    } else {
        "return tonemap_color(c, env);"
    };
    let finish = format!(
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {{\n    {finish_body}\n}}\n"
    );
    WATER_HIGH_TEMPLATE
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", &finish)
        .replace("__SKY_SAMPLING__", SKY_SAMPLING)
}

/// Depth-copy pass (linear scene depth -> `R32Float`).
pub fn water_depth_copy_wgsl() -> String {
    WATER_DEPTH_COPY_TEMPLATE.to_string()
}

const WATER_DEPTH_COPY_TEMPLATE: &str = r#"
struct DepthCopyUniform {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> dc: DepthCopyUniform;
@group(0) @binding(1) var scene_depth: texture_depth_2d;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var out: VsOut;
    out.clip = vec4<f32>(pts[vi], 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(pos.xy);
    let dims = vec2<f32>(textureDimensions(scene_depth));
    let d = textureLoad(scene_depth, coord, 0);
    // Sky / untouched pixels (depth 1.0) keep a huge linear depth.
    var linear = 1.0e6;
    if (d < 0.999999) {
        let uv = pos.xy / max(dims, vec2<f32>(1.0, 1.0));
        let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
        let pw = dc.inv_view_proj * vec4<f32>(ndc, d, 1.0);
        let w = select(1.0, pw.w, abs(pw.w) > 1e-6);
        let world = pw.xyz / w;
        // Clip-space w of the perspective projection is the view depth.
        linear = (dc.view_proj * vec4<f32>(world, 1.0)).w;
    }
    return vec4<f32>(max(linear, 0.0), 0.0, 0.0, 1.0);
}
"#;

const WATER_HIGH_TEMPLATE: &str = r#"
struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
// Layout shared with the `xray` water shader (`shaders::WATER_TEMPLATE`),
// 8 `vec4` = 128 bytes:
//   params   = (time, rain_density, sky_cube_bound, water_intensity)
//   misc     = (sky_rotation, wind_speed, wind_dir_x, wind_dir_z)
//   zenith   = (rgb, horizon_exponent)
//   horizon  = (rgb, haze)
//   ground   = (rgb, unused)
//   sky_color= (rgb, unused)
//   wave     = (amplitude, roughness, foam, absorb_scale)
//   extra    = reserved
struct WaterUniform {
    params: vec4<f32>,
    misc: vec4<f32>,
    zenith: vec4<f32>,
    horizon: vec4<f32>,
    ground: vec4<f32>,
    sky_color: vec4<f32>,
    wave: vec4<f32>,
    extra: vec4<f32>,
};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;
@group(3) @binding(0) var<uniform> water: WaterUniform;
@group(3) @binding(1) var sky_tex: texture_2d<f32>;
@group(3) @binding(2) var sky_sampler: sampler;
@group(3) @binding(3) var nmap_tex: texture_2d<f32>;
@group(3) @binding(4) var nmap_sampler: sampler;
// Linear scene depth copy (`R32Float`, `textureLoad` only): the view depth
// of whatever opaque geometry is behind this water pixel.
@group(3) @binding(5) var depth_tex: texture_2d<f32>;
__ENV__
__FINISH__
__SKY_SAMPLING__
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) lm_uv: vec2<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
};
struct FsIn {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = world.xyz;
    return out;
}

// `watermove.h` `watermove_tc`: scrolling offset of one normal-map tap.
fn water_uv(base: vec2<f32>, p: vec2<f32>, amp: f32, time: f32) -> vec2<f32> {
    let wave = vec2<f32>(0.2111, 0.2333) * amp;
    let angle = time * 0.1 + dot(p, wave);
    return base + amp * vec2<f32>(sin(angle), cos(angle));
}

// Reflected sky: the weather cube map atlas when bound, else the analytic
// gradient of the current sky settings (same model as the `xray` shader).
fn water_sky(dir: vec3<f32>) -> vec3<f32> {
    let y = dir.y;
    let zenith = water.zenith.rgb;
    let horizon = water.horizon.rgb;
    let ground = water.ground.rgb;
    let haze = clamp(exp(-max(y, 0.0) * 8.0) * water.horizon.w, 0.0, 1.0) * 0.35;
    var c: vec3<f32>;
    if (water.params.z > 0.5) {
        let d = sky_rot_y(dir, -water.misc.x);
        let raw = textureSample(sky_tex, sky_sampler, sky_cube_uv(d)).rgb;
        let cube = pow(max(raw, vec3<f32>(0.0, 0.0, 0.0)), vec3<f32>(2.2, 2.2, 2.2));
        c = cube * water.sky_color.rgb;
    } else {
        let t = pow(clamp(y, 0.0, 1.0), max(water.zenith.w, 0.05));
        c = mix(horizon, zenith, t);
    }
    c = mix(c, horizon, haze);
    if (y < 0.0) {
        let below = clamp(-y * 6.0, 0.0, 1.0);
        c = mix(horizon, ground, below);
    }
    return c;
}

// Analytic capillary waves: gradient (d/dx, d/dz) of three sinusoidal
// surface height waves travelling with the wind. Deep-water dispersion
// w = sqrt(g * k) fixes the angular speeds (deterministic in `time`).
// Each coefficient is the wave steepness (height * wavenumber): real
// capillary ripples stay around 0.03..0.15. The earlier values (0.62/0.30/0.12
// multiplied by k) were slopes of 3..4, i.e. 70-degree normal tilt, which
// turned the coherent sky reflection into a periodic bright/dark mosaic.
// `footprint` (world metres per pixel from `fwidth(p)`) band-limits every
// wave: a wave fades out before its wavelength drops under ~2 pixels.
fn capillary_gradient(p: vec2<f32>, t: f32, wd: vec2<f32>, amp: f32, footprint: f32) -> vec2<f32> {
    var g = vec2<f32>(0.0, 0.0);
    // Dominant wind ripple: wavelength 1.30 m, rotated +15 deg from the wind.
    let d0 = vec2<f32>(wd.x * 0.966 - wd.y * 0.259, wd.x * 0.259 + wd.y * 0.966);
    let aa0 = 1.0 - smoothstep(0.32, 0.65, footprint);
    g = g + d0 * (0.15 * aa0 * cos(dot(d0, p) * 4.833 + t * 6.88));
    // Cross chop: wavelength 0.57 m, rotated -55 deg.
    let d1 = vec2<f32>(wd.x * 0.574 + wd.y * 0.819, -wd.x * 0.819 + wd.y * 0.574);
    let aa1 = 1.0 - smoothstep(0.14, 0.29, footprint);
    g = g + d1 * (0.10 * aa1 * cos(dot(d1, p) * 11.02 + t * 10.40 + 1.7));
    // Fine capillary detail: wavelength 0.21 m, rotated +100 deg.
    let d2 = vec2<f32>(-wd.x * 0.174 - wd.y * 0.985, wd.x * 0.985 - wd.y * 0.174);
    let aa2 = 1.0 - smoothstep(0.05, 0.11, footprint);
    g = g + d2 * (0.055 * aa2 * cos(dot(d2, p) * 29.90 + t * 17.13 + 4.1));
    return g * amp;
}

@fragment
fn fs_main(in: FsIn) -> @location(0) vec4<f32> {
    let time = water.params.x;
    let rain = clamp(water.params.y, 0.0, 1.0);
    let wind_speed = water.misc.y;
    let amp = water.wave.x;
    let roughness = clamp(water.wave.y, 0.0, 1.0);
    let foam_amt = clamp(water.wave.z, 0.0, 1.0);
    let absorb_scale = max(water.wave.w, 0.05);
    let base = textureSample(tex, tex_sampler, in.uv);

    // Normal map: two X-Ray scroll taps (`water_normal`, tile 1.0 / 1.1,
    // amplitude 0.15 / 0.55) plus a fine third tap of the same map at a
    // different tile / scroll speed that acts as the secondary ripple layer.
    let p = in.world_pos.xz;
    let tn0 = water_uv(in.uv * 1.0, p, 0.15, time);
    let tn1 = water_uv(in.uv * 1.1, p, 0.55, time);
    let tn2 = in.uv * 2.7 + vec2<f32>(0.31, 0.17) * time
        + vec2<f32>(sin(time * 0.23 + p.y * 0.31), cos(time * 0.19 + p.x * 0.27)) * 0.11;
    let n0 = textureSample(nmap_tex, nmap_sampler, tn0).xyz;
    let n1 = textureSample(nmap_tex, nmap_sampler, tn1).xyz;
    let n2 = textureSample(nmap_tex, nmap_sampler, tn2).xyz;
    let navg = n0 + n1 - vec3<f32>(1.0, 1.0, 1.0);
    var xy = navg.xy + (n2.xy - vec2<f32>(0.5, 0.5)) * 0.65;
    if (rain > 0.0) {
        // Rain drops: cheap animated perturbation of the ripple field.
        let ripple = vec2<f32>(
            sin(p.x * 3.1 + time * 9.0 + p.y * 1.7),
            cos(p.y * 3.3 - time * 8.0 + p.x * 1.3),
        );
        xy = xy + ripple * (0.25 * rain);
    }
    var n = safe_normalize(in.normal);
    // Tangent basis from the screen-space derivatives (the level format has
    // no vertex tangents).
    let dpw_x = dpdx(in.world_pos);
    let dpw_y = dpdy(in.world_pos);
    let duv_x = dpdx(in.uv);
    let duv_y = dpdy(in.uv);
    let det = duv_x.x * duv_y.y - duv_y.x * duv_x.y;
    if (abs(det) > 1e-10) {
        let inv = 1.0 / det;
        let t_raw = (dpw_x * duv_y.y - dpw_y * duv_x.y) * inv;
        let b_raw = (dpw_y * duv_x.x - dpw_x * duv_y.x) * inv;
        let t_orth = t_raw - n * dot(n, t_raw);
        let b_orth = b_raw - n * dot(n, b_raw);
        let tl = length(t_orth);
        let bl = length(b_orth);
        if (tl > 1e-6 && bl > 1e-6) {
            let tn = t_orth / tl;
            let bn = b_orth / bl;
            n = safe_normalize(tn * xy.x + bn * xy.y + n * max(navg.z, 1e-3));
        }
    }
    // Analytic capillary waves + rain stipple on top of the normal maps.
    // The world-space pixel footprint band-limits the high-frequency waves
    // (no distant shimmer / aliasing of the periodic ripple).
    let footprint = max(length(fwidth(p)), 1e-5);
    var wd = vec2<f32>(water.misc.z, water.misc.w);
    let wl = length(wd);
    wd = select(vec2<f32>(1.0, 0.0), wd / max(wl, 1e-5), wl > 1e-5);
    var grad = capillary_gradient(p, time, wd, amp, footprint);
    if (rain > 0.0) {
        grad = grad + vec2<f32>(
            sin(p.x * 23.0 + time * 13.0 + p.y * 7.0),
            cos(p.y * 19.0 - time * 11.0 + p.x * 5.0),
        ) * (0.04 * rain);
    }
    // Slopes are gentle: perturb the normal in the world XZ plane.
    let gw = vec3<f32>(-grad.x, 0.0, -grad.y);
    n = safe_normalize(n + (gw - n * dot(n, gw)));

    let v2point = safe_normalize(in.world_pos - obj.cam_pos.xyz);
    let view_dir = -v2point;
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let cos_v = clamp(dot(n, view_dir), 0.0, 1.0);

    // --- Fresnel (Schlick, F0 = 0.02) + sky reflection ---------------------
    let fresnel = 0.02 + 0.98 * pow(1.0 - cos_v, 5.0);
    // Strong ripple scatters the mirror direction: damp the reflection.
    let refl_weight = clamp(fresnel * (1.0 - 0.55 * roughness), 0.0, 1.0);
    let r = reflect(-view_dir, n);
    let rs = safe_normalize(vec3<f32>(r.x, max(r.y, 0.02), r.z));
    let refl = water_sky(rs) * 2.0;

    // --- Sun glint (normalised Blinn-Phong, roughness widens the lobe) -----
    let half_v = safe_normalize(l + view_dir);
    let ndh = max(dot(n, half_v), 0.0);
    let shininess = mix(900.0, 40.0, roughness);
    let lobe = pow(ndh, shininess) * ((shininess + 8.0) / 25.13274);
    let sun_up = smoothstep(-0.02, 0.06, l.y);
    let sun_spec = env.sun_color.rgb
        * (env.sun_dir.w * sun_up * clamp(lobe, 0.0, 24.0) * (0.35 + 0.65 * ndl) * 0.9);

    // --- Water body (depth absorption / colour) ----------------------------
    let surf_light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * max(ndl, 0.0));
    let body = base.rgb * surf_light;
    // Linear scene depth behind this pixel (metres, view depth) minus the
    // water fragment depth = water column thickness (soft water).
    let px = vec2<i32>(in.pos.xy);
    let scene_depth = textureLoad(depth_tex, px, 0).r;
    let thickness = clamp(scene_depth - in.depth, 0.0, 60.0);
    let depth_t = clamp(1.0 - exp(-thickness * 0.55 * absorb_scale), 0.0, 1.0);
    let absorb = vec3<f32>(0.55, 0.16, 0.11) * absorb_scale;
    let trans = exp(-thickness * absorb);
    // Shallow: turquoise and lit by the transmitted bottom; deep: the red
    // part of the scattered light is absorbed -> dark blue-green.
    let shallow = body * vec3<f32>(0.80, 1.0, 0.92);
    let deep = body * (vec3<f32>(0.20, 0.42, 0.40) + vec3<f32>(0.10, 0.02, 0.02) * (1.0 - trans.r));
    let body_col = mix(shallow, deep, depth_t);
    let shore = smoothstep(0.0, 0.09, thickness);

    // --- Foam: thin shoreline line + wind crests + rain dimples ------------
    let foam_noise = 0.5 + 0.5 * sin(p.x * 5.3 + p.y * 4.1 + time * 1.7)
        * sin(p.y * 6.7 - p.x * 3.9 - time * 1.3);
    let foam_detail = clamp(0.5 + xy.x * 0.8 + xy.y * 0.8, 0.0, 1.0);
    let shore_foam = smoothstep(0.015, 0.06, thickness) * (1.0 - smoothstep(0.20, 0.55, thickness));
    let crest_foam = smoothstep(0.72, 0.95, foam_noise) * (0.45 + 0.55 * foam_detail);
    let rain_foam = smoothstep(0.80, 0.98, foam_noise) * rain;
    let foam_mask = clamp(
        shore_foam * (0.45 + 0.55 * foam_detail) + foam_amt * crest_foam * 0.60 + rain_foam * 0.25,
        0.0,
        1.0,
    );
    let foam_col = vec3<f32>(0.82, 0.88, 0.90)
        * (env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * max(ndl, 0.0) * 0.8));

    // --- Compose -----------------------------------------------------------
    let body_opacity = clamp(depth_t * (0.55 + 0.45 * clamp(base.a, 0.0, 1.0)), 0.0, 1.0);
    var color = mix(body_col, refl, refl_weight) + sun_spec;
    color = mix(color, foam_col, foam_mask);
    var alpha = clamp(max(max(body_opacity, refl_weight), foam_mask), 0.0, 1.0) * shore;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    color = mix(color, env.fog_color.rgb, fog);
    let clear = clamp(1.0 - fog, 0.0, 1.0);
    return vec4<f32>(finish_color(color, env), clamp(alpha * clear * clear, 0.0, 1.0));
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn naga_validate(name: &str, src: &str) {
        let module = naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator.validate(&module).unwrap_or_else(|e| {
            panic!("{name}: WGSL validation error:\n{}", e.emit_to_string(src))
        });
    }

    #[test]
    fn water_mode_parses_xray_and_high() {
        assert_eq!(WaterMode::parse("xray"), Some(WaterMode::Xray));
        assert_eq!(WaterMode::parse("low"), Some(WaterMode::Xray));
        assert_eq!(WaterMode::parse("HIGH"), Some(WaterMode::High));
        assert_eq!(WaterMode::parse(" high "), Some(WaterMode::High));
        assert_eq!(WaterMode::parse("ultra"), None);
        assert_eq!(WaterMode::default(), WaterMode::Xray);
        assert_eq!(WaterMode::Xray.as_str(), "xray");
        assert_eq!(WaterMode::High.as_str(), "high");
        assert!(!WaterMode::Xray.is_high() && WaterMode::High.is_high());
    }

    #[test]
    fn water_uniform_fits_the_budget() {
        assert_eq!(WATER_UNIFORM_FLOATS, 32);
        assert_eq!(WATER_UNIFORM_BYTES, 128);
        assert!(WATER_UNIFORM_BYTES <= 256, "uniform budget is 256 bytes");
        assert_eq!(WATER_DEPTH_UNIFORM_BYTES, 128);
    }

    #[test]
    fn water_high_shaders_are_valid_wgsl() {
        for (name, src) in [
            ("water_high_hdr", water_high_wgsl(true)),
            ("water_high_legacy", water_high_wgsl(false)),
            ("water_depth_copy", water_depth_copy_wgsl()),
        ] {
            assert!(
                !src.contains("__ENV__")
                    && !src.contains("__FINISH__")
                    && !src.contains("__SKY_SAMPLING__"),
                "{name}: placeholder left in shader source"
            );
            naga_validate(name, &src);
        }
    }

    #[test]
    fn water_high_shader_has_the_documented_features() {
        for src in [water_high_wgsl(true), water_high_wgsl(false)] {
            for needle in [
                "@group(3) @binding(5) var depth_tex: texture_2d<f32>;",
                "let scene_depth = textureLoad(depth_tex, px, 0).r;",
                "let thickness = clamp(scene_depth - in.depth, 0.0, 60.0);",
                "let tn2 = in.uv * 2.7",
                "fn capillary_gradient(",
                "cos(dot(d0, p) * 4.833 + t * 6.88)",
                "let fresnel = 0.02 + 0.98 * pow(1.0 - cos_v, 5.0);",
                "let refl_weight = clamp(fresnel * (1.0 - 0.55 * roughness), 0.0, 1.0);",
                "let shininess = mix(900.0, 40.0, roughness);",
                "let sun_spec = env.sun_color.rgb",
                "let depth_t = clamp(1.0 - exp(-thickness * 0.55 * absorb_scale), 0.0, 1.0);",
                "let trans = exp(-thickness * absorb);",
                "let shore = smoothstep(0.0, 0.09, thickness);",
                "let shore_foam =",
                "let crest_foam =",
                "return vec4<f32>(finish_color(color, env), clamp(alpha * clear * clear, 0.0, 1.0));",
            ] {
                assert!(src.contains(needle), "water high shader missing {needle}");
            }
        }
        // Legacy mode tone maps in the shader, HDR mode leaves it to Composite.
        assert!(water_high_wgsl(false).contains("return tonemap_color(c, env);"));
        assert!(water_high_wgsl(true).contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"));
    }

    #[test]
    fn wave_params_follow_wind_and_rain() {
        let calm = water_wave_params(0.0, 0.0, 0.0, 1.0);
        let windy = water_wave_params(20.0, 45.0, 0.0, 1.0);
        let rain = water_wave_params(0.0, 0.0, 0.9, 1.0);
        // Calm air keeps a small ripple floor, strong wind grows the waves.
        assert!(calm.wind_speed >= 1.5 && calm.amplitude >= 0.18);
        assert!(windy.wind_speed > calm.wind_speed + 15.0);
        assert!(windy.amplitude > calm.amplitude * 2.0);
        assert!(windy.roughness > calm.roughness);
        assert!(calm.foam < 0.05, "calm clear weather has no foam");
        assert!(windy.foam > 0.4, "storm wind crests foam");
        assert!(rain.amplitude > calm.amplitude, "rain ripples the surface");
        assert!(rain.roughness > calm.roughness);
        assert!(rain.foam > 0.5, "heavy rain foams the surface");
        // Deterministic wind direction: cos/sin of the degrees value.
        let d = water_wave_params(5.0, 90.0, 0.0, 1.0);
        assert!((d.wind_dir[0] - 0.0).abs() < 1e-5);
        assert!((d.wind_dir[1] - 1.0).abs() < 1e-5);
        // Non-finite inputs sanitize to the calm defaults.
        let bad = water_wave_params(f32::NAN, f32::INFINITY, f32::NAN, f32::NAN);
        assert!(bad.wind_speed.is_finite() && bad.absorb_scale == 1.0);
        // water_intensity scales the absorption only (clamped 0.05..4).
        let dim = water_wave_params(5.0, 0.0, 0.0, 0.1);
        assert!((dim.absorb_scale - 0.1).abs() < 1e-6);
        assert_eq!(water_wave_params(5.0, 0.0, 0.0, -3.0).absorb_scale, 0.05);
    }

    #[test]
    fn fresnel_is_schlick_with_water_f0() {
        assert!((fresnel_schlick(1.0, WATER_F0) - 0.02).abs() < 1e-6);
        assert!((fresnel_schlick(0.0, WATER_F0) - 1.0).abs() < 1e-6);
        // 45 deg incidence: well below 0.1, the old pow(...,9) curve was ~0.
        let f45 = fresnel_schlick(0.7071, WATER_F0);
        assert!(f45 > 0.02 && f45 < 0.06, "f45 = {f45}");
        // Grazing angles saturate towards 1.
        assert!(fresnel_schlick(0.1, WATER_F0) > 0.5);
        // Monotonic in cos(theta).
        assert!(fresnel_schlick(0.2, WATER_F0) > fresnel_schlick(0.6, WATER_F0));
    }

    #[test]
    fn depth_absorption_and_shore_fade() {
        // Shallow: nearly transparent, deep: opaque.
        assert!(water_depth_opacity(0.0) == 0.0);
        assert!(water_depth_opacity(0.2) < 0.2);
        assert!(water_depth_opacity(5.0) > 0.9);
        assert!((water_depth_opacity(100.0) - 1.0).abs() < 1e-6);
        assert_eq!(water_shoreline_fade(0.0), 0.0);
        assert!((water_shoreline_fade(0.09) - 1.0).abs() < 1e-6);
        assert!(water_shoreline_fade(0.045) > 0.0 && water_shoreline_fade(0.045) < 1.0);
        // Red is absorbed fastest: turquoise shallow water, blue-green deep.
        let t = water_transmittance(3.0, 1.0);
        assert!(t[0] < t[1] && t[1] < t[2], "transmittance {t:?}");
        assert!(t[0] < 0.2 && t[2] > 0.7);
        // water_intensity scales the absorption.
        let weak = water_transmittance(1.0, 0.1);
        let strong = water_transmittance(1.0, 1.0);
        assert!(weak[0] > strong[0]);
        // Negative / NaN thickness is clamped to zero absorption.
        assert_eq!(water_transmittance(-5.0, 1.0), [1.0, 1.0, 1.0]);
        assert_eq!(water_depth_opacity(f32::NAN), 0.0);
    }
}

    #[test]
    fn capillary_waves_stay_gentle_and_band_limited() {
        // Regression for the "reflective mosaic": capillary steepness
        // (height * wavenumber) must stay at ripple scale, not slope 3..4.
        for src in [water_high_wgsl(true), water_high_wgsl(false)] {
            assert!(!src.contains("0.62 * 4.833"), "steepness 3.0 came back");
            assert!(!src.contains("0.30 * 11.02"), "steepness 3.3 came back");
            assert!(!src.contains("0.12 * 29.90"), "steepness 3.6 came back");
            assert!(src.contains("0.15 * aa0 * cos(dot(d0, p) * 4.833"));
            assert!(src.contains("0.10 * aa1 * cos(dot(d1, p) * 11.02"));
            assert!(src.contains("0.055 * aa2 * cos(dot(d2, p) * 29.90"));
            assert!(src.contains("let footprint = max(length(fwidth(p)), 1e-5);"));
            assert!(src.contains("capillary_gradient(p, time, wd, amp, footprint)"));
        }
    }
