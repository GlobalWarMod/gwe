//! Allocation-free weather sampling math, visual setting derivation, dynamic
//! weather state codec and weather texture loaders (part of `weather_app`).

use gwe_assets::AssetRoot;
use gwe_assets_xray::{dds_cube_atlas, DdsCubeAtlas, DdsFormatClass};
use gwe_render::weather_dynamic::DynamicWeatherState;
use gwe_render::{
    HeightFogSettings, Weather, WeatherDay, WeatherVisualSettings, WorldTexture, WorldTextureFormat,
};

use super::WeatherVisualOpts;

// ---------------------------------------------------------------------------
// Allocation-aware weather math (weather structs are all public fields)
// ---------------------------------------------------------------------------

/// Placeholder weather sample; every field is overwritten by a sample call
/// before use. Buffers are reused so sampling never allocates once the string
/// fields have grown.
pub fn empty_weather() -> Weather {
    Weather {
        name: String::new(),
        section: String::new(),
        sky_color: [1.0; 3],
        sky_texture: String::new(),
        sky_rotation: 0.0,
        clouds_texture: String::new(),
        clouds_color: [1.0; 3],
        clouds_alpha: 0.0,
        clouds_multiplier: 1.0,
        clouds_rotation: 0.0,
        far_plane: 350.0,
        fog_color: [0.0; 3],
        fog_density: 0.0,
        fog_distance: 350.0,
        sun_color: [1.0; 3],
        sun_dir: [0.0, 0.0],
        hemi_color: [0.0; 4],
        ambient: [0.0; 3],
        rain_density: 0.0,
        rain_color: [1.0; 3],
        wind_velocity: 0.0,
        wind_direction: 0.0,
        water_intensity: 1.0,
        flares: String::new(),
        bolt_period: 0.0,
        bolt_duration: 0.0,
        thunderbolt: String::new(),
    }
}

/// Reuses the destination `String` buffers: no allocation once the capacity
/// fits the source text.
pub(super) fn assign_str(dst: &mut String, src: &str) {
    if dst.as_str() != src {
        dst.clear();
        dst.push_str(src);
    }
}

fn mix_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn mix_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        mix_f32(a[0], b[0], t),
        mix_f32(a[1], b[1], t),
        mix_f32(a[2], b[2], t),
    ]
}

fn mix_deg(a: f32, b: f32, t: f32) -> f32 {
    let d = (b - a + 180.0).rem_euclid(360.0) - 180.0;
    let r = (a + d * t).rem_euclid(360.0);
    if r > 180.0 {
        r - 360.0
    } else {
        r
    }
}

/// Copies `src` into `out` reusing the string buffers of `out`.
pub fn copy_weather_into(out: &mut Weather, src: &Weather) {
    assign_str(&mut out.name, &src.name);
    assign_str(&mut out.section, &src.section);
    out.sky_color = src.sky_color;
    assign_str(&mut out.sky_texture, &src.sky_texture);
    out.sky_rotation = src.sky_rotation;
    assign_str(&mut out.clouds_texture, &src.clouds_texture);
    out.clouds_color = src.clouds_color;
    out.clouds_alpha = src.clouds_alpha;
    out.clouds_multiplier = src.clouds_multiplier;
    out.clouds_rotation = src.clouds_rotation;
    out.far_plane = src.far_plane;
    out.fog_color = src.fog_color;
    out.fog_density = src.fog_density;
    out.fog_distance = src.fog_distance;
    out.sun_color = src.sun_color;
    out.sun_dir = src.sun_dir;
    out.hemi_color = src.hemi_color;
    out.ambient = src.ambient;
    out.rain_density = src.rain_density;
    out.rain_color = src.rain_color;
    out.wind_velocity = src.wind_velocity;
    out.wind_direction = src.wind_direction;
    out.water_intensity = src.water_intensity;
    assign_str(&mut out.flares, &src.flares);
    out.bolt_period = src.bolt_period;
    out.bolt_duration = src.bolt_duration;
    assign_str(&mut out.thunderbolt, &src.thunderbolt);
}

