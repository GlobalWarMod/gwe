//! Weather effects v2 (plan 38 §2): lightning (`thunderbolt.ltx`), lens
//! flares (`flares.ltx`), the hourly weather cycle (`WeatherDay`, lives in
//! [`crate::sky`]) and the `--weather-fx low|high` switch.
//!
//! Everything here is a pure function of the animation clock
//! (`Renderer::set_time`): a seeded PRNG picks the flash cycle, the bolt
//! shape and the flare offsets, so `--fixed-time` reproduces a frame exactly.
//! The effect quads are built on the CPU (one vertex buffer per view, like
//! the rain streaks) and drawn in ONE additive indexed draw call per view by
//! the canonical `lightning.wgsl` shader. `low` (the default) builds nothing
//! and costs nothing; only `high` enables lightning + flares.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use glam::Mat4;

use crate::sky::Weather;

/// Floats per FX vertex: `pos.xyz` (3) + `uv.xy` (2) + `color.rgba` (4) +
/// `misc.xy` (2; `x` = shape kind 0 = bolt ribbon / 1 = radial glow, `y` =
/// falloff exponent).
pub const FX_VERTEX_FLOATS: usize = 11;
/// Stride of one FX vertex in bytes (matches the `lightning.wgsl` layout).
pub const FX_VERTEX_STRIDE: u32 = (FX_VERTEX_FLOATS * 4) as u32;
/// Maximum number of additive FX quads per view per frame.
pub const FX_MAX_QUADS: usize = 512;
/// Size of the per-view FX uniform (`FxUniform`: `view_proj` + `params`).
pub const FX_UNIFORM_BYTES: u64 = 80;
/// Colour of the lightning bolt and its flash (cool blue-white).
pub const BOLT_COLOR: [f32; 3] = [0.80, 0.86, 1.0];

/// `--weather-fx` / `r_weather_fx` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeatherFxMode {
    /// Default: no lightning, no flares, no extra weather effects (the frame
    /// stays identical to a run without the system).
    Low,
    /// Lightning bolts + flashes, lens flares and any extra effects.
    High,
}

impl WeatherFxMode {
    /// Parses `low` / `high` (case-insensitive).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "low" | "off" | "0" => Some(Self::Low),
            "high" | "on" | "1" => Some(Self::High),
            _ => None,
        }
    }

    /// Canonical name (`low` / `high`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }

    /// `true` when the extra weather effects are enabled.
    pub fn is_high(self) -> bool {
        self == Self::High
    }
}

/// `thunderbolt.ltx` `[thunderbolt_common]` parameters and the collection
/// sections (`[thunderbolt_collection_*]`) of the same parsed file text. One
/// parsed `thunderbolt.ltx` is one *generation*: clones share the diagnosed
/// unknown-collection set, a fresh [`ThunderboltSettings::parse_ltx`] starts
/// a new generation (plan 68 L1).
#[derive(Clone, Debug)]
pub struct ThunderboltSettings {
    /// Bolt elevation range above the horizon in degrees (`altitude = 10,20`).
    pub altitude: [f32; 2],
    /// Azimuth spread around the view heading in degrees (`delta_longitude`).
    pub delta_longitude: f32,
    /// Bolt distance as a fraction of the weather `far_plane` (`min_dist_factor`).
    pub min_dist_factor: f32,
    /// Zigzag lateral deviation in degrees (`tilt`).
    pub tilt: f32,
    /// Probability of a second pulse within one flash (`second_probability`,
    /// the real file has the typo `second_propability` — both are accepted).
    pub second_probability: f32,
    /// Flash addition to the sky colour (`sky_color`).
    pub sky_color: f32,
    /// Flash addition to the sun colour (`sun_color`).
    pub sun_color: f32,
    /// Flash addition to the fog colour (`fog_color`).
    pub fog_color: f32,
    /// Collection section names of this `thunderbolt.ltx` generation
    /// (`thunderbolt_collection_default`, `thunderbolt_collection_stancia`,
    /// ...), lowercase. A weather `thunderbolt` key may only name one of
    /// these to enable lightning.
    collections: Arc<[String]>,
    /// Unknown collection IDs already diagnosed for this generation: one
    /// warning per unknown ID, shared by clones of the settings.
    warned_unknown: Arc<Mutex<BTreeSet<String>>>,
}

impl PartialEq for ThunderboltSettings {
    fn eq(&self, other: &Self) -> bool {
        // The diagnosed set is diagnostic state, not part of the settings.
        self.altitude == other.altitude
            && self.delta_longitude == other.delta_longitude
            && self.min_dist_factor == other.min_dist_factor
            && self.tilt == other.tilt
            && self.second_probability == other.second_probability
            && self.sky_color == other.sky_color
            && self.sun_color == other.sun_color
            && self.fog_color == other.fog_color
            && *self.collections == *other.collections
    }
}

impl Default for ThunderboltSettings {
    fn default() -> Self {
        Self {
            altitude: [10.0, 20.0],
            delta_longitude: 30.0,
            min_dist_factor: 0.94,
            tilt: 17.0,
            second_probability: 0.5,
            sky_color: 0.1,
            sun_color: 0.9,
            fog_color: 0.1,
            collections: Arc::from(Vec::new()),
            warned_unknown: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }
}

impl ThunderboltSettings {
    /// Parses the `[thunderbolt_common]` section and the collection sections
    /// of `thunderbolt.ltx` text; missing or malformed keys keep the defaults
    /// (values are clamped into a sane range: `altitude` 0..80 deg, `tilt`
    /// 0..60 deg, `min_dist_factor` 0.5..0.99, probabilities/multipliers
    /// 0..1). A `[thunderbolt_collection_*]` section with at least one
    /// member section line registers its name as a known collection.
    pub fn parse_ltx(text: &str) -> Self {
        let mut s = Self::default();
        let mut section = String::new();
        let mut collections: Vec<String> = Vec::new();
        let mut pending_collection: Option<String> = None;
        for raw in text.lines() {
            let line = raw.split(';').next().map(str::trim).unwrap_or("");
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(name) = rest.strip_suffix(']') {
                    section = name.trim().to_ascii_lowercase();
                    pending_collection = (section.starts_with("thunderbolt_collection")
                        || section.starts_with("collection_")).then(|| section.clone());
                }
                continue;
            }
            // The first member line of a collection header registers it.
            if let Some(collection) = pending_collection.take() {
                if !collections.contains(&collection) {
                    collections.push(collection);
                }
            }
            if section != "thunderbolt_common" {
                continue;
            }
            let Some(eq) = line.find('=') else {
                continue;
            };
            let key = line[..eq].trim().to_ascii_lowercase();
            let value = line[eq + 1..].trim();
            let num = || value.trim_end_matches(|c: char| c.is_ascii_alphabetic()).trim().parse::<f32>().ok().filter(|v| v.is_finite());
            match key.as_str() {
                "altitude" => {
                    let parts: Vec<f32> = value.split(',').filter_map(|p| p.trim().parse::<f32>().ok().filter(|v| v.is_finite())).collect();
                    if parts.len() >= 2 {
                        let lo = parts[0].clamp(0.0, 80.0);
                        let hi = parts[1].clamp(0.0, 80.0);
                        s.altitude = [lo.min(hi), lo.max(hi)];
                    }
                }
                "delta_longitude" => {
                    if let Some(v) = num() {
                        s.delta_longitude = v.clamp(1.0, 180.0);
                    }
                }
                "min_dist_factor" => {
                    if let Some(v) = num() {
                        s.min_dist_factor = v.clamp(0.5, 0.99);
                    }
                }
                "tilt" => {
                    if let Some(v) = num() {
                        s.tilt = v.clamp(0.0, 60.0);
                    }
                }
                "second_probability" | "second_propability" => {
                    if let Some(v) = num() {
                        s.second_probability = v.clamp(0.0, 1.0);
                    }
                }
                "sky_color" => {
                    if let Some(v) = num() {
                        s.sky_color = v.clamp(0.0, 1.0);
                    }
                }
                "sun_color" => {
                    if let Some(v) = num() {
                        s.sun_color = v.clamp(0.0, 1.0);
                    }
                }
                "fog_color" => {
                    if let Some(v) = num() {
                        s.fog_color = v.clamp(0.0, 1.0);
                    }
                }
                _ => {}
            }
        }
        s.collections = Arc::from(collections);
        s
    }

