//! Cloud weather profiles, layer decks, wind and the CPU reference
//! (`plans/38-clouds-and-weather.md` §1.3–§1.6, §1.8). Part of the cloud
//! system: the settings/presets live in [`crate::clouds`], the WGSL in
//! [`crate::clouds_wgsl`].

use crate::clouds::{
    noise_sample, CloudMode, CloudProfileKind, CloudQuality, CloudSettings, CloudType,
    CLOUD_LAYERS_MAX, CLOUD_MODE_LEGACY, CLOUD_UNIFORM_FLOATS,
};
use crate::sky::Weather;

// ---------------------------------------------------------------------------
// Weather -> profile mapping (plan §1.3)
// ---------------------------------------------------------------------------

/// One cloud layer deck: a flat virtual plane at `altitude` metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudLayer {
    pub kind: CloudType,
    /// Virtual layer altitude in metres.
    pub altitude: f32,
    /// Metres covered by one noise tile.
    pub scale: f32,
    /// Wind-direction stretch of the noise (cirrus wisps: 5–8).
    pub stretch: f32,
    /// Drift speed factor (lower layers drift visibly faster).
    pub speed: f32,
    /// Base coverage `0..1` (threshold = `1 - coverage`).
    pub coverage: f32,
    /// Maximum opacity `0..1`.
    pub opacity: f32,
    /// Density edge softness (small = crisp cumulus, large = flat veil).
    pub sharpness: f32,
    /// Cyclone swirl strength (`0` = off).
    pub swirl: f32,
    /// Linear RGB tint.
    pub tint: [f32; 3],
    /// Noise channel: `0` smooth FBM, `1` puffy domes, `2` ridged cirrus.
    pub channel: f32,
}

/// Weather profile: the ordered layer deck (far/high → near/low) plus the
/// cloud shadow parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudProfile {
    pub name: &'static str,
    pub kind: CloudProfileKind,
    /// Layers ordered from the highest (drawn first) to the lowest.
    pub layers: Vec<CloudLayer>,
    /// Ground shadow strength at full sun (`0` = no cloud shadows).
    pub shadow_strength: f32,
    pub shadow_lo: f32,
    pub shadow_hi: f32,
    /// `> 0.5` = soft edge (second noise tap, wide smoothstep).
    pub shadow_soft: f32,
    /// Storm darkening `0..1`.
    pub storm: f32,
    /// Global RGB tint (weather `clouds_color`).
    pub tint: [f32; 3],
}

impl CloudProfile {
    /// Empty profile: no layers, no shadows (renderer default — keeps the
    /// frame identical to a run without clouds).
    pub fn empty() -> Self {
        Self {
            name: "none",
            kind: CloudProfileKind::Clear,
            layers: Vec::new(),
            shadow_strength: 0.0,
            shadow_lo: 0.3,
            shadow_hi: 0.7,
            shadow_soft: 0.0,
            storm: 0.0,
            tint: [1.0, 1.0, 1.0],
        }
    }
}

/// Built-in weather → cloud profile mapping (plan §1.3).
pub struct CloudProfiles;