/// Allocation-free equivalent of `Weather::lerp(a, b, blend)` (same clamp,
/// same arithmetic order, same nearest-side strings): writes into `out`
/// reusing its string buffers. Verified bit-identical in the unit tests.
pub fn blend_weather_into(out: &mut Weather, a: &Weather, b: &Weather, blend: f32) {
    let t = if blend.is_finite() {
        blend.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let from_b = t >= 0.5;
    assign_str(&mut out.name, &a.name);
    assign_str(&mut out.section, if from_b { &b.section } else { &a.section });
    out.sky_color = mix_rgb(a.sky_color, b.sky_color, t);
    assign_str(
        &mut out.sky_texture,
        if from_b { &b.sky_texture } else { &a.sky_texture },
    );
    out.sky_rotation = mix_f32(a.sky_rotation, b.sky_rotation, t);
    assign_str(
        &mut out.clouds_texture,
        if from_b {
            &b.clouds_texture
        } else {
            &a.clouds_texture
        },
    );
    out.clouds_color = mix_rgb(a.clouds_color, b.clouds_color, t);
    out.clouds_alpha = mix_f32(a.clouds_alpha, b.clouds_alpha, t);
    out.clouds_multiplier = mix_f32(a.clouds_multiplier, b.clouds_multiplier, t);
    out.clouds_rotation = mix_f32(a.clouds_rotation, b.clouds_rotation, t);
    out.far_plane = mix_f32(a.far_plane, b.far_plane, t);
    out.fog_color = mix_rgb(a.fog_color, b.fog_color, t);
    out.fog_density = mix_f32(a.fog_density, b.fog_density, t);
    out.fog_distance = mix_f32(a.fog_distance, b.fog_distance, t);
    out.sun_color = mix_rgb(a.sun_color, b.sun_color, t);
    out.sun_dir = [
        mix_f32(a.sun_dir[0], b.sun_dir[0], t),
        mix_deg(a.sun_dir[1], b.sun_dir[1], t),
    ];
    for k in 0..4 {
        out.hemi_color[k] = mix_f32(a.hemi_color[k], b.hemi_color[k], t);
    }
    out.ambient = mix_rgb(a.ambient, b.ambient, t);
    out.rain_density = mix_f32(a.rain_density, b.rain_density, t).clamp(0.0, 1.0);
    out.rain_color = mix_rgb(a.rain_color, b.rain_color, t);
    out.wind_velocity = mix_f32(a.wind_velocity, b.wind_velocity, t);
    out.wind_direction = mix_deg(a.wind_direction, b.wind_direction, t);
    out.water_intensity = mix_f32(a.water_intensity, b.water_intensity, t);
    assign_str(
        &mut out.flares,
        if from_b { &b.flares } else { &a.flares },
    );
    out.bolt_period = mix_f32(a.bolt_period, b.bolt_period, t);
    out.bolt_duration = mix_f32(a.bolt_duration, b.bolt_duration, t);
    // The `thunderbolt` collection name follows the nearer hour (same rule
    // as `flares` in `Weather::lerp`).
    assign_str(
        &mut out.thunderbolt,
        if from_b { &b.thunderbolt } else { &a.thunderbolt },
    );
}

/// Allocation-free equivalent of `WeatherDay::at(hour)`: writes the
/// interpolated hour sample into `out` (same fallbacks as `at`).
pub fn day_at_into(out: &mut Weather, day: &WeatherDay, hour: f32) -> bool {
    let h = if hour.is_finite() {
        hour.rem_euclid(24.0)
    } else {
        0.0
    };
    let i = (h.floor() as usize) % 24;
    let j = (i + 1) % 24;
    let t = h - h.floor();
    match (day.hours[i].as_ref(), day.hours[j].as_ref()) {
        (Some(a), Some(b)) => {
            blend_weather_into(out, a, b, t);
            true
        }
        (Some(a), None) => {
            copy_weather_into(out, a);
            true
        }
        (None, Some(b)) => {
            copy_weather_into(out, b);
            true
        }
        (None, None) => false,
    }
}

/// Maps a weather file name to the dynamic-weather class used by
/// `dynamic_weather_sections.ltx`: `weather_default_clear` → `clear`,
/// `weather_rain` → `rain`, `weather_default_groza` → `groza`,
/// `weather_default_pasmurno` → `pasmurno`; anything else starts in `clear`.
pub fn class_from_weather_name(name: &str) -> &'static str {
    let n = name.trim().to_ascii_lowercase();
    if n.contains("groza") || n.contains("storm") || n.contains("thunder") {
        "groza"
    } else if n.contains("rain") {
        "rain"
    } else if n.contains("pasmurno") || n.contains("overcast") || n.contains("cloudy") {
        "pasmurno"
    } else {
        "clear"
    }
}

