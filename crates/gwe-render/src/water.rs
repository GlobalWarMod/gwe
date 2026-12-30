//! Own water implementation ("GWE water v2", `--water high`).
//!
//! Separate from the Wave 20B X-Ray port (`water_wgsl` in `shaders.rs`):
//! this module holds the mode selector, the pure parameter/optics helpers
//! (unit-tested on the CPU) and the extra WGSL sources:
//!
//! * [`water_high_wgsl`] — the `high` water surface shader: three normal-map
//!   scroll taps, three analytic capillary waves driven by weather wind +
//!   rain, Schlick Fresnel (`F0 = 0.02`) with a faint roughness-damped sky
//!   reflection, subtle Blinn-Phong sun glint, turbid depth absorption /
//!   opaque murky body / shoreline fade from the linear depth copy, wind/rain
//!   foam (no shoreline foam ring), distance fog;
//! * [`water_depth_copy_wgsl`] — the cheap full-screen pass that converts
//!   the scene `Depth32Float` into linear view depth in an `R32Float` copy
//!   (depth cannot be sampled while it is a pass attachment).
//!
//! Both modes can reflect the procedural clouds using the sky's noise and wind.

use crate::shader_files::{load_shader, VARS_NONE};

pub(crate) const VARS_WATER_RT: &[(&str, &str)] = &[("water_ssr", "1"), ("ray_query", "1")];
pub(crate) const VARS_WATER_RT_DEBUG: &[(&str, &str)] =
    &[("water_ssr", "1"), ("ray_query", "1"), ("water_rt_debug", "1")];
pub(crate) const VARS_WATER_SSR: &[(&str, &str)] = &[("water_ssr", "1")];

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

/// Effective state of the water shader mode (plan 68 §7 W1): separates the
/// mode the user requested, the preparation phase (a `high` set being built
/// or awaiting its frame-boundary swap) and the mode the render path really
/// uses. `High` is effective only while a complete GPU set is installed;
/// otherwise the working `Xray` configuration stays active and `error` holds
/// the reason of the last failed preparation.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct WaterStatus {
    /// Mode requested by CLI / cvars / console (`--water`, `r_water_mode`).
    pub requested: WaterMode,
    /// Mode actually used by the render path.
    pub effective: WaterMode,
    /// Mode being prepared for the next frame boundary (`None` = idle).
    pub preparing: Option<WaterMode>,
    /// Reason of the last failed preparation (cleared on success / `xray`).
    pub error: Option<String>,
}

impl WaterStatus {
    /// `true` while a preparation or rebuild is pending for the next frame
    /// boundary.
    pub fn is_preparing(&self) -> bool {
        self.preparing.is_some()
    }

    /// `true` when the last preparation failed: the effective mode is the
    /// working fallback (normally `xray`) and [`WaterStatus::error`] explains
    /// why.
    pub fn is_failed(&self) -> bool {
        self.error.is_some()
    }

    /// One-line status for logs / the console (`requested high, effective
    /// xray, preparing high, failed: ...`).
    pub fn summary(&self) -> String {
        let mut out = format!(
            "requested {}, effective {}",
            self.requested.as_str(),
            self.effective.as_str()
        );
        if let Some(p) = self.preparing {
            out.push_str(&format!(", preparing {}", p.as_str()));
        }
        if let Some(err) = &self.error {
            out.push_str(&format!(", failed: {err}"));
        }
        out
    }
}

thread_local! {
    /// Mirror of the last [`WaterStatus`] published on this thread by the
    /// renderer: the console / status host runs on the same thread and has no
    /// direct handle on the `Renderer`.
    static LAST_WATER_STATUS: std::cell::RefCell<Option<WaterStatus>> =
        const { std::cell::RefCell::new(None) };
}

/// Publishes the water status of the calling thread for the console / status
/// output (written by the renderer, read by the application console host).
pub fn publish_water_status(status: WaterStatus) {
    LAST_WATER_STATUS.with(|cell| *cell.borrow_mut() = Some(status));
}

/// Last water status published on this thread (`None` before a renderer
/// reported one).
pub fn last_water_status() -> Option<WaterStatus> {
    LAST_WATER_STATUS.with(|cell| cell.borrow().clone())
}