    /// Collection section names of this parsed `thunderbolt.ltx` generation
    /// (lowercase, in file order).
    pub fn collections(&self) -> &[String] {
        &self.collections
    }

    /// `true` when `collection` names a collection section of this parsed
    /// `thunderbolt.ltx` (case-insensitive; an empty name is never valid:
    /// only an explicit, existing collection enables lightning).
    pub fn has_collection(&self, collection: &str) -> bool {
        let want = collection.trim();
        !want.is_empty() && self.collections.iter().any(|c| c.eq_ignore_ascii_case(want))
    }

    /// Records an unknown collection ID of this generation; returns `true`
    /// the first time that ID is diagnosed (so the caller logs it once per
    /// generation and never again for the same ID).
    fn note_unknown_collection(&self, collection: &str) -> bool {
        let want = collection.trim();
        if want.is_empty() || self.has_collection(want) {
            return false;
        }
        let key = want.to_ascii_lowercase();
        let mut warned = self
            .warned_unknown
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        warned.insert(key)
    }

    /// Number of distinct unknown collection IDs diagnosed for this
    /// generation (diagnostics / tests).
    pub fn diagnosed_unknown_collections(&self) -> usize {
        match self.warned_unknown.lock() {
            Ok(warned) => warned.len(),
            Err(poison) => poison.into_inner().len(),
        }
    }
}

/// One `flares.ltx` section (weather `flares = <section>`): the sun / moon
/// source glow, the wide gradient halo and 3 ghost flares (the file has 6
/// slots; the first 3 are used).
#[derive(Clone, Debug, PartialEq)]
pub struct FlareSettings {
    /// Section name (`flares_default`, `flares_sun_rise`, `flares_moon_amk`, ...).
    pub section: String,
    /// `flares = on` (the ghost lens-flare quads).
    pub flares: bool,
    /// `source = on` (the bright disc at the sun/moon direction).
    pub source: bool,
    /// `source_radius` (0.03 default).
    pub source_radius: f32,
    /// `gradient = on` (the soft halo around the source).
    pub gradient: bool,
    /// `gradient_opacity` (0.7 default).
    pub gradient_opacity: f32,
    /// `gradient_radius` (0.9 default).
    pub gradient_radius: f32,
    /// `flare_opacity` first 3 entries.
    pub flare_opacity: [f32; 3],
    /// `flare_position` first 3 entries (radial offsets, negative = same side).
    pub flare_position: [f32; 3],
    /// `flare_radius` first 3 entries.
    pub flare_radius: [f32; 3],
}

impl Default for FlareSettings {
    fn default() -> Self {
        Self {
            section: String::new(),
            flares: false,
            source: true,
            source_radius: 0.15,
            gradient: true,
            gradient_opacity: 0.7,
            gradient_radius: 0.9,
            flare_opacity: [0.34, 0.26, 0.50],
            flare_position: [1.3, 1.0, 0.5],
            flare_radius: [0.08, 0.12, 0.04],
        }
    }
}

/// Parses the section `section` of `flares.ltx` text; `None` when the section
/// is missing (the caller keeps no flare).
pub fn parse_flare_section(text: &str, section: &str) -> Option<FlareSettings> {
    let want = section.trim().to_ascii_lowercase();
    if want.is_empty() {
        return None;
    }
    let mut current = String::new();
    let mut found = false;
    let mut f = FlareSettings {
        section: section.trim().to_string(),
        ..FlareSettings::default()
    };
    let parse_on = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes");
    for raw in text.lines() {
        let line = raw.split(';').next().map(str::trim).unwrap_or("");
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(name) = rest.strip_suffix(']') {
                current = name.trim().to_ascii_lowercase();
            }
            continue;
        }
        if current != want {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        found = true;
        let key = line[..eq].trim().to_ascii_lowercase();
        let value = line[eq + 1..].trim();
        let first = |n: usize| -> Vec<f32> {
            value
                .split(',')
                .filter_map(|p| p.trim().parse::<f32>().ok().filter(|v| v.is_finite()))
                .take(n)
                .collect()
        };
        let scalar = || value.trim().parse::<f32>().ok().filter(|v| v.is_finite());
        match key.as_str() {
            "flares" => f.flares = parse_on(value),
            "source" => f.source = parse_on(value),
            "gradient" => f.gradient = parse_on(value),
            "source_radius" => {
                if let Some(v) = scalar() {
                    f.source_radius = v.clamp(0.0, 2.0);
                }
            }
            "gradient_opacity" => {
                if let Some(v) = scalar() {
                    f.gradient_opacity = v.clamp(0.0, 1.0);
                }
            }
            "gradient_radius" => {
                if let Some(v) = scalar() {
                    f.gradient_radius = v.clamp(0.0, 4.0);
                }
            }
            "flare_opacity" => {
                let v = first(3);
                if v.len() == 3 {
                    f.flare_opacity = [v[0].clamp(0.0, 1.0), v[1].clamp(0.0, 1.0), v[2].clamp(0.0, 1.0)];
                }
            }
            "flare_position" => {
                let v = first(3);
                if v.len() == 3 {
                    f.flare_position = [v[0].clamp(-4.0, 4.0), v[1].clamp(-4.0, 4.0), v[2].clamp(-4.0, 4.0)];
                }
            }
            "flare_radius" => {
                let v = first(3);
                if v.len() == 3 {
                    f.flare_radius = [v[0].clamp(0.0, 2.0), v[1].clamp(0.0, 2.0), v[2].clamp(0.0, 2.0)];
                }
            }
            _ => {}
        }
    }
    found.then_some(f)
}

/// Effective weather-effects configuration (the `--weather-fx` flags + the
/// weather file keys `bolt_period` / `bolt_duration` / `far_plane` / `flares`
/// and the parsed `thunderbolt.ltx` / `flares.ltx`).
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherFxSettings {
    pub mode: WeatherFxMode,
    /// `r_lightning` / `--no-lightning`.
    pub lightning: bool,
    /// `r_flares` / `--no-flares`.
    pub flares: bool,
    /// Weather `bolt_period` (seconds between flashes; `0` = no lightning).
    pub bolt_period: f32,
    /// Weather `bolt_duration` (seconds a flash lasts).
    pub bolt_duration: f32,
    /// Weather `thunderbolt` key: the `thunderbolt.ltx` collection section
    /// named by the sampled hour (empty = the weather has no collection, or
    /// only the key is missing — no lightning). Lightning is enabled only
    /// when this names an existing collection of [`Self::thunderbolt`].
    pub thunderbolt_collection: String,
    /// Weather / sky `far_plane` in metres (bolt and flare distance).
    pub far_plane: f32,
    /// `thunderbolt.ltx` `[thunderbolt_common]`.
    pub thunderbolt: ThunderboltSettings,
    /// `flares.ltx` section named by the weather `flares` key.
    pub flare: Option<FlareSettings>,
}

impl Default for WeatherFxSettings {
    fn default() -> Self {
        Self {
            mode: WeatherFxMode::Low,
            lightning: true,
            flares: true,
            bolt_period: 0.0,
            bolt_duration: 0.0,
            thunderbolt_collection: String::new(),
            far_plane: 350.0,
            thunderbolt: ThunderboltSettings::default(),
            flare: None,
        }
    }
}

/// Updates the weather-derived FX keys of `fx` from a sampled hour without
/// touching the mode or the enable switches: `bolt_period`, `bolt_duration`,
/// `thunderbolt_collection`, `far_plane` and — when `flares_ltx` is given and
/// the hour names a `flares` section — the parsed flare settings. Used by the
/// hourly weather cycle.
pub fn apply_weather_fx_keys(
    fx: &mut WeatherFxSettings,
    weather: &Weather,
    flares_ltx: Option<&str>,
) {
    fx.bolt_period = weather.bolt_period.max(0.0);
    fx.bolt_duration = weather.bolt_duration.max(0.0);
    adopt_thunderbolt_collection(fx, &weather.thunderbolt);
    if weather.far_plane > 0.0 {
        fx.far_plane = weather.far_plane;
    }
    if let Some(ltx) = flares_ltx {
        if !weather.flares.is_empty() {
            fx.flare = parse_flare_section(ltx, &weather.flares);
        }
    }
}