impl CloudProfiles {
    /// Built-in profile of one kind.
    pub fn by_kind(kind: CloudProfileKind) -> CloudProfile {
        let cirrus = |coverage: f32, opacity: f32| CloudLayer {
            kind: CloudType::Cirrus,
            altitude: 8800.0,
            scale: 17_000.0,
            stretch: 6.0,
            speed: 0.45,
            coverage,
            opacity,
            sharpness: 0.18,
            swirl: 0.0,
            tint: [0.96, 0.97, 1.0],
            channel: 2.0,
        };
        match kind {
            CloudProfileKind::Clear => CloudProfile {
                name: "clear",
                kind,
                // Scattered fair-weather cumulus. A single low deck is
                // enough to break up direct sunlight over a playable area.
                layers: vec![CloudLayer {
                    kind: CloudType::Cumulus,
                    altitude: 1300.0,
                    scale: 1720.0,
                    stretch: 1.18,
                    speed: 1.0,
                    coverage: 0.30,
                    opacity: 0.81,
                    sharpness: 0.09,
                    swirl: 0.0,
                    tint: [1.0, 1.0, 1.0],
                    channel: 1.0,
                }],
                shadow_strength: 0.78,
                shadow_lo: 0.30,
                shadow_hi: 0.70,
                shadow_soft: 0.0,
                storm: 0.0,
                tint: [1.0, 1.0, 1.0],
            },
            CloudProfileKind::Cirrus => CloudProfile {
                name: "cirrus",
                kind,
                layers: vec![cirrus(0.45, 0.55)],
                shadow_strength: 0.06,
                shadow_lo: 0.35,
                shadow_hi: 0.90,
                shadow_soft: 0.8,
                storm: 0.0,
                tint: [1.0, 1.0, 1.0],
            },
            CloudProfileKind::Altocumulus => CloudProfile {
                name: "altocumulus",
                kind,
                layers: vec![
                    cirrus(0.25, 0.35),
                    CloudLayer {
                        kind: CloudType::Altocumulus,
                        altitude: 4200.0,
                        scale: 6200.0,
                        stretch: 1.8,
                        speed: 0.7,
                        coverage: 0.40,
                        opacity: 0.55,
                        sharpness: 0.22,
                        swirl: 0.0,
                        tint: [0.93, 0.95, 0.99],
                        channel: 1.0,
                    },
                ],
                shadow_strength: 0.20,
                shadow_lo: 0.32,
                shadow_hi: 0.82,
                shadow_soft: 0.4,
                storm: 0.05,
                tint: [1.0, 1.0, 1.0],
            },
            CloudProfileKind::Cumulus => CloudProfile {
                name: "cumulus",
                kind,
                layers: vec![
                    cirrus(0.25, 0.40),
                    CloudLayer {
                        kind: CloudType::Cumulus,
                        altitude: 1500.0,
                        scale: 4200.0,
                        stretch: 1.4,
                        speed: 1.0,
                        coverage: 0.42,
                        opacity: 0.95,
                        sharpness: 0.14,
                        swirl: 0.0,
                        tint: [1.0, 0.99, 0.96],
                        channel: 1.0,
                    },
                ],
                shadow_strength: 0.45,
                shadow_lo: 0.30,
                shadow_hi: 0.62,
                shadow_soft: 0.15,
                storm: 0.0,
                tint: [1.0, 1.0, 1.0],
            },
            CloudProfileKind::Mixed => {
                let mut deck = Self::by_kind(CloudProfileKind::Cumulus);
                deck.kind = kind;
                deck.name = kind.as_str();
                let mut middle = Self::by_kind(CloudProfileKind::Altocumulus).layers[1];
                middle.coverage = 0.32;
                middle.opacity = 0.45;
                deck.layers.insert(1, middle);
                deck
            }
            CloudProfileKind::Stratus => CloudProfile {
                name: "stratus",
                kind,
                layers: vec![CloudLayer {
                    kind: CloudType::Stratus,
                    altitude: 1050.0,
                    scale: 11_000.0,
                    stretch: 1.2,
                    speed: 1.1,
                    coverage: 0.95,
                    opacity: 0.97,
                    sharpness: 0.38,
                    swirl: 0.0,
                    tint: [0.82, 0.84, 0.88],
                    channel: 0.0,
                }],
                shadow_strength: 0.20,
                shadow_lo: 0.35,
                shadow_hi: 0.90,
                shadow_soft: 0.7,
                storm: 0.25,
                tint: [1.0, 1.0, 1.0],
            },
            CloudProfileKind::Nimbus => CloudProfile {
                name: "nimbus",
                kind,
                layers: vec![
                    CloudLayer {
                        kind: CloudType::Nimbus,
                        altitude: 3000.0,
                        scale: 8000.0,
                        stretch: 1.6,
                        speed: 0.75,
                        coverage: 0.96,
                        opacity: 0.90,
                        sharpness: 0.45,
                        swirl: 0.0,
                        tint: [0.62, 0.65, 0.72],
                        channel: 0.0,
                    },
                    CloudLayer {
                        kind: CloudType::Nimbus,
                        altitude: 950.0,
                        scale: 6500.0,
                        stretch: 1.3,
                        speed: 1.15,
                        coverage: 1.0,
                        opacity: 1.0,
                        sharpness: 0.40,
                        swirl: 0.0,
                        tint: [0.52, 0.55, 0.62],
                        channel: 1.0,
                    },
                ],
                shadow_strength: 0.22,
                shadow_lo: 0.30,
                shadow_hi: 0.95,
                shadow_soft: 0.8,
                storm: 0.5,
                tint: [0.92, 0.94, 0.98],
            },
            CloudProfileKind::Storm => CloudProfile {
                name: "storm",
                kind,
                layers: vec![
                    CloudLayer {
                        kind: CloudType::Cyclone,
                        altitude: 3200.0,
                        scale: 9000.0,
                        stretch: 2.2,
                        speed: 0.80,
                        coverage: 1.0,
                        opacity: 0.95,
                        sharpness: 0.50,
                        swirl: 1.0,
                        tint: [0.50, 0.54, 0.64],
                        channel: 0.0,
                    },
                    CloudLayer {
                        kind: CloudType::Cyclone,
                        altitude: 1000.0,
                        scale: 6000.0,
                        stretch: 1.4,
                        speed: 1.2,
                        coverage: 1.0,
                        opacity: 1.0,
                        sharpness: 0.38,
                        swirl: 0.45,
                        tint: [0.45, 0.48, 0.58],
                        channel: 1.0,
                    },
                ],
                shadow_strength: 0.18,
                shadow_lo: 0.25,
                shadow_hi: 0.98,
                shadow_soft: 1.0,
                storm: 0.8,
                tint: [0.86, 0.89, 0.96],
            },
        }
    }