/// Forgets the published water status of this thread (tests / shutdown).
pub fn clear_water_status() {
    LAST_WATER_STATUS.with(|cell| *cell.borrow_mut() = None);
}

// Keep WaterUniform within 256 bytes. Sign carries the SSR flag, while
// three UNORM8 controls fit exactly in the 24 significant bits of an f32.
// With no tuning the original 0/1 values stay bit-identical.
pub(crate) fn pack_optics(ssr: bool, controls: &crate::celestial::SkyControls) -> f32 {
    let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
    let bits = byte(controls.water_displacement)
        | (byte(controls.water_rain_rings) << 8)
        | (byte(controls.water_rt_resolve) << 16);
    if ssr {
        (bits + 1) as f32
    } else {
        -(bits as f32) + 0.0
    }
}

/// Floats of the per-frame `WaterUniform` (16 `vec4` = 256 bytes ≤ 256 budget).
pub const WATER_UNIFORM_FLOATS: usize = 64;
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

/// Compute the angular and photometric terms once per frame. Cloud layers
/// occlude the night sky in the shader. Without reflected layers use the
/// profile's mean transmission so a storm cannot reveal a clear star field.
pub(crate) fn night_reflection(
    sample: crate::celestial::SkySample,
    controls: crate::celestial::SkyControls,
    roughness: f32,
    open: f32,
    reflect_clouds: bool,
) -> [f32; 8] {
    let transmission = if reflect_clouds { 1. } else { open };
    let sharp = (1. - roughness * roughness).max(0.);
    let stars = controls.water_stars * controls.stars * sample.night * transmission * sharp * sharp;
    let mut disc = 0.;
    let mut path = 0.;
    if sample.night > 0.5 && sample.phase > 0. && sample.phase < 1. && sample.moon[1] > -0.014 {
        let t = ((sample.night - 0.5) / 0.45).min(1.);
        // Same fade and illuminated fraction as sky_moon. The glints
        // integrate the visible phase, the resolved disc shades each pixel.
        disc = controls.moon * transmission * t * t * (3. - 2. * t);
        let fraction = (std::f32::consts::PI * sample.phase).sin().powi(2);
        path = disc * fraction * controls.moon_path * sharp;
    }
    [
        stars, sample.sidereal, controls.milky, controls.twinkle,
        disc, sample.phase, path, sample.night,
    ]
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
/// shallow water looks turquoise, deep water dark blue-green). Matches the
/// `absorb` vector of `water_high.wgsl` (strong turbid absorption).
pub const WATER_ABSORPTION_RGB: [f32; 3] = [1.35, 0.55, 0.40];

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
/// opaque from a few metres of depth (`1 - exp(-1.15 * thickness)`), matching
/// `depth_t` of `water_high.wgsl`.
pub fn water_depth_opacity(thickness_m: f32) -> f32 {
    let t = finite_or(thickness_m, 0.0).max(0.0);
    (1.0 - (-t * 1.15).exp()).clamp(0.0, 1.0)
}

/// Shoreline alpha fade: `0` where the water meets geometry, `1` from 8 cm
/// of thickness on (`smoothstep(0, 0.08, thickness)` in `water_high.wgsl`).
pub fn water_shoreline_fade(thickness_m: f32) -> f32 {
    let t = finite_or(thickness_m, 0.0).max(0.0);
    let x = (t / 0.08).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}
/// Water v2 `high` surface shader (`water_high.wgsl`): three normal-map
/// scroll taps, capillary waves, Schlick Fresnel, roughness-damped sky
/// reflection, Blinn-Phong sun glint, depth absorption / shoreline fade /
/// foam from the linear depth copy, distance fog.
pub fn water_high_wgsl(hdr: bool) -> String {
    load_shader("water_high.wgsl", hdr, VARS_NONE)
}

/// Depth-copy pass (`water_depth_copy.wgsl`): linear scene depth -> `R32Float`.
pub fn water_depth_copy_wgsl() -> String {
    load_shader("water_depth_copy.wgsl", false, VARS_NONE)
}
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
    fn water_optics_tuning_preserves_ssr_and_all_three_channels() {
        let mut c = crate::celestial::SkyControls::default();
        for ssr in [false, true] {
            for [waves, rings, rays] in [[0, 0, 0], [1, 128, 254], [255, 255, 255]] {
                c.water_displacement = waves as f32 / 255.;
                c.water_rain_rings = rings as f32 / 255.;
                c.water_rt_resolve = rays as f32 / 255.;
                let value = pack_optics(ssr, &c);
                assert_eq!(value > 0.5, ssr);
                let code = value.abs() as u32 - u32::from(ssr);
                assert_eq!([code & 255, (code >> 8) & 255, code >> 16], [waves, rings, rays]);
                if code == 0 {
                    assert_eq!(value.to_bits(), (u8::from(ssr) as f32).to_bits());
                }
            }
        }
    }

    #[test]
    fn water_uniform_fits_the_budget() {
        assert_eq!(WATER_UNIFORM_FLOATS, 64);
        assert_eq!(WATER_UNIFORM_BYTES, 256);
        assert!(WATER_UNIFORM_BYTES <= 256, "uniform budget is 256 bytes");
        assert_eq!(WATER_DEPTH_UNIFORM_BYTES, 128);
        let module = naga::front::wgsl::parse_str(&water_high_wgsl(true)).unwrap();
        let (_, water) = module.types.iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("WaterUniform")).unwrap();
        let naga::TypeInner::Struct { members, span } = &water.inner else { panic!() };
        assert_eq!(u64::from(*span), WATER_UNIFORM_BYTES);
        assert_eq!(members[8].name.as_deref(), Some("stars"));
        assert_eq!(members[9].name.as_deref(), Some("moon"));
        assert_eq!(members[10].name.as_deref(), Some("optics"));
        assert_eq!(members[11].name.as_deref(), Some("motion"));
        assert_eq!(members[12].name.as_deref(), Some("contacts"));
    }

    #[test]
    fn reflected_sky_tracks_phase_clouds_and_independent_switches() {
        let mut clock = crate::celestial::SkyClock::default();
        clock.set_hour(0.);
        let midnight = clock.sample().unwrap();
        let mut controls = clock.controls;
        let night = |sample, controls| night_reflection(sample, controls, 0., 1., true);
        let full = night(midnight, controls);
        assert_eq!(full, [1., midnight.sidereal, controls.milky, controls.twinkle, 1., 0.5, 1., 1.]);
        let blocked = night_reflection(midnight, controls, 0., 0., false);
        assert_eq!((blocked[0], blocked[4], blocked[6]), (0., 0., 0.));
        let storm = night_reflection(midnight, controls, 1., 1., true);
        assert_eq!((storm[0], storm[6]), (0., 0.));
        let mut new_moon = midnight;
        new_moon.phase = 0.;
        let dark = night(new_moon, controls);
        assert_eq!((dark[0], dark[4], dark[6]), (1., 0., 0.));
        controls.water_stars = 0.;
        controls.moon_path = 0.;
        let disc = night(midnight, controls);
        assert_eq!((disc[0], disc[4], disc[6]), (0., 1., 0.));
        clock.set_hour(12.);
        let noon = night(clock.sample().unwrap(), clock.controls);
        assert_eq!((noon[0], noon[4], noon[6]), (0., 0., 0.));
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
    fn water_clouds_use_the_view_noise_and_skip_volume_sampling() {
        for src in [
            crate::shaders::water_wgsl(true),
            water_high_wgsl(true),
            load_shader("water_high.wgsl", true, VARS_WATER_SSR),
        ] {
            assert!(src.contains("@group(2) @binding(5) var<uniform> clouds: CloudUniform;"));
            assert!(src.contains("@group(2) @binding(6) var cloud_noise_tex: texture_2d<f32>;"));
            assert!(src.contains("@group(2) @binding(7) var cloud_noise_sampler: sampler;"));
            assert!(src.contains("deck.shape.w = min(deck.shape.w, 1.0);"));
            assert!(src.contains("cloud_sky(reflected, sun.xyz, deck,"));
        }
    }

    #[test]
    fn water_ssr_is_an_opt_in_shader_pair() {
        for (file, hdr) in [("water_high.wgsl", true), ("water_depth_copy.wgsl", false)] {
            let src = load_shader(file, hdr, VARS_WATER_SSR);
            assert!(src.contains("var opaque_hdr:"));
            naga_validate(file, &src);
            let base = load_shader(file, hdr, VARS_NONE);
            assert!(!base.contains("opaque_hdr"));
            assert!(!base.contains("trace_water_ray"));
        }
    }

    #[test]
    fn water_ray_variant_reuses_scene_and_keeps_texture_count() {
        let ssr = load_shader("water_high.wgsl", true, VARS_WATER_SSR);
        let rt = load_shader("water_high.wgsl", true, VARS_WATER_RT);
        assert!(!ssr.contains("rayQueryInitialize"));
        assert_eq!(rt.matches("rayQueryInitialize").count(), 1);
        assert!(!ssr.contains("fn pond_resolve("));
        let resolve = rt.split_once("fn pond_resolve(").unwrap().1.split_once("fn pond_ray(").unwrap().0;
        let fetch = resolve.find("textureLoad(opaque_hdr").unwrap();
        for guard in ["clip.w <=", "min(margin.x", "error >= width", "facing <="] {
            assert!(resolve.find(guard).unwrap() < fetch, "{guard}");
        }
        assert!(rt.contains("eye_distance < reach"));
        assert!(rt.contains("var sun_factor = 1.0;"));
        assert!(rt.contains("unpack4x8snorm(mat).xy"));
        assert!(rt.contains("sun_factor = 2.0 * f32(masks & 15u) / 15.0;"));
        assert!(!ssr.contains("PondHit"));
        let debug = load_shader("water_high.wgsl", true, VARS_WATER_RT_DEBUG);
        assert!(debug.contains("return vec4<f32>(source, 1.0);"));
        assert!(!rt.contains("return vec4<f32>(source, 1.0);"));
        assert_eq!(debug.matches("rayQueryInitialize").count(), 1);
        assert!(naga::front::wgsl::parse_str(&debug).is_ok());
        assert!(rt.contains("hit.a < confidence_limit"));
        assert_eq!(ssr.matches("texture_2d<").count(), rt.matches("texture_2d<").count());
        let module = naga::front::wgsl::parse_str(&rt)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&rt)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::RAY_QUERY,
        ).validate(&module).unwrap_or_else(|e| panic!("{}", e.emit_to_string(&rt)));
        let bindings: Vec<_> = module.global_variables.iter()
            .filter_map(|(_, v)| v.binding.as_ref())
            .filter(|b| b.group == 2).map(|b| b.binding).collect();
        assert_eq!(bindings, [0, 1]);
    }

    #[test]
    fn water_ssr_checks_foliage_and_back_faces_across_the_hdr_footprint() {
        let src = load_shader("water_high.wgsl", true, VARS_WATER_SSR);
        let before_sample = src.split_once("textureSampleLevel(opaque_hdr").unwrap().0;
        assert!(before_sample.contains("for (var k = 0; k < 4; k++)"));
        assert!(before_sample.contains("let tap = base + vec2<i32>(k % 2, k / 2)"));
        assert!(before_sample.contains("let neighbour = textureLoad(scene_normal, tap, 0).xyz"));
        assert!(
            before_sample.contains("dot(neighbour, neighbour) > 2.0 || dot(neighbour, dir) >= 0.0")
        );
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
                "let atlas_weight = clamp(fresnel * (1.0 - 0.85 * roughness) * 0.16, 0.0, 0.20);",
                "let refl_weight = select(atlas_weight, min(scene_weight, 0.32), clean);",
                "let refl = water_sky(rs, reflected, in.world_pos, view_dir, n)",
                "let shininess = mix(1400.0, 70.0, roughness);",
                "let sun_spec = env.sun_color.rgb",
                "let depth_t = clamp(1.0 - exp(-thickness * 1.15 * absorb_scale), 0.0, 1.0);",
                "let absorb = vec3<f32>(1.35, 0.55, 0.40) * absorb_scale;",
                "let trans = exp(-thickness * absorb);",
                "let murk = surf_light * vec3<f32>(0.11, 0.135, 0.085) * (0.35 + 0.65 * depth_t);",
                "let shore = smoothstep(0.0, 0.08, thickness);",
                "out.depth = out.clip.w;",
                "let foam_mask = wind_break * breaking * fragments * 0.35;",
                "fn rain_packet(",
                "let rim = ring_slope(front / width);",
                "let delta = n - undisturbed;",
                "let body_opacity = clamp((0.80 + 0.20 * depth_t) * (0.84 + 0.16 * clamp(base.a, 0.0, 1.0)), 0.0, 1.0);",
                "return vec4<f32>(finish_color(color, env), clamp(alpha * clear * clear, 0.0, 1.0));",
            ] {
                assert!(src.contains(needle), "water high shader missing {needle}");
            }
        }
        for hdr in [false, true] {
            let src = water_high_wgsl(hdr);
            assert!(!src.contains("rain_foam") && !src.contains("foam_noise"));
            assert!(!src.contains("max(out.clip.w,"));
        }
        // No thin bright shoreline foam band (`shore_foam`) — it read as a
        // line artifact along the bank while wading.
        for src in [water_high_wgsl(true), water_high_wgsl(false)] {
            assert!(
                !src.contains("shore_foam"),
                "shoreline foam ring came back (line artifact while wading)"
            );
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
        // Shallow: mostly transparent, deep: opaque (matches shader 1.15/m).
        assert!(water_depth_opacity(0.0) == 0.0);
        assert!(water_depth_opacity(0.2) < 0.3);
        assert!(water_depth_opacity(5.0) > 0.99);
        assert!((water_depth_opacity(100.0) - 1.0).abs() < 1e-6);
        assert_eq!(water_shoreline_fade(0.0), 0.0);
        assert!((water_shoreline_fade(0.08) - 1.0).abs() < 1e-6);
        assert!(water_shoreline_fade(0.04) > 0.0 && water_shoreline_fade(0.04) < 1.0);
        // Red is absorbed fastest: turquoise shallow water, blue-green deep.
        let t = water_transmittance(3.0, 1.0);
        assert!(t[0] < t[1] && t[1] < t[2], "transmittance {t:?}");
        assert!(t[0] < 0.05 && t[2] > 0.25, "turbid water: {t:?}");
        // water_intensity scales the absorption.
        let weak = water_transmittance(1.0, 0.1);
        let strong = water_transmittance(1.0, 1.0);
        assert!(weak[0] > strong[0]);
        // Negative / NaN thickness is clamped to zero absorption.
        assert_eq!(water_transmittance(-5.0, 1.0), [1.0, 1.0, 1.0]);
        assert_eq!(water_depth_opacity(f32::NAN), 0.0);
    }

    #[test]
    fn water_status_separates_requested_effective_preparing_and_failure() {
        // Default: nothing requested, xray effective, nothing preparing.
        let idle = WaterStatus::default();
        assert_eq!(idle.requested, WaterMode::Xray);
        assert_eq!(idle.effective, WaterMode::Xray);
        assert!(!idle.is_preparing() && !idle.is_failed());
        assert_eq!(idle.summary(), "requested xray, effective xray");
        // Requested high while still xray (preparing).
        let preparing = WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::Xray,
            preparing: Some(WaterMode::High),
            error: None,
        };
        assert!(preparing.is_preparing() && !preparing.is_failed());
        assert_eq!(
            preparing.summary(),
            "requested high, effective xray, preparing high"
        );
        // Failed preparation: effective is the xray fallback, reason kept.
        let failed = WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::Xray,
            preparing: None,
            error: Some("water-depth-copy-v1: injected".to_owned()),
        };
        assert!(failed.is_failed() && !failed.is_preparing());
        assert_eq!(
            failed.summary(),
            "requested high, effective xray, failed: water-depth-copy-v1: injected"
        );
        // Successful high: effective matches the request.
        let active = WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::High,
            preparing: None,
            error: None,
        };
        assert!(!active.is_preparing() && !active.is_failed());
        assert_eq!(active.summary(), "requested high, effective high");
    }

    #[test]
    fn published_water_status_is_readable_on_the_same_thread() {
        // The console mirror is per-thread; tests run on their own threads.
        clear_water_status();
        assert_eq!(last_water_status(), None);
        let status = WaterStatus {
            requested: WaterMode::High,
            effective: WaterMode::Xray,
            preparing: None,
            error: Some("injected".to_owned()),
        };
        publish_water_status(status.clone());
        assert_eq!(last_water_status(), Some(status));
        clear_water_status();
        assert_eq!(last_water_status(), None);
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