/// Parses every hour section of `<root>/gamedata/configs/weathers/<name>.ltx`.
pub fn load_weather_day(root: &str, name: &str) -> Option<WeatherDay> {
    let path = crate::weather_path(root, name);
    let bytes = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    WeatherDay::parse(name, &text)
}

/// Finds and loads the weather file of a dynamic class: tries
/// `weather_default_<class>.ltx`, then `weather_<class>.ltx`, then
/// `<class>.ltx` under `<root>/gamedata/configs/weathers`.
pub(super) fn load_class_day(root: &str, class: &str) -> Option<(String, WeatherDay)> {
    for candidate in [
        format!("weather_default_{class}"),
        format!("weather_{class}"),
        class.to_owned(),
    ] {
        if crate::weather_path(root, &candidate).is_file() {
            if let Some(day) = load_weather_day(root, &candidate) {
                return Some((candidate, day));
            }
        }
    }
    None
}

/// Derives the renderer's [`WeatherVisualSettings`] from the visual cvars
/// and the current weather sample. The master switch off returns the neutral
/// default (`WeatherVisualSettings::default()`, bit-identical frame).
pub fn visual_settings_from(
    opts: &WeatherVisualOpts,
    sample: Option<&Weather>,
) -> WeatherVisualSettings {
    if !opts.enabled {
        return WeatherVisualSettings::default();
    }
    let d = HeightFogSettings::default();
    let mut v = WeatherVisualSettings::default();
    v.fog.enabled = opts.fog;
    v.fog.density = if opts.fog_density > 0.0 {
        opts.fog_density
    } else {
        sample
            .map(|w| w.fog_density_per_meter())
            .filter(|d| *d > 0.0)
            .unwrap_or(d.density)
    };
    v.fog.falloff = opts.fog_falloff;
    v.fog.base_height = opts.fog_base;
    v.fog.top_height = opts.fog_top;
    if let Some(w) = sample {
        // Same horizon colour derivation as the sky (`sky_settings`).
        v.fog.color = [
            w.fog_color[0] * 1.15 + 0.04,
            w.fog_color[1] * 1.15 + 0.04,
            w.fog_color[2] * 1.15 + 0.04,
        ];
        if w.far_plane > 0.0 {
            v.fog.far_plane = w.far_plane;
        }
    }
    v.wetness = if opts.wet >= 0.0 {
        opts.wet
    } else {
        sample.map(|w| w.rain_density).unwrap_or(0.0)
    };
    v.rain_layers = opts.rain_layers;
    v.wind_gust_factor = opts.gust;
    v.wind_gust_period = opts.gust_period;
    v.sanitized()
}

/// Rain builds a surface film faster than it evaporates. Work in seconds so
/// a hitch or a different refresh rate does not change the rate of drying.
pub(crate) fn advance_surface_wetness(wetness: f32, target: f32, dt: f32) -> f32 {
    if wetness == target || !dt.is_finite() || dt <= 0.0 {
        return wetness;
    }
    let time_constant = if target > wetness { 12.0 } else { 75.0 };
    wetness + (target - wetness) * (-(-dt / time_constant).exp_m1())
}

// ---------------------------------------------------------------------------
// Dynamic machine state serialization (cvar `r_weather_dynamic_state`)
// ---------------------------------------------------------------------------

fn push_f32(out: &mut String, v: f32) {
    // Shortest exact round-trip form of the float (state restores bit-exact).
    out.push_str(&format!("{v}"));
}