    /// Maps a weather file onto the cloud profile: the weather name selects
    /// the STALKER profile (`weather_default_clear` → clear, `weather_default`
    /// → cumulus, `..._pasmurno` → stratus, `..._rain` → nimbus,
    /// `..._groza` → storm); unknown names fall back to the `clouds_color` /
    /// `rain_density` attributes. The layer tint is dimmed by the weather
    /// `clouds_color` relative to the clear-weather `0.675` reference.
    pub fn for_weather(w: &Weather) -> CloudProfile {
        let name = w.name.to_ascii_lowercase();
        let kind = if name.contains("clear") {
            CloudProfileKind::Clear
        } else if name.contains("groza")
            || name.contains("storm")
            || name.contains("thunder")
            || name.contains("surge")
        {
            CloudProfileKind::Storm
        } else if name.contains("rain") {
            CloudProfileKind::Nimbus
        } else if name.contains("pasmurno") || name.contains("overcast") || name.contains("cloudy")
        {
            CloudProfileKind::Stratus
        } else if name.contains("default") {
            CloudProfileKind::Cumulus
        } else if w.rain_density >= 0.5 {
            CloudProfileKind::Nimbus
        } else if w.clouds_alpha >= 0.82 {
            CloudProfileKind::Stratus
        } else if w.clouds_alpha >= 0.5 {
            CloudProfileKind::Altocumulus
        } else if w.clouds_alpha <= 0.25 {
            CloudProfileKind::Clear
        } else {
            CloudProfileKind::Cumulus
        };
        let mut p = Self::by_kind(kind);
        let k = 0.675f32;
        p.tint = [
            (w.clouds_color[0] / k).clamp(0.7, 1.15),
            (w.clouds_color[1] / k).clamp(0.7, 1.15),
            (w.clouds_color[2] / k).clamp(0.7, 1.15),
        ];
        p
    }
}