/// Adopts the sampled weather's `thunderbolt` collection: an empty value
/// disables lightning (no bolt collection), an unknown collection ID disables
/// it too and is diagnosed once per `thunderbolt.ltx` generation (`fx`
/// keeps the diagnosed set shared between its clones).
fn adopt_thunderbolt_collection(fx: &mut WeatherFxSettings, collection: &str) {
    fx.thunderbolt_collection.clear();
    fx.thunderbolt_collection.push_str(collection.trim());
    if fx
        .thunderbolt
        .note_unknown_collection(&fx.thunderbolt_collection)
    {
        let known = fx.thunderbolt.collections();
        log::warn!(
            "weather fx: unknown thunderbolt collection '{}' — lightning disabled (collections in thunderbolt.ltx: {})",
            fx.thunderbolt_collection,
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        );
    }
}

impl WeatherFxSettings {
    /// `true` when the `high` mode is active (cheap early-out for the frame
    /// path: `low` builds no geometry).
    pub fn active(&self) -> bool {
        self.mode.is_high()
    }

    /// `true` when this weather can produce lightning in the current mode:
    /// High mode, the `r_lightning` switch, a positive finite bolt period and
    /// duration, and a `thunderbolt` collection that exists in the parsed
    /// `thunderbolt.ltx` (an empty or unknown collection never flashes, even
    /// with positive numbers — plan 68 L1).
    pub fn lightning_enabled(&self) -> bool {
        self.mode.is_high()
            && self.lightning
            && self.bolt_period.is_finite()
            && self.bolt_period > 0.0
            && self.bolt_duration.is_finite()
            && self.bolt_duration > 0.0
            && self.thunderbolt.has_collection(&self.thunderbolt_collection)
    }

    /// `true` when the flare section draws anything in the current mode.
    pub fn flares_enabled(&self) -> bool {
        self.mode.is_high()
            && self.flares
            && self
                .flare
                .as_ref()
                .is_some_and(|f| f.source || f.flares || f.gradient)
    }

    /// Fills the weather-derived keys (`bolt_period`, `bolt_duration`,
    /// `far_plane`, `flare`) from a parsed weather file, keeping the mode and
    /// the enable switches.
    pub fn with_weather(mut self, weather: Option<&Weather>, flares_ltx: Option<&str>) -> Self {
        if let Some(w) = weather {
            self.bolt_period = w.bolt_period.max(0.0);
            self.bolt_duration = w.bolt_duration.max(0.0);
            adopt_thunderbolt_collection(&mut self, &w.thunderbolt);
            if w.far_plane > 0.0 {
                self.far_plane = w.far_plane;
            }
            if !w.flares.is_empty() {
                self.flare = flares_ltx.and_then(|t| parse_flare_section(t, &w.flares));
            }
        } else {
            self.thunderbolt_collection.clear();
            self.flare = None;
        }
        self
    }
}

// ---------------------------------------------------------------------------
// Deterministic PRNG + flash envelope
// ---------------------------------------------------------------------------

/// SplitMix64 finalizer — the only random source of the weather effects.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic `0..1` random value of `(seed, k)`.
fn rnd(seed: u64, k: u64) -> f32 {
    let h = splitmix64(seed ^ k.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    (h >> 40) as f32 / 16_777_216.0
}

/// Shape of one lightning pulse inside the flash window: fast attack, slow
/// decay, zero outside `[start, start + width]` of the normalized local time.
fn pulse(local: f32, start: f32, width: f32) -> f32 {
    let u = (local - start) / width.max(1e-4);
    if !(0.0..1.0).contains(&u) {
        return 0.0;
    }
    let attack = (u / 0.12).min(1.0);
    attack * (1.0 - u).powf(1.6)
}

/// State of one lightning flash active at the animation time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlashState {
    /// Envelope `0..=1` (0 = no flash).
    pub intensity: f32,
    /// Deterministic shape seed of this flash (same for all views).
    pub seed: u32,
    /// Seconds since the flash started.
    pub age: f32,
}

/// Deterministic lightning schedule: every `period` seconds one flash window
/// of `duration` seconds starts at a seeded random offset inside the cycle;
/// the envelope is a main pulse plus a weaker second pulse with probability
/// `second_probability` (the X-Ray `thunderbolt` multi-strike look).
///
/// Returns `None` between flashes. A pure function of `time`, so
/// `--fixed-time` reproduces the same bolt/flash.
pub fn flash_at(time: f32, period: f32, duration: f32, second_probability: f32) -> Option<FlashState> {
    if !time.is_finite()
        || !period.is_finite()
        || !duration.is_finite()
        || time < 0.0
        || period <= 0.0
        || duration <= 0.0
    {
        return None;
    }
    let period = period.max(0.1);
    let duration = duration.clamp(0.02, period);
    let cycle = (time / period).floor();
    let cycle_u = cycle as u64;
    let span = (period - duration).max(0.0);
    let offset = rnd(cycle_u, 1) * span;
    let local_t = time - cycle * period - offset;
    if local_t < 0.0 || local_t > duration {
        return None;
    }
    let local = local_t / duration;
    let mut intensity = pulse(local, 0.0, 0.42);
    if rnd(cycle_u, 2) < second_probability.clamp(0.0, 1.0) {
        intensity = intensity.max(pulse(local, 0.52, 0.44) * 0.75);
    }
    if intensity <= 1e-4 {
        return None;
    }
    let seed = (cycle_u.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ splitmix64(cycle_u ^ 0xA5A5)) as u32;
    Some(FlashState {
        intensity: intensity.clamp(0.0, 1.0),
        seed: seed | 1,
        age: local_t,
    })
}

// ---------------------------------------------------------------------------
// CPU geometry (one additive quad list per view)
// ---------------------------------------------------------------------------