/// Serializes a [`DynamicWeatherState`] as a compact `v1;key=value;...`
/// string (class names are identifiers, no separators inside).
pub fn encode_dynamic_state(state: &DynamicWeatherState) -> String {
    let mut out = String::with_capacity(160);
    out.push_str("v1");
    out.push_str(";cur=");
    out.push_str(&state.current);
    out.push_str(";tgt=");
    out.push_str(&state.target);
    out.push_str(";tr=");
    out.push_str(if state.transitioning { "1" } else { "0" });
    out.push_str(";be=");
    push_f32(&mut out, state.blend_elapsed);
    out.push_str(";he=");
    push_f32(&mut out, state.hold_elapsed);
    out.push_str(";t=");
    out.push_str(&format!("{}", state.time));
    out.push_str(";trs=");
    out.push_str(&state.transitions.to_string());
    out.push_str(";rng=");
    out.push_str(&state.rng.to_string());
    out.push_str(";slot=");
    out.push_str(&state.active_slot.to_string());
    out.push_str(";seed=");
    out.push_str(&state.seed.to_string());
    out
}

/// Tolerant parser of [`encode_dynamic_state`]; `None` for junk / missing
/// fields / unknown version.
pub fn decode_dynamic_state(text: &str) -> Option<DynamicWeatherState> {
    let mut parts = text.trim().split(';');
    if parts.next()? != "v1" {
        return None;
    }
    let mut cur = None;
    let mut tgt = None;
    let mut tr = None;
    let mut be = None;
    let mut he = None;
    let mut t = None;
    let mut trs = None;
    let mut rng = None;
    let mut slot = Some(0u8);
    let mut seed = None;
    for kv in parts {
        let (k, v) = kv.split_once('=')?;
        match k {
            "cur" => cur = Some(v.to_owned()),
            "tgt" => tgt = Some(v.to_owned()),
            "tr" => tr = Some(v == "1"),
            "be" => be = v.parse::<f32>().ok(),
            "he" => he = v.parse::<f32>().ok(),
            "t" => t = v.parse::<f64>().ok(),
            "trs" => trs = v.parse::<u64>().ok(),
            "rng" => rng = v.parse::<u64>().ok(),
            "slot" => slot = v.parse::<u8>().ok().map(|s| s.min(23)),
            "seed" => seed = v.parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(DynamicWeatherState {
        current: cur?,
        target: tgt?,
        transitioning: tr?,
        blend_elapsed: be?,
        hold_elapsed: he?,
        time: t?,
        transitions: trs?,
        rng: rng?,
        active_slot: slot?,
        seed: seed?,
    })
}

// ---------------------------------------------------------------------------
// Weather textures (decoded once, reused on every class/hour switch)
// ---------------------------------------------------------------------------

fn cube_atlas_texture(atlas: &DdsCubeAtlas) -> Option<WorldTexture> {
    let fmt = match atlas.format {
        DdsFormatClass::Bc1 => WorldTextureFormat::Bc1,
        DdsFormatClass::Bc2 => WorldTextureFormat::Bc2,
        DdsFormatClass::Bc3 => WorldTextureFormat::Bc3,
        DdsFormatClass::Bc4 => WorldTextureFormat::Bc4,
        DdsFormatClass::Bc5 => WorldTextureFormat::Bc5,
        _ => return None,
    };
    let tex = WorldTexture::compressed(atlas.width, atlas.height, fmt, 1, atlas.data.clone());
    tex.is_valid().then_some(tex)
}

pub(super) fn load_sky_texture(root: &str, name: &str) -> Option<WorldTexture> {
    let asset_root = AssetRoot::open(root).ok()?;
    let vpath = format!("textures/{}.dds", name.replace('\\', "/"));
    let bytes = asset_root.read(&vpath).ok()?;
    let atlas = dds_cube_atlas(&bytes).ok()?;
    cube_atlas_texture(&atlas)
}

pub(super) fn load_clouds_texture(root: &str, name: &str) -> Option<WorldTexture> {
    let asset_root = AssetRoot::open(root).ok()?;
    let vpath = format!("textures/{}.dds", name.replace('\\', "/"));
    crate::level::load_world_texture(&asset_root, &vpath).ok()
}