/// Applies the [`CloudSettings`] filters (allowed `types`, `min_altitude`,
/// `max_layers`, `quality` layer cap) and forced profile selection to a
/// weather profile, returning the deck actually uploaded to the GPU.
pub fn effective_profile(profile: &CloudProfile, settings: &CloudSettings) -> CloudProfile {
    let s = settings.sanitized();
    let mut p = if let CloudMode::Profile(kind) = s.mode {
        CloudProfiles::by_kind(kind)
    } else {
        profile.clone()
    };
    if !s.enabled || matches!(s.mode, CloudMode::Off | CloudMode::Legacy) {
        p.layers.clear();
        p.shadow_strength = 0.0;
        return p;
    }
    let cap = s
        .max_layers
        .map(|v| v as usize)
        .unwrap_or(CLOUD_LAYERS_MAX)
        .min(s.quality.max_layers())
        .min(CLOUD_LAYERS_MAX);
    p.layers.retain(|l| {
        if let Some(mask) = s.types {
            if mask & l.kind.bit() == 0 {
                return false;
            }
        }
        if let Some(min_alt) = s.min_altitude {
            if l.altitude < min_alt {
                return false;
            }
        }
        true
    });
    p.layers.sort_by(|a, b| b.altitude.partial_cmp(&a.altitude).unwrap());
    // Keep the low deck when the quality limit removes the middle one.
    if p.kind == CloudProfileKind::Mixed && cap == 2 && p.layers.len() == 3 {
        p.layers.remove(1);
    }
    p.layers.truncate(cap);
    let visible: f32 = if p.layers.is_empty() { 0.0 } else { 1.0 };
    p.shadow_strength *= s.shadow_strength_scale.min(1.0) * visible * (1.0 - 0.75 * p.storm);
    p
}

/// Analytic coverage fraction of a profile under `settings` (`0..1`):
/// the share of the sky covered by at least one layer (CPU reference for
/// the tests and for the debug log).
pub fn coverage_fraction(profile: &CloudProfile, settings: &CloudSettings) -> f32 {
    let s = settings.sanitized();
    let mut open = 1.0f32;
    for l in &profile.layers {
        let cov = (l.coverage * s.density_scale).clamp(0.0, 1.0);
        let op = (l.opacity * s.opacity_scale).clamp(0.0, 1.0);
        open *= 1.0 - cov * op;
    }
    1.0 - open
}

// ---------------------------------------------------------------------------
// Wind + uniform packing
// ---------------------------------------------------------------------------

/// Cloud drift: unit wind direction in world XZ + cloud speed in m/s.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudWeather {
    pub wind_dir: [f32; 2],
    pub wind_speed: f32,
}

impl Default for CloudWeather {
    fn default() -> Self {
        Self {
            wind_dir: [1.0, 0.0],
            wind_speed: 5.0,
        }
    }
}

impl CloudWeather {
    /// Derives the cloud drift from the weather `wind_velocity` (m/s) and
    /// `wind_direction` (degrees, as written in the weather file). Clouds
    /// drift slower than the surface wind (`0.35x`); a calm / missing wind
    /// keeps a gentle deterministic drift.
    pub fn from_weather(velocity: f32, direction_deg: f32) -> Self {
        let v = if velocity.is_finite() { velocity } else { 0.0 };
        let d = if direction_deg.is_finite() {
            direction_deg.to_radians()
        } else {
            0.0
        };
        if v > 0.01 {
            Self {
                wind_dir: [d.cos(), d.sin()],
                wind_speed: (v * 0.35).clamp(1.5, 24.0),
            }
        } else {
            Self::default()
        }
    }
}