/// Unit direction from X-Ray `setHP` angles (`azimuth` around Y, `elevation`
/// above the horizon, both radians): `[cos(el)*cos(az), sin(el), cos(el)*sin(az)]`.
fn dir_from_angles(az: f32, el: f32) -> [f32; 3] {
    let ce = el.cos();
    [ce * az.cos(), el.sin(), ce * az.sin()]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 1e-6 && l.is_finite() {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn smoothstep(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Appends one camera-facing quad `p0..p1` of width `2*side` with vertex
/// `uv = (-1|1, y0|y1)`, `color`, `misc`. `out` must have room for 4 vertices.
#[allow(clippy::too_many_arguments)]
fn push_ribbon_quad(
    out: &mut Vec<f32>,
    p0: [f32; 3],
    p1: [f32; 3],
    side: [f32; 3],
    y: (f32, f32),
    color: [f32; 4],
    misc: [f32; 2],
) {
    let corners = [
        ([p0[0] - side[0], p0[1] - side[1], p0[2] - side[2]], [-1.0f32, y.0]),
        ([p0[0] + side[0], p0[1] + side[1], p0[2] + side[2]], [1.0, y.0]),
        ([p1[0] - side[0], p1[1] - side[1], p1[2] - side[2]], [-1.0, y.1]),
        ([p1[0] + side[0], p1[1] + side[1], p1[2] + side[2]], [1.0, y.1]),
    ];
    for (p, uv) in corners {
        out.extend_from_slice(&[
            p[0], p[1], p[2], uv[0], uv[1], color[0], color[1], color[2], color[3], misc[0], misc[1],
        ]);
    }
}

/// Appends one quadrant billboard (`uv` in `[-1, 1]^2`) centred at `centre`
/// with half extents `right` / `up` in metres.
#[allow(clippy::too_many_arguments)]
fn push_billboard(
    out: &mut Vec<f32>,
    centre: [f32; 3],
    right: [f32; 3],
    up: [f32; 3],
    color: [f32; 4],
    misc: [f32; 2],
) {
    let corners = [
        ([-1.0f32, -1.0], [-1.0f32, -1.0]),
        ([1.0, -1.0], [1.0, -1.0]),
        ([-1.0, 1.0], [-1.0, 1.0]),
        ([1.0, 1.0], [1.0, 1.0]),
    ];
    for (uv, _) in corners {
        let p = [
            centre[0] + right[0] * uv[0] + up[0] * uv[1],
            centre[1] + right[1] * uv[0] + up[1] * uv[1],
            centre[2] + right[2] * uv[0] + up[2] * uv[1],
        ];
        out.extend_from_slice(&[
            p[0], p[1], p[2], uv[0], uv[1], color[0], color[1], color[2], color[3], misc[0], misc[1],
        ]);
    }
}

/// Half-width vector of a ribbon quad between `p0` and `p1` as seen from
/// `cam`: `normalize(cross(segment, to_camera)) * half_width`.
fn ribbon_side(p0: [f32; 3], p1: [f32; 3], cam: [f32; 3], half_width: f32) -> [f32; 3] {
    let seg = normalize([p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]]);
    let mid = [
        (p0[0] + p1[0]) * 0.5 - cam[0],
        (p0[1] + p1[1]) * 0.5 - cam[1],
        (p0[2] + p1[2]) * 0.5 - cam[2],
    ];
    let side = normalize(cross(seg, normalize(mid)));
    [side[0] * half_width, side[1] * half_width, side[2] * half_width]
}

/// Appends the procedural lightning bolt of `flash` for a camera at `cam`
/// looking along `fwd` (world space, normalized): a jagged ribbon of `9`
/// segments from the cloud elevation down towards the horizon plus up to 2
/// branches, all at `far_plane * min_dist_factor` from the camera. The bolt
/// azimuth is the camera heading ± `delta_longitude/2`, so each view gets a
/// bolt inside its own frustum. Returns the number of quads appended (0 when
/// `out` is already at [`FX_MAX_QUADS`]).
pub fn push_lightning(
    out: &mut Vec<f32>,
    cam: [f32; 3],
    fwd: [f32; 3],
    flash: &FlashState,
    s: &WeatherFxSettings,
) -> u32 {
    if !flash.intensity.is_finite() || flash.intensity <= 1e-4 || !s.far_plane.is_finite() {
        return 0;
    }
    let tb = &s.thunderbolt;
    let max_quads = FX_MAX_QUADS.saturating_sub(out.len() / (4 * FX_VERTEX_FLOATS));
    if max_quads == 0 {
        return 0;
    }
    let seed = flash.seed as u64;
    let dist = (s.far_plane.max(80.0) * tb.min_dist_factor.clamp(0.5, 0.99)).max(40.0);
    // Azimuth in the `dir_from_angles` convention (`x = cos az, z = sin az`).
    let heading = fwd[2].atan2(fwd[0]);
    let az = heading + (rnd(seed, 10) * 2.0 - 1.0) * tb.delta_longitude.to_radians() * 0.5;
    let base_el = tb.altitude[0].to_radians()
        + rnd(seed, 11) * (tb.altitude[1] - tb.altitude[0]).to_radians();
    let height = 0.30 + 0.14 * rnd(seed, 12);
    let top_el = (base_el + height).min(1.30);
    let bot_el = (top_el - height).max(0.02);
    let tilt = tb.tilt.to_radians();
    let width = (0.009 + 0.005 * rnd(seed, 13)) * dist;
    let intensity = flash.intensity.clamp(0.0, 1.0);
    let mut written = 0u32;
    let mut budget = max_quads;

    // Main channel: a damped lateral random walk in azimuth.
    const SEGMENTS: usize = 9;
    let mut pts: [[f32; 3]; SEGMENTS + 1] = [[0.0; 3]; SEGMENTS + 1];
    let mut lat = 0.0f32;
    for (i, slot) in pts.iter_mut().enumerate() {
        let t = i as f32 / SEGMENTS as f32;
        if i > 0 && i < SEGMENTS {
            lat = (lat * 0.70 + (rnd(seed, 20 + i as u64) * 2.0 - 1.0) * tilt * 0.55).clamp(-tilt, tilt);
        }
        let el = top_el + (bot_el - top_el) * t;
        let a = az + lat;
        let d = dir_from_angles(a, el);
        *slot = [cam[0] + d[0] * dist, cam[1] + d[1] * dist, cam[2] + d[2] * dist];
    }
    for i in 0..SEGMENTS {
        if budget == 0 {
            break;
        }
        let t0 = i as f32 / SEGMENTS as f32;
        let t1 = (i + 1) as f32 / SEGMENTS as f32;
        let fade = (1.0 - t0 * 0.35) * intensity;
        let side = ribbon_side(pts[i], pts[i + 1], cam, width * (0.55 + 0.45 * (1.0 - t0)));
        push_ribbon_quad(
            out,
            pts[i],
            pts[i + 1],
            side,
            (t0, t1),
            [BOLT_COLOR[0], BOLT_COLOR[1], BOLT_COLOR[2], fade],
            [0.0, 1.0],
        );
        written += 1;
        budget -= 1;
    }
    // Branches: 2 forks in the upper half, thinner and dimmer.
    for b in 0..2u64 {
        if budget == 0 {
            break;
        }
        let fork = 1 + (rnd(seed, 40 + b) * 3.0) as usize;
        let dir_sign = if rnd(seed, 42 + b) > 0.5 { 1.0 } else { -1.0 };
        let mut p = pts[fork.min(SEGMENTS - 1)];
        // The branch azimuth starts at the fork's own world azimuth.
        let fork_el = top_el + (bot_el - top_el) * (fork as f32 / SEGMENTS as f32);
        let d_fork = normalize([p[0] - cam[0], p[1] - cam[1], p[2] - cam[2]]);
        let mut a = d_fork[2].atan2(d_fork[0]);
        let mut el = fork_el;
        let bwidth = width * 0.5;
        for j in 0..3u64 {
            if budget == 0 {
                break;
            }
            a += dir_sign * (0.10 + 0.08 * rnd(seed, 50 + b * 7 + j)) + (rnd(seed, 60 + b * 7 + j) * 2.0 - 1.0) * 0.06;
            el -= 0.07 + 0.05 * rnd(seed, 70 + b * 7 + j);
            let d = dir_from_angles(a, el.max(0.02));
            let q = [cam[0] + d[0] * dist, cam[1] + d[1] * dist, cam[2] + d[2] * dist];
            let fade = intensity * (0.62 - 0.12 * j as f32);
            let side = ribbon_side(p, q, cam, bwidth * (1.0 - 0.2 * j as f32));
            push_ribbon_quad(
                out,
                p,
                q,
                side,
                (0.0, 1.0),
                [BOLT_COLOR[0], BOLT_COLOR[1], BOLT_COLOR[2], fade],
                [0.0, 1.0],
            );
            written += 1;
            budget -= 1;
            p = q;
        }
    }
    written
}

/// Camera basis of one view for the flare/lightning builders.
#[derive(Clone, Copy, Debug)]
pub struct FxCamera {
    pub position: [f32; 3],
    /// Unit forward direction.
    pub forward: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
    /// `tan(fov_y / 2)` and `tan(fov_x / 2) = tan_y * aspect`.
    pub tan_y: f32,
    pub tan_x: f32,
    pub view_proj: Mat4,
}

impl FxCamera {
    /// Builds the camera basis from a camera pose + its view-projection.
    pub fn new(position: [f32; 3], target: [f32; 3], up: [f32; 3], fov_y_deg: f32, aspect: f32, view_proj: Mat4) -> Self {
        let forward = normalize([target[0] - position[0], target[1] - position[1], target[2] - position[2]]);
        let right = normalize(cross(forward, up));
        let up = normalize(cross(right, forward));
        let tan_y = (fov_y_deg.to_radians() * 0.5).tan().max(0.05);
        Self {
            position,
            forward,
            right,
            up,
            tan_y,
            tan_x: tan_y * aspect.max(0.05),
            view_proj,
        }
    }
}

/// Appends the sun / moon lens flare of `flare` for one camera: the source
/// disc, the wide gradient halo and up to 3 ghost quads placed along the
/// sun-to-screen-centre line (X-Ray `flares.ltx` layout). Visibility fades
/// smoothly as the sun leaves the view or drops below the horizon and scales
/// with the weather sun intensity, so `--fixed-time` stays deterministic.
/// Returns the number of quads appended.
#[allow(clippy::too_many_arguments)]
pub fn push_flares(
    out: &mut Vec<f32>,
    cam: &FxCamera,
    sun_dir: [f32; 3],
    sun_color: [f32; 3],
    sun_intensity: f32,
    settings: &WeatherFxSettings,
) -> u32 {
    let Some(flare) = settings.flare.as_ref() else {
        return 0;
    };
    if !settings.flares_enabled() {
        return 0;
    }
    let sun = normalize(sun_dir);
    if !sun_intensity.is_finite() || sun_intensity <= 0.01 {
        return 0;
    }
    let facing = dot(cam.forward, sun);
    let fade = smoothstep(0.15, 0.65, facing)
        * smoothstep(-0.02, 0.10, sun[1])
        * (sun_intensity / 0.9).clamp(0.0, 1.0);
    if fade <= 1e-3 {
        return 0;
    }
    let dist = (settings.far_plane.max(80.0) * settings.thunderbolt.min_dist_factor.clamp(0.5, 0.99)).max(40.0);
    let max_quads = FX_MAX_QUADS.saturating_sub(out.len() / (4 * FX_VERTEX_FLOATS));
    if max_quads == 0 {
        return 0;
    }
    let fade_rgb = |k: f32| -> [f32; 4] {
        [
            sun_color[0].max(0.0) * k,
            sun_color[1].max(0.0) * k,
            sun_color[2].max(0.0) * k,
            fade,
        ]
    };
    let center = [
        cam.position[0] + sun[0] * dist,
        cam.position[1] + sun[1] * dist,
        cam.position[2] + sun[2] * dist,
    ];
    let mut written = 0u32;
    let mut budget = max_quads;
    // Angular radius → metres at the flare distance.
    let extent = |radius: f32| -> f32 { dist * (radius * 0.35).clamp(0.0, 1.2).tan() };

    if flare.gradient && budget > 0 && flare.gradient_opacity > 0.005 {
        let r = extent(flare.gradient_radius);
        let right = [cam.right[0] * r, cam.right[1] * r, cam.right[2] * r];
        let up = [cam.up[0] * r, cam.up[1] * r, cam.up[2] * r];
        push_billboard(
            out,
            center,
            right,
            up,
            fade_rgb(flare.gradient_opacity * 0.55),
            [1.0, 1.7],
        );
        written += 1;
        budget -= 1;
    }
    if flare.source && budget > 0 {
        let r = extent(flare.source_radius);
        let right = [cam.right[0] * r, cam.right[1] * r, cam.right[2] * r];
        let up = [cam.up[0] * r, cam.up[1] * r, cam.up[2] * r];
        push_billboard(out, center, right, up, fade_rgb(0.9), [1.0, 2.6]);
        written += 1;
        budget -= 1;
    }
    if flare.flares && budget > 0 {
        // Sun NDC of the view (direction at infinity, 1000 m along the ray).
        let world = [
            cam.position[0] + sun[0] * 1000.0,
            cam.position[1] + sun[1] * 1000.0,
            cam.position[2] + sun[2] * 1000.0,
        ];
        let clip = cam.view_proj * glam::Vec4::new(world[0], world[1], world[2], 1.0);
        if clip.w > 1e-4 {
            let ndc = [clip.x / clip.w, clip.y / clip.w];
            for i in 0..3usize {
                if budget == 0 {
                    break;
                }
                let opacity = flare.flare_opacity[i];
                let radius = flare.flare_radius[i];
                if opacity <= 0.005 || radius <= 0.001 {
                    continue;
                }
                // Ghosts sit on the line through the screen centre: negative
                // `flare_position` stays on the sun side, positive mirrors.
                let gx = -flare.flare_position[i] * ndc[0];
                let gy = -flare.flare_position[i] * ndc[1];
                if gx.abs() > 1.35 || gy.abs() > 1.35 {
                    continue;
                }
                let d = normalize([
                    cam.forward[0] + cam.right[0] * gx * cam.tan_x + cam.up[0] * gy * cam.tan_y,
                    cam.forward[1] + cam.right[1] * gx * cam.tan_x + cam.up[1] * gy * cam.tan_y,
                    cam.forward[2] + cam.right[2] * gx * cam.tan_x + cam.up[2] * gy * cam.tan_y,
                ]);
                let c = [
                    cam.position[0] + d[0] * dist,
                    cam.position[1] + d[1] * dist,
                    cam.position[2] + d[2] * dist,
                ];
                let r = extent(radius) * 1.8;
                let right = [cam.right[0] * r, cam.right[1] * r, cam.right[2] * r];
                let up = [cam.up[0] * r, cam.up[1] * r, cam.up[2] * r];
                push_billboard(out, c, right, up, fade_rgb(opacity * 0.9), [1.0, 3.0]);
                written += 1;
                budget -= 1;
            }
        }
    }
    written
}

/// Builds every weather-effect quad of one view (lightning + flares) into
/// `out` (cleared first) and returns the number of quads (`0` = nothing to
/// draw). Pure function of its inputs.
#[allow(clippy::too_many_arguments)]
pub fn build_fx_vertices(
    out: &mut Vec<f32>,
    cam: &FxCamera,
    flash: Option<&FlashState>,
    sun_dir: [f32; 3],
    sun_color: [f32; 3],
    sun_intensity: f32,
    settings: &WeatherFxSettings,
) -> u32 {
    out.clear();
    if !settings.active() {
        return 0;
    }
    let mut quads = 0u32;
    if settings.lightning_enabled() {
        if let Some(f) = flash {
            quads += push_lightning(out, cam.position, cam.forward, f, settings);
        }
    }
    if settings.flares_enabled() {
        quads += push_flares(out, cam, sun_dir, sun_color, sun_intensity, settings);
    }
    quads
}

#[cfg(test)]
mod tests {
    use super::*;

    const THUNDERBOLT: &str = "\
[thunderbolt_common]
altitude = 10,20
delta_longitude = 30
min_dist_factor = 0.94
tilt = 17
second_propability = 0.5
sky_color = 0.1
sun_color = 0.9
fog_color = 0.1

[thunderbolt_collection_default]
sect_thunderbolt_00
sect_thunderbolt_01

[sect_thunderbolt_00]
lightning_model = dm\\dm_lightning-01.dm
";

    const FLARES: &str = "\
[flares_default]
flare_opacity = 0.340, 0.260, 0.500, 0.420, 0.260, 0.260
flare_position = 1.300, 1.000, 0.500, -0.300, -0.600, -1.000
flare_radius = 0.080, 0.120, 0.040, 0.080, 0.120, 0.300
flares = on
gradient = on
gradient_opacity = 0.7
gradient_radius = 0.9
source = on
source_radius = 0.150

[flares_gradient]
flares = off
source = off
gradient = on
gradient_opacity = 0.7
gradient_radius = 0.7
";

    fn test_cam() -> FxCamera {
        let pos = [0.0, 5.0, 0.0];
        let target = [0.0, 15.0, 60.0];
        let up = [0.0, 1.0, 0.0];
        let cam = |a: f32| {
            let view = glam::camera::rh::view::look_at_mat4(
                glam::Vec3::from_array(pos),
                glam::Vec3::from_array(target),
                glam::Vec3::Y,
            );
            let proj = glam::camera::rh::proj::directx::perspective(60f32.to_radians(), a, 0.05, 1000.0);
            proj * view
        };
        FxCamera::new(pos, target, up, 60.0, 16.0 / 9.0, cam(16.0 / 9.0))
    }

    #[test]
    fn mode_parses_low_and_high() {
        assert_eq!(WeatherFxMode::parse("low"), Some(WeatherFxMode::Low));
        assert_eq!(WeatherFxMode::parse("HIGH"), Some(WeatherFxMode::High));
        assert_eq!(WeatherFxMode::parse("off"), Some(WeatherFxMode::Low));
        assert_eq!(WeatherFxMode::parse("ultra"), None);
        assert!(!WeatherFxMode::Low.is_high());
        assert!(WeatherFxMode::High.is_high());
        assert_eq!(WeatherFxMode::High.as_str(), "high");
    }

    #[test]
    fn thunderbolt_ltx_parses_common_section() {
        let t = ThunderboltSettings::parse_ltx(THUNDERBOLT);
        assert_eq!(t.altitude, [10.0, 20.0]);
        assert_eq!(t.delta_longitude, 30.0);
        assert_eq!(t.min_dist_factor, 0.94);
        assert_eq!(t.tilt, 17.0);
        assert_eq!(t.second_probability, 0.5, "typo key `second_propability` accepted");
        assert_eq!(t.sky_color, 0.1);
        assert_eq!(t.sun_color, 0.9);
        assert_eq!(t.fog_color, 0.1);
        // Real file when the test root is present.
        let path = std::path::Path::new(r"D:\Games\GlobalWarRust\gamedata\configs\weathers\thunderbolt.ltx");
        if let Ok(text) = std::fs::read_to_string(path) {
            let r = ThunderboltSettings::parse_ltx(&text);
            assert_eq!(r.altitude, [10.0, 20.0]);
            assert_eq!(r.tilt, 17.0);
            assert_eq!(r.second_probability, 0.5);
            assert_eq!(r.min_dist_factor, 0.94);
        }
        // Bad/missing values keep the defaults.
        let d = ThunderboltSettings::parse_ltx("[thunderbolt_common]\naltitude = junk\n");
        assert_eq!(d, ThunderboltSettings::default());
        assert_eq!(ThunderboltSettings::parse_ltx(""), ThunderboltSettings::default());
    }

    #[test]
    fn flares_ltx_section_parses() {
        let f = parse_flare_section(FLARES, "flares_default").expect("section");
        assert!(f.flares && f.source && f.gradient);
        assert_eq!(f.flare_opacity, [0.34, 0.26, 0.50]);
        assert_eq!(f.flare_position, [1.3, 1.0, 0.5]);
        assert_eq!(f.flare_radius, [0.08, 0.12, 0.04]);
        assert_eq!(f.source_radius, 0.15);
        assert_eq!(f.gradient_opacity, 0.7);
        assert_eq!(f.gradient_radius, 0.9);
        let g = parse_flare_section(FLARES, "flares_gradient").expect("section");
        assert!(!g.flares && !g.source && g.gradient);
        assert!(parse_flare_section(FLARES, "flares_missing").is_none());
        assert!(parse_flare_section(FLARES, "").is_none());
    }

    #[test]
    fn flash_schedule_is_deterministic_and_bounded() {
        let period = 4.5;
        let duration = 0.35;
        let mut seen = 0u32;
        let mut last: Option<f32> = None;
        for step in 0..2000 {
            let t = step as f32 * 0.01;
            let a = flash_at(t, period, duration, 0.5);
            let b = flash_at(t, period, duration, 0.5);
            assert_eq!(a, b, "flash_at must be deterministic at t={t}");
            if let Some(f) = a {
                seen += 1;
                assert!(f.intensity > 0.0 && f.intensity <= 1.0, "intensity {}", f.intensity);
                assert!(f.age >= 0.0 && f.age <= duration + 1e-4);
                if let Some(prev) = last {
                    assert!(
                        (f.intensity - prev).abs() < 0.5,
                        "envelope jumps at t={t}"
                    );
                }
                last = Some(f.intensity);
            } else {
                last = None;
            }
        }
        // ~0.35 / 4.5 = 7.8 % of the time → ~156 of 2000 samples.
        assert!(seen > 80 && seen < 260, "flash samples {seen}");
        assert!(flash_at(1.0, 0.0, 0.35, 0.5).is_none(), "zero period = no lightning");
        assert!(flash_at(1.0, 4.5, 0.0, 0.5).is_none(), "zero duration = no lightning");
        assert!(flash_at(f32::NAN, 4.5, 0.35, 0.5).is_none());
        // A different seed/period shifts the schedule.
        let a: Vec<f32> = (0..200).map(|i| flash_at(i as f32 * 0.05, 3.0, 0.3, 0.5).map_or(0.0, |f| f.intensity)).collect();
        let b: Vec<f32> = (0..200).map(|i| flash_at(i as f32 * 0.05, 5.0, 0.3, 0.5).map_or(0.0, |f| f.intensity)).collect();
        assert_ne!(a, b);
    }

    #[test]
    fn flash_has_a_second_pulse_with_probability_one() {
        // Locate one flash window and check the envelope has two pulses.
        let period = 2.0;
        let duration = 0.4;
        let mut t0 = None;
        let mut t = 0.0;
        while t < period {
            if flash_at(t, period, duration, 1.0).is_some() {
                t0 = Some(t);
                break;
            }
            t += 0.002;
        }
        let start = t0.expect("one flash per cycle");
        let mut first = 0.0f32;
        let mut second = 0.0f32;
        let mut s = start;
        while s < start + duration {
            if let Some(f) = flash_at(s, period, duration, 1.0) {
                if f.age < duration * 0.5 {
                    first = first.max(f.intensity);
                } else {
                    second = second.max(f.intensity);
                }
            }
            s += 0.002;
        }
        assert!(first > 0.5, "main pulse {first}");
        assert!(second > 0.3, "second pulse {second}");
        // Without the second pulse the second half stays dark.
        let mut tail = 0.0f32;
        let mut s = start;
        while s < start + duration {
            if let Some(f) = flash_at(s, period, duration, 0.0) {
                if f.age >= duration * 0.5 {
                    tail = tail.max(f.intensity);
                }
            }
            s += 0.002;
        }
        assert!(tail <= 1e-4, "no second pulse at probability 0 (got {tail})");
    }

    fn high_settings() -> WeatherFxSettings {
        WeatherFxSettings {
            mode: WeatherFxMode::High,
            lightning: true,
            flares: true,
            bolt_period: 4.5,
            bolt_duration: 0.35,
            thunderbolt_collection: "thunderbolt_collection_default".to_owned(),
            far_plane: 350.0,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            flare: Some(parse_flare_section(FLARES, "flares_default").unwrap()),
        }
    }

    #[test]
    fn low_mode_builds_nothing() {
        let cam = test_cam();
        let mut out = Vec::new();
        let flash = FlashState { intensity: 1.0, seed: 7, age: 0.0 };
        let low = WeatherFxSettings::default();
        assert_eq!(
            build_fx_vertices(&mut out, &cam, Some(&flash), [0.0, 0.5, 0.86], [1.0; 3], 1.0, &low),
            0
        );
        assert!(out.is_empty());
    }

    #[test]
    fn lightning_geometry_is_deterministic_and_finite() {
        let cam = test_cam();
        let s = high_settings();
        let flash = FlashState { intensity: 0.9, seed: 12345, age: 0.05 };
        let mut a = Vec::new();
        let mut b = Vec::new();
        let qa = push_lightning(&mut a, cam.position, cam.forward, &flash, &s);
        let qb = push_lightning(&mut b, cam.position, cam.forward, &flash, &s);
        assert_eq!(qa, qb, "deterministic quad count");
        assert_eq!(a, b, "deterministic vertex data");
        assert!(qa >= 9, "main channel has 9 segments, got {qa}");
        assert!(qa <= 16, "9 segments + 2x3 branches, got {qa}");
        assert_eq!(a.len(), qa as usize * 4 * FX_VERTEX_FLOATS);
        assert!(a.iter().all(|v| v.is_finite()), "non-finite bolt vertex");
        // The bolt sits at far_plane * min_dist_factor from the camera and
        // inside a generous cone around the view heading.
        let dist = s.far_plane * s.thunderbolt.min_dist_factor;
        for v in a.chunks(FX_VERTEX_FLOATS) {
            let p = [v[0] - cam.position[0], v[1] - cam.position[1], v[2] - cam.position[2]];
            let d = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            assert!((d - dist).abs() < dist * 0.15, "bolt vertex at {d} m (expected ~{dist})");
            assert!(dot(normalize(p), cam.forward) > 0.6, "bolt behind the camera");
            assert_eq!(v[9], 0.0, "kind 0 = bolt ribbon");
        }
        // Zero intensity = no geometry.
        let dim = FlashState { intensity: 0.0, ..flash };
        assert_eq!(push_lightning(&mut a, cam.position, cam.forward, &dim, &s), 0);
        // Disabling lightning in high mode removes the bolt: only the flares
        // remain (no kind-0 ribbon vertex).
        let mut off = s.clone();
        off.lightning = false;
        assert!(!off.lightning_enabled());
        let mut out = Vec::new();
        let q_off = build_fx_vertices(&mut out, &cam, Some(&flash), [0.0, 0.5, 0.86], [1.0; 3], 1.0, &off);
        assert!(q_off > 0, "the flares of `flares_default` still draw");
        assert!(
            out.chunks(FX_VERTEX_FLOATS).all(|v| v[9] == 1.0),
            "no bolt ribbon with --no-lightning"
        );
    }

    #[test]
    fn flares_appear_only_when_looking_at_the_sun() {
        let cam = test_cam();
        let s = high_settings();
        let mut out = Vec::new();
        // Sun near the view centre, above the horizon.
        let sun_dir = normalize([0.0, 0.28, 0.96]);
        let q = push_flares(&mut out, &cam, sun_dir, [1.0, 0.93, 0.78], 1.0, &s);
        assert!(q >= 4, "source + gradient + 3 ghosts, got {q}");
        assert_eq!(out.len(), q as usize * 4 * FX_VERTEX_FLOATS);
        assert!(out.iter().all(|v| v.is_finite()));
        assert!(out.chunks(FX_VERTEX_FLOATS).all(|v| v[9] == 1.0), "kind 1 = radial glow");
        assert!(out.chunks(FX_VERTEX_FLOATS).any(|v| v[8] > 0.01), "visible alpha");
        // Same input → identical vertices.
        let mut again = Vec::new();
        assert_eq!(push_flares(&mut again, &cam, sun_dir, [1.0, 0.93, 0.78], 1.0, &s), q);
        assert_eq!(out, again);
        // Sun behind the camera → no flare.
        let mut back = Vec::new();
        assert_eq!(push_flares(&mut back, &cam, normalize([0.0, 0.3, -0.95]), [1.0; 3], 1.0, &s), 0);
        // Sun below the horizon → no flare.
        assert_eq!(push_flares(&mut back, &cam, normalize([0.0, -0.2, 0.98]), [1.0; 3], 1.0, &s), 0);
        // Night / zero sun intensity → no flare.
        assert_eq!(push_flares(&mut back, &cam, sun_dir, [1.0; 3], 0.0, &s), 0);
        // `--no-flares` removes them even in high mode.
        let mut off = s.clone();
        off.flares = false;
        assert!(!off.flares_enabled());
        assert_eq!(push_flares(&mut back, &cam, sun_dir, [1.0; 3], 1.0, &off), 0);
        // `flares = off` + `source = off` section draws nothing at all.
        let mut only_grad = s.clone();
        only_grad.flare = Some(parse_flare_section(FLARES, "flares_gradient").unwrap());
        let mut g = Vec::new();
        let q2 = push_flares(&mut g, &cam, sun_dir, [1.0; 3], 1.0, &only_grad);
        assert!(q2 >= 1, "gradient halo still draws");
        let mut none = s;
        none.flare = Some(FlareSettings { flares: false, source: false, gradient: false, ..FlareSettings::default() });
        assert!(!none.flares_enabled());
        assert_eq!(push_flares(&mut g, &cam, sun_dir, [1.0; 3], 1.0, &none), 0);
    }

    #[test]
    fn with_weather_fills_bolt_keys_and_flare_section() {
        let w = Weather::parse(
            "weather_default_groza",
            "[default_weather_groza_12]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nfar_plane = 350\nthunderbolt = thunderbolt_collection_default\nbolt_period = 4.5\nbolt_duration = 0.35\nflares = flares_default\n",
        )
        .expect("weather");
        let s = WeatherFxSettings {
            mode: WeatherFxMode::High,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        }
        .with_weather(Some(&w), Some(FLARES));
        assert_eq!(s.bolt_period, 4.5);
        assert_eq!(s.bolt_duration, 0.35);
        assert_eq!(s.far_plane, 350.0);
        assert_eq!(s.thunderbolt_collection, "thunderbolt_collection_default");
        assert!(s.lightning_enabled());
        assert!(s.flares_enabled());
        assert_eq!(s.flare.as_ref().map(|f| f.section.as_str()), Some("flares_default"));
        // Positive bolt numbers without a `thunderbolt` collection never
        // enable lightning (plan 68 L1).
        let bare = Weather::parse(
            "weather_default_clear",
            "[default_weather_clear_12]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nbolt_period = 3.0\nbolt_duration = 0.25\n",
        )
        .expect("clear weather");
        let calm = WeatherFxSettings {
            mode: WeatherFxMode::High,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        }
        .with_weather(Some(&bare), Some(FLARES));
        assert!(calm.bolt_period > 0.0 && calm.bolt_duration > 0.0);
        assert_eq!(calm.thunderbolt_collection, "");
        assert!(!calm.lightning_enabled(), "no collection = no lightning");
        // No weather = no flash keys, no flare.
        let empty = WeatherFxSettings {
            mode: WeatherFxMode::High,
            ..WeatherFxSettings::default()
        }
        .with_weather(None, Some(FLARES));
        assert!(!empty.lightning_enabled());
        assert!(empty.flare.is_none());
        assert!(!empty.flares_enabled());
    }

    #[test]
    fn build_fx_vertices_combines_bolt_and_flares_and_caps_the_buffer() {
        let cam = test_cam();
        let s = high_settings();
        let flash = FlashState { intensity: 0.8, seed: 99, age: 0.02 };
        let mut out = Vec::new();
        let q = build_fx_vertices(&mut out, &cam, Some(&flash), normalize([0.0, 0.28, 0.96]), [1.0; 3], 1.0, &s);
        let bolt = push_lightning(&mut Vec::new(), cam.position, cam.forward, &flash, &s);
        let flare = push_flares(&mut Vec::new(), &cam, normalize([0.0, 0.28, 0.96]), [1.0; 3], 1.0, &s);
        assert_eq!(q, bolt + flare);
        assert!(q <= FX_MAX_QUADS as u32);
        assert_eq!(out.len(), q as usize * 4 * FX_VERTEX_FLOATS);
        // Without an active flash the frame keeps the flare only.
        let mut only = Vec::new();
        let q2 = build_fx_vertices(&mut only, &cam, None, normalize([0.0, 0.28, 0.96]), [1.0; 3], 1.0, &s);
        assert_eq!(q2, flare);
    }

    #[test]
    fn weather_fx_keys_follow_the_sampled_hour() {
        let ltx = "[flares_sun_rise]\nsource_blend = 1\ngradient = flares_gradient1\n[flares_moon_amk]\nsource_blend = 1\ngradient = flares_gradient2\n";
        let w = Weather::parse(
            "weather_h",
            "[h_09]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nthunderbolt = thunderbolt_collection_default\nbolt_period = 4.0\nbolt_duration = 0.25\nfar_plane = 450\nflares = flares_sun_rise\n",
        )
        .expect("weather");
        let mut fx = WeatherFxSettings {
            mode: WeatherFxMode::High,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        };
        apply_weather_fx_keys(&mut fx, &w, Some(ltx));
        // Day hour: lightning keys, collection, far plane and the flare
        // section change.
        assert_eq!(fx.bolt_period, 4.0);
        assert_eq!(fx.bolt_duration, 0.25);
        assert_eq!(fx.thunderbolt_collection, "thunderbolt_collection_default");
        assert!(fx.lightning_enabled());
        assert_eq!(fx.far_plane, 450.0);
        assert_eq!(fx.flare.as_ref().map(|f| f.section.as_str()), Some("flares_sun_rise"));
        // Night hour: no bolts, no collection, zero far plane keeps the
        // previous value.
        let night = Weather::parse(
            "weather_h",
            "[h_02]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nbolt_period = 3.0\nbolt_duration = 0.25\nfar_plane = 0\nflares = flares_moon_amk\n",
        )
        .expect("night");
        apply_weather_fx_keys(&mut fx, &night, Some(ltx));
        assert_eq!(fx.bolt_period, 3.0);
        assert_eq!(fx.thunderbolt_collection, "", "missing key clears the collection");
        assert!(!fx.lightning_enabled(), "positive numbers without a collection stay off");
        assert_eq!(fx.far_plane, 450.0, "zero far_plane keeps the previous value");
        assert_eq!(fx.flare.as_ref().map(|f| f.section.as_str()), Some("flares_moon_amk"));
        // Mode / enable switches are never touched.
        assert_eq!(fx.mode, WeatherFxMode::High);
        assert!(fx.flares);
        // Without flares.ltx the current flare section is kept.
        let mut keep = fx.clone();
        apply_weather_fx_keys(&mut keep, &w, None);
        assert_eq!(keep.flare.as_ref().map(|f| f.section.as_str()), Some("flares_moon_amk"));
        assert_eq!(keep.bolt_period, 4.0);
        assert!(keep.lightning_enabled(), "collection restored with the day hour");
    }

    /// Synthetic weather section with `thunderbolt` key text (`""` = absent).
    fn l1_weather(thunderbolt: &str) -> Weather {
        Weather::parse(
            "weather_synthetic",
            &format!(
                "[w_12]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nbolt_period = 3.0\nbolt_duration = 0.25\n{thunderbolt}\n"
            ),
        )
        .expect("synthetic weather")
    }

    fn l1_fx(weather: &Weather) -> WeatherFxSettings {
        WeatherFxSettings {
            mode: WeatherFxMode::High,
            lightning: true,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        }
        .with_weather(Some(weather), None)
    }

    #[test]
    fn l1_synthetic_thunderbolt_sections_gate_lightning() {
        // 1. Explicitly empty `thunderbolt =` → no lightning despite the
        //    positive period/duration.
        let empty = l1_weather("thunderbolt =");
        assert_eq!(empty.thunderbolt, "");
        let fx = l1_fx(&empty);
        assert!(fx.bolt_period > 0.0 && fx.bolt_duration > 0.0);
        assert!(!fx.lightning_enabled(), "empty collection must not flash");

        // 2. Absent key (old custom weather file): compatibility rule is the
        //    X-Ray default — the same as an explicitly empty value.
        let absent = l1_weather("");
        assert_eq!(absent.thunderbolt, "");
        let fx_absent = l1_fx(&absent);
        assert!(fx_absent.bolt_period > 0.0 && fx_absent.bolt_duration > 0.0);
        assert!(!fx_absent.lightning_enabled(), "absent key must not flash");

        // 3. Unknown collection ID: no lightning, diagnosed once per
        //    `thunderbolt.ltx` generation (clones share the diagnosed set; a
        //    fresh parse is a new generation).
        let unknown = l1_weather("thunderbolt = thunderbolt_collection_bogus");
        assert_eq!(unknown.thunderbolt, "thunderbolt_collection_bogus");
        let mut fx = WeatherFxSettings {
            mode: WeatherFxMode::High,
            lightning: true,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        };
        apply_weather_fx_keys(&mut fx, &unknown, None);
        assert_eq!(fx.thunderbolt_collection, "thunderbolt_collection_bogus");
        assert!(!fx.lightning_enabled(), "unknown collection must not flash");
        assert_eq!(fx.thunderbolt.diagnosed_unknown_collections(), 1);
        let mut again = fx.clone();
        apply_weather_fx_keys(&mut again, &unknown, None);
        assert_eq!(
            again.thunderbolt.diagnosed_unknown_collections(),
            1,
            "same generation diagnoses the ID once"
        );
        let mut next = WeatherFxSettings {
            mode: WeatherFxMode::High,
            thunderbolt: ThunderboltSettings::parse_ltx(THUNDERBOLT),
            ..WeatherFxSettings::default()
        };
        apply_weather_fx_keys(&mut next, &unknown, None);
        assert_eq!(
            next.thunderbolt.diagnosed_unknown_collections(),
            1,
            "a new thunderbolt.ltx generation diagnoses the ID again"
        );

        // 4. Correct collection: lightning enabled.
        let correct = l1_weather("thunderbolt = thunderbolt_collection_default");
        assert_eq!(correct.thunderbolt, "thunderbolt_collection_default");
        let fx_ok = l1_fx(&correct);
        assert_eq!(fx_ok.thunderbolt_collection, "thunderbolt_collection_default");
        assert!(fx_ok.lightning_enabled());

        // Without a collection the flash builds no vertices even when a
        // flash state is supplied.
        let cam = test_cam();
        let flash = FlashState { intensity: 0.9, seed: 5, age: 0.01 };
        let mut out = Vec::new();
        let calm = l1_fx(&empty);
        let q = build_fx_vertices(&mut out, &cam, Some(&flash), normalize([0.0, 0.28, 0.96]), [1.0; 3], 1.0, &calm);
        assert_eq!(q, 0, "no bolts and no flare section without a collection");
        assert!(out.is_empty());

        // `with_weather(None)` clears the adopted collection.
        let cleared = l1_fx(&correct).with_weather(None, None);
        assert_eq!(cleared.thunderbolt_collection, "");
        assert!(!cleared.lightning_enabled());
    }

    #[test]
    fn l1_real_weather_files_gate_bolts_by_thunderbolt_collection() {
        let dir = [r"C:\Games\stalker\GW\GlobalWar", r"D:\Games\GlobalWarRust"]
            .iter()
            .map(|root| {
                std::path::Path::new(root)
                    .join("gamedata")
                    .join("configs")
                    .join("weathers")
            })
            .find(|dir| dir.join("weather_default_clear.ltx").is_file());
        let Some(dir) = dir else {
            return;
        };
        let thunderbolt_text =
            std::fs::read_to_string(dir.join("thunderbolt.ltx")).expect("thunderbolt.ltx");
        let thunderbolt = ThunderboltSettings::parse_ltx(&thunderbolt_text);
        assert!(
            thunderbolt.has_collection("thunderbolt_collection_default"),
            "collections: {:?}",
            thunderbolt.collections()
        );
        assert!(thunderbolt.has_collection("thunderbolt_collection_stancia"));
        let mut checked = 0usize;
        for (file, expect_collection) in [
            ("weather_default_clear.ltx", None),
            ("weather_default_rain.ltx", None),
            ("weather_default_pasmurno.ltx", None),
            ("weather_default_groza.ltx", Some("thunderbolt_collection_default")),
        ] {
            let text = std::fs::read_to_string(dir.join(file)).expect("weather file");
            let day = crate::sky::WeatherDay::parse(file.trim_end_matches(".ltx"), &text)
                .expect("weather day");
            for hour in 0..24 {
                let w = day.hours[hour].as_ref().expect("hour section");
                checked += 1;
                match expect_collection {
                    None => assert!(
                        w.thunderbolt.is_empty(),
                        "{file} hour {hour}: unexpected thunderbolt '{}'",
                        w.thunderbolt
                    ),
                    Some(id) => assert_eq!(w.thunderbolt, id, "{file} hour {hour}"),
                }
                let fx = WeatherFxSettings {
                    mode: WeatherFxMode::High,
                    lightning: true,
                    thunderbolt: ThunderboltSettings::parse_ltx(&thunderbolt_text),
                    ..WeatherFxSettings::default()
                }
                .with_weather(Some(w), None);
                assert!(
                    fx.bolt_period > 0.0 && fx.bolt_duration > 0.0,
                    "{file} hour {hour}: expected positive bolt numbers"
                );
                if expect_collection.is_some() {
                    assert!(
                        fx.lightning_enabled(),
                        "{file} hour {hour}: groza must allow lightning"
                    );
                } else {
                    assert!(
                        !fx.lightning_enabled(),
                        "{file} hour {hour}: clear/rain/pasmurno must not flash (bolt_period {}, bolt_duration {})",
                        fx.bolt_period,
                        fx.bolt_duration
                    );
                }
            }
        }
        assert_eq!(checked, 96, "4 files x 24 hourly sections");
    }
}