/// Packs the per-view `CloudUniform` (see `clouds_wgsl`): 5 header `vec4` +
/// 3 layer `vec4` triples (high layer first).
pub fn pack_cloud_uniform(
    settings: &CloudSettings,
    profile: &CloudProfile,
    weather: CloudWeather,
    time: f32,
) -> [f32; CLOUD_UNIFORM_FLOATS] {
    pack_cloud_view(settings, profile, weather, time, false, false)
}

pub(crate) fn pack_cloud_view(
    settings: &CloudSettings,
    profile: &CloudProfile,
    weather: CloudWeather,
    time: f32,
    relief: bool,
    volume: bool,
) -> [f32; CLOUD_UNIFORM_FLOATS] {
    let s = settings.sanitized();
    let mut out = [0.0f32; CLOUD_UNIFORM_FLOATS];
    let mode = if !s.enabled {
        0.0
    } else {
        match s.mode {
            CloudMode::Off => 0.0,
            CloudMode::Legacy => CLOUD_MODE_LEGACY,
            _ => 1.0,
        }
    };
    let count = if mode > 1.5 || mode < 0.5 {
        0
    } else {
        profile.layers.len().min(CLOUD_LAYERS_MAX)
    };
    out[56] = 1.0; // Default edge width for standalone users.
    out[0] = mode;
    out[1] = if s.quality == CloudQuality::High {
        1.0
    } else {
        0.0
    };
    out[2] = count as f32;
    out[3] = s.horizon_fade;
    out[4] = s.scale;
    out[5] = s.density_scale;
    out[6] = s.opacity_scale;
    // Spare component of shape. Keep the legacy layer offsets and path at 0.
    if relief && count > 0 {
        out[7] = if volume && s.quality == CloudQuality::High { 2.0 } else { 1.0 };
    }
    out[8] = weather.wind_dir[0];
    out[9] = weather.wind_dir[1];
    out[10] = weather.wind_speed * s.speed_scale;
    out[11] = if time.is_finite() { time } else { 0.0 };
    out[12] = profile.tint[0];
    out[13] = profile.tint[1];
    out[14] = profile.tint[2];
    out[15] = profile.storm;
    let shadow = mode > 0.5 && mode < 1.5;
    out[16] = if shadow { profile.shadow_strength } else { 0.0 };
    out[17] = profile.shadow_lo;
    out[18] = profile.shadow_hi;
    out[19] = profile.shadow_soft;
    // Select the three highest decks without allocating a Vec per camera.
    let mut layers: [Option<&CloudLayer>; CLOUD_LAYERS_MAX] = [None; CLOUD_LAYERS_MAX];
    for layer in &profile.layers {
        let mut candidate = layer;
        for slot in &mut layers[..count] {
            match slot {
                None => {
                    *slot = Some(candidate);
                    break;
                }
                Some(prev) if candidate.altitude > prev.altitude => {
                    std::mem::swap(prev, &mut candidate);
                }
                _ => {}
            }
        }
    }
    for (i, l) in layers.into_iter().flatten().enumerate() {
        let o = 20 + i * 12;
        out[o..o + 4].copy_from_slice(&[l.altitude, l.scale, l.stretch, l.speed]);
        out[o + 4..o + 8].copy_from_slice(&[l.coverage, l.opacity, l.sharpness, l.swirl]);
        // The storm deck also uses Worley noise. Identify puffs by type,
        // never by noise channel, tint or an assumed cloud altitude.
        let channel = match (relief, l.kind) {
            (true, CloudType::Cumulus) => 3.0,
            (true, CloudType::Altocumulus) => 4.0,
            _ => l.channel,
        };
        out[o + 8..o + 12].copy_from_slice(&[l.tint[0], l.tint[1], l.tint[2], channel]);
    }
    out
}

/// Relative humidity is a local air-mass parameter, independent of surface
/// wetness. Updraft is a multiplier on the solar heating response.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudConvection {
    pub enabled: bool,
    pub humidity: f32,
    pub updraft: f32,
}

impl Default for CloudConvection {
    fn default() -> Self {
        Self { enabled: true, humidity: 0.6, updraft: 1.0 }
    }
}

impl CloudConvection {
    pub(crate) fn apply(self, out: &mut [f32; CLOUD_UNIFORM_FLOATS], sun: [f32; 4]) {
        if out[7] == 0.0 && out[2] > 0.0 {
            return; // Old one-tap path still uses the three shadow thresholds.
        }
        // Reuse the unused shadow thresholds. The +2 marker distinguishes
        // this from older writers even when the sun is completely dark.
        for (dst, dir) in out[17..20].iter_mut().zip(sun) {
            *dst = dir * (2.0 + sun[3]);
        }
        if !self.enabled || out[7] == 0.0 {
            return;
        }

        let defaults = Self::default();
        let rh = if self.humidity.is_finite() {
            self.humidity.clamp(0.05, 1.0)
        } else {
            defaults.humidity
        };
        let lift = if self.updraft.is_finite() {
            self.updraft.clamp(0.0, 3.0)
        } else {
            defaults.updraft
        };
        // Approximate lifting condensation level. Linearise log saturation
        // pressure around room temperature (0.065/K) and use an 8 K/km
        // difference between parcel and dew-point lapse rates.
        let base = (-rh.ln() / (0.065 * 0.008)).clamp(420.0, 2650.0);
        let solar = smoothstep(0.04, 0.26, sun[1] * sun[3]);
        let buoyancy = lift * solar;
        let moisture = smoothstep(0.18, 0.8, rh);
        let count = out[2] as usize;
        for deck in out[20..].chunks_exact_mut(12).take(count) {
            if deck[11] < 2.5 || deck[7] > 0.0 {
                continue; // Only the two convective tags, never storm swirl.
            }
            let upper = deck[11] > 3.5;
            let depth = (160.0 + 420.0 * buoyancy * moisture)
                * if upper { 0.5 } else { 1.0 };
            // Project the same centre plane in the sky, shadows and water.
            if !upper {
                deck[0] = base + depth * 0.5;
            }
            deck[4] = (deck[4] + (rh - 0.6) * 0.38 + (buoyancy - 1.0) * 0.055)
                .clamp(0.0, 1.0);
            deck[5] *= smoothstep(0.10, 0.43, rh) * (0.55 + 0.45 * solar);
            // Convective layers use negative swirl to carry depth in metres.
            // Positive values are reserved for cyclone rotation.
            deck[7] = -depth;
        }
    }
}

// ---------------------------------------------------------------------------
// CPU reference (tests, debug)
// ---------------------------------------------------------------------------

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    if (e1 - e0).abs() < 1e-9 {
        return if x >= e1 { 1.0 } else { 0.0 };
    }
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// CPU mirror of wind, swirl and the macro density shared by sky and shadows.
/// Fine silhouette erosion and volume integration only affect sky pixels.
fn layer_field(l: &CloudLayer, s: &CloudSettings, w: CloudWeather, time: f32, pos: [f32; 2]) -> f32 {
    let [wx, wz] = w.wind_dir;
    let dist = w.wind_speed * s.speed_scale * time;
    let sc = (l.scale * s.scale).max(1.0);
    let mut x = pos[0];
    let mut z = pos[1];
    if l.swirl > 0.001 {
        let centre = dist * 0.35;
        let dx = x - centre * wx;
        let dz = z - centre * wz;
        let angle = l.swirl * 1.7 / (dx.hypot(dz) / sc + 0.35);
        let (sin, cos) = angle.sin_cos();
        x = centre * wx + dx * cos - dz * sin;
        z = centre * wz + dx * sin + dz * cos;
    }
    let factor = match l.kind {
        CloudType::Cumulus => 0.615,
        CloudType::Altocumulus => 1.25,
        _ => 1.0,
    };
    let u = (x * wx + z * wz - dist * l.speed) * factor / (sc * l.stretch.max(1.0));
    let v = (z * wx - x * wz) * factor / sc;
    // GPU linear repeat sampling addresses the first texel centre at 0.5/N.
    let half = 0.5 / crate::clouds::CLOUD_NOISE_SIZE as f32;
    let a = noise_sample([u - half, v - half]);
    let b = if s.quality == CloudQuality::High {
        noise_sample([
            1.83 * u + 1.24 * v + (a[1] - 0.5) * 0.12 + 0.37 + dist * l.speed * 0.00007 - half,
            1.83 * v - 1.24 * u + (a[2] - 0.5) * 0.12 + 0.61 - half,
        ])
    } else {
        a
    };
    let cov = (l.coverage * s.density_scale).clamp(0.0, 1.0);
    if matches!(l.kind, CloudType::Cumulus | CloudType::Altocumulus) {
        let mass = 0.21 * a[0] + 0.39 * a[1] + 0.12 * a[2]
            + 0.08 * b[0] + 0.13 * b[1] + 0.07 * b[2];
        (mass - 0.48) * 1.65 + cov - 0.50
    } else if l.channel > 1.5 {
        0.42 * a[3] + 0.39 * a[1] + 0.17 * b[1] + 0.12 * b[2] + cov - 1.0
    } else {
        0.63 * a[1] + 0.19 * a[2] + 0.18 * b[1] + cov - 1.0
    }
}

/// CPU reference of the cloud coverage at a world XZ position: the maximum
/// density (`0..1`) over the profile layers at `time`.
pub fn cloud_coverage(
    xz: [f32; 2],
    time: f32,
    profile: &CloudProfile,
    settings: &CloudSettings,
    weather: CloudWeather,
) -> f32 {
    let s = settings.sanitized();
    if !s.enabled || s.density_scale <= 0.0 || matches!(s.mode, CloudMode::Off | CloudMode::Legacy) {
        return 0.0;
    }
    profile
        .layers
        .iter()
        .take(CLOUD_LAYERS_MAX)
        .map(|l| {
            let field = layer_field(l, &s, weather, time, xz);
            let edge = l.sharpness.max(0.02);
            smoothstep(-edge, edge, field)
        })
        .fold(0.0f32, f32::max)
}

/// Direct sun transmission at ground level for a raw weather profile.
/// Resolve quality, filters and shadow strength once, just as the renderer does.
pub fn cloud_shadow_multiplier(
    xz: [f32; 2],
    time: f32,
    profile: &CloudProfile,
    settings: &CloudSettings,
    weather: CloudWeather,
    sun_dir: [f32; 3],
    sun_intensity: f32,
) -> f32 {
    let s = settings.sanitized();
    let profile = effective_profile(profile, &s);
    if profile.shadow_strength <= 0.0 || s.opacity_scale <= 0.0 || s.density_scale <= 0.0
        || !sun_intensity.is_finite() || sun_intensity <= 0.0
        || !sun_dir.iter().all(|v| v.is_finite()) || sun_dir[1] <= 0.0
    {
        return 1.0;
    }
    let mut transmission = 1.0;
    for layer in &profile.layers {
        let t = layer.altitude / sun_dir[1].max(0.055);
        let pos = [xz[0] + sun_dir[0] * t, xz[1] + sun_dir[2] * t];
        let field = layer_field(layer, &s, weather, time, pos);
        let soft = layer.sharpness.max(0.14);
        let opacity = (layer.opacity * s.opacity_scale).clamp(0.0, 1.0);
        transmission *= 1.0 - opacity * smoothstep(-soft, soft * 1.35, field);
    }
    let daylight = smoothstep(0.0, 0.15, sun_intensity) * smoothstep(0.0, 0.15, sun_dir[1]);
    1.0 - profile.shadow_strength.clamp(0.0, 1.0) * daylight * (1.0 - transmission)
}
