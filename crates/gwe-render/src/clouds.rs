//! Engine cloud layer system (wave 21, `plans/38-clouds-and-weather.md` §1).
//!
//! Up to three altitude decks share a wind-driven density field with
//! translucent ground shadows. Optional cumulus integration samples a
//! height-dependent volume in sky pixels only. All modes reuse one
//! 256x256 RGBA8 tile and a 224-byte uniform per view.
//!
//! * [`CloudSettings`] — engine settings / presets (`stalker`, `cinematic`,
//!   `rts`, `clear-to-high`), see plan §1.9;
//! * [`CloudOverrides`] — `appdata/gwe_clouds.ltx` + CLI overrides with the
//!   documented priority `code > LTX > CLI > auto` ([`resolve_clouds`]);
//! * [`CloudProfiles`] — weather file → layer set mapping (plan §1.3);
//! * CPU reference [`cloud_coverage`] / [`cloud_shadow_multiplier`] (tests);
//! * WGSL: [`cloud_sky_wgsl`] (sky pass) and [`cloud_shadow_wgsl`] (appended
//!   to the shared shadow block of the `world` / `lighting` shaders).

/// Edge length of the procedural noise texture in texels.
pub const CLOUD_NOISE_SIZE: u32 = 256;
/// Maximum layer decks evaluated per pixel.
pub const CLOUD_LAYERS_MAX: usize = 3;
/// Floats of the per-view `CloudUniform` (14 `vec4`).
pub const CLOUD_UNIFORM_FLOATS: usize = 56;
/// Size in bytes of the per-view `CloudUniform` (224 ≤ 256 budget).
pub const CLOUD_UNIFORM_BYTES: u64 = (CLOUD_UNIFORM_FLOATS * 4) as u64;
/// `clouds.params.x` value of the legacy `sky_oblaka` 2-layer path.
pub const CLOUD_MODE_LEGACY: f32 = 2.0;

// ---------------------------------------------------------------------------
// Procedural tileable noise (256x256 RGBA8)
// ---------------------------------------------------------------------------

/// SplitMix64 finalizer: the only random source of the noise generator.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Deterministic `0..1` hash of a wrapped lattice point (`period` cells tile).
fn hash01(ix: i32, iy: i32, period: i32, seed: u64) -> f32 {
    let x = ix.rem_euclid(period.max(1)) as u64;
    let y = iy.rem_euclid(period.max(1)) as u64;
    let h = splitmix64(
        x.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ y.wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
            ^ seed,
    );
    (h >> 40) as f32 / 16_777_216.0
}

/// Tileable value noise: `period` lattice cells per tile, smoothstep blend.
fn value_noise(u: f32, v: f32, period: i32, seed: u64) -> f32 {
    let x = u * period as f32;
    let y = v * period as f32;
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);
    let (ix, iy) = (x0 as i32, y0 as i32);
    let a = hash01(ix, iy, period, seed);
    let b = hash01(ix + 1, iy, period, seed);
    let c = hash01(ix, iy + 1, period, seed);
    let d = hash01(ix + 1, iy + 1, period, seed);
    let top = a + (b - a) * sx;
    let bot = c + (d - c) * sx;
    (top + (bot - top) * sy).clamp(0.0, 1.0)
}

/// Tileable FBM of `octaves` value-noise octaves (period doubles per octave).
fn fbm(u: f32, v: f32, base: i32, octaves: u32, seed: u64) -> f32 {
    let mut sum = 0.0;
    let mut norm = 0.0;
    let mut amp = 1.0f32;
    let mut period = base.max(1);
    for i in 0..octaves {
        let s = seed ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        sum += amp * value_noise(u, v, period, s);
        norm += amp;
        amp *= 0.5;
        period *= 2;
    }
    sum / norm.max(1e-6)
}

/// Tileable Worley F1 domes (puffy cumulus bumps): `1` at the feature point,
/// falling to `0` at the cell border (`cells` points per tile edge).
fn domes(u: f32, v: f32, cells: i32, seed: u64) -> f32 {
    let x = u * cells as f32;
    let y = v * cells as f32;
    let (cx, cy) = (x.floor() as i32, y.floor() as i32);
    let mut best = f32::MAX;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let (ix, iy) = (cx + dx, cy + dy);
            let wx = ix.rem_euclid(cells);
            let wy = iy.rem_euclid(cells);
            let jx = hash01(wx, wy, cells, seed);
            let jy = hash01(wx, wy, cells, seed ^ 0x5DEE_CE66_D1CE_4E5B);
            let (px, py) = (ix as f32 + jx, iy as f32 + jy);
            let d = ((px - x) * (px - x) + (py - y) * (py - y)).sqrt();
            if d < best {
                best = d;
            }
        }
    }
    (1.0 - best / 0.9).clamp(0.0, 1.0)
}

const SEED_R: u64 = 0x52_55_46_46; // puffy domes
const SEED_G: u64 = 0x53_4D_4F_4F; // smooth FBM
const SEED_B: u64 = 0x46_49_4E_45; // fine detail
const SEED_A: u64 = 0x52_49_44_47; // ridged cirrus

/// Generates the deterministic 256x256 RGBA8 cloud noise tile:
/// `R` = puffy cumulus domes (Worley), `G` = smooth FBM, `B` = fine
/// high-frequency FBM, `A` = ridged / striped noise for cirrus.
pub fn cloud_noise_texture() -> Vec<u8> {
    let n = CLOUD_NOISE_SIZE as usize;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let u = x as f32 / n as f32;
            let v = y as f32 / n as f32;
            let ridge = fbm(u, v, 3, 3, SEED_A);
            let px = [
                domes(u, v, 5, SEED_R),
                fbm(u, v, 4, 4, SEED_G),
                fbm(u, v, 16, 3, SEED_B),
                (1.0 - (2.0 * ridge - 1.0).abs()).clamp(0.0, 1.0),
            ];
            let i = (y * n + x) * 4;
            for c in 0..4 {
                out[i + c] = (px[c].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    out
}

/// CPU bilinear (wrapped) sample of the noise tile, channels in `0..1`.
pub fn noise_sample(uv: [f32; 2]) -> [f32; 4] {
    static TILE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let data = TILE.get_or_init(cloud_noise_texture);
    let n = CLOUD_NOISE_SIZE as i32;
    let x = uv[0] * n as f32;
    let y = uv[1] * n as f32;
    let (x0, y0) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let w = |i: i32| i.rem_euclid(n) as usize;
    let idx = |ix: usize, iy: usize| (iy * n as usize + ix) * 4;
    let mut out = [0.0f32; 4];
    for c in 0..4 {
        let a = data[idx(w(x0), w(y0)) + c] as f32;
        let b = data[idx(w(x0 + 1), w(y0)) + c] as f32;
        let cc = data[idx(w(x0), w(y0 + 1)) + c] as f32;
        let d = data[idx(w(x0 + 1), w(y0 + 1)) + c] as f32;
        let top = a + (b - a) * fx;
        let bot = cc + (d - cc) * fx;
        out[c] = (top + (bot - top) * fy) / 255.0;
    }
    out
}

// ---------------------------------------------------------------------------
// Settings (plan §1.9)
// ---------------------------------------------------------------------------

/// Cloud layer / weather type (`types` allow-list, profile kinds).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloudType {
    Cirrus,
    Altocumulus,
    Cumulus,
    Stratus,
    Nimbus,
    Cyclone,
}

impl CloudType {
    /// Every type in bit order.
    pub const ALL: [CloudType; 6] = [
        CloudType::Cirrus,
        CloudType::Altocumulus,
        CloudType::Cumulus,
        CloudType::Stratus,
        CloudType::Nimbus,
        CloudType::Cyclone,
    ];

    /// Bit of this type in a `types` mask.
    pub fn bit(self) -> u32 {
        1 << CloudType::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    /// Parses a CLI / LTX type name (`cirrus`, `altocumulus`, `cyclone`, ...).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "cirrus" => Some(CloudType::Cirrus),
            "altocumulus" | "alto" => Some(CloudType::Altocumulus),
            "cumulus" => Some(CloudType::Cumulus),
            "stratus" => Some(CloudType::Stratus),
            "nimbus" | "rain" => Some(CloudType::Nimbus),
            "cyclone" | "storm" | "groza" => Some(CloudType::Cyclone),
            _ => None,
        }
    }

    /// Canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            CloudType::Cirrus => "cirrus",
            CloudType::Altocumulus => "altocumulus",
            CloudType::Cumulus => "cumulus",
            CloudType::Stratus => "stratus",
            CloudType::Nimbus => "nimbus",
            CloudType::Cyclone => "cyclone",
        }
    }
}

/// Layer set preset (`CloudSettings::preset`, `--clouds rts|cinematic`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudPreset {
    /// Weather-driven STALKER profile (the defaults of plan §1.9).
    #[default]
    Stalker,
    /// Maximum layers / octaves, slower evolution.
    Cinematic,
    /// Sparse high cirrus only, no ground shadows (top-down / RTS cameras).
    Rts,
    /// Sparse high / mid clouds only (clear-to-overcast transition look).
    ClearToHigh,
}

impl CloudPreset {
    /// Parses `stalker|cinematic|rts|clear-to-high`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "stalker" => Some(CloudPreset::Stalker),
            "cinematic" => Some(CloudPreset::Cinematic),
            "rts" => Some(CloudPreset::Rts),
            "clear-to-high" | "cleartohigh" => Some(CloudPreset::ClearToHigh),
            _ => None,
        }
    }

    /// Canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            CloudPreset::Stalker => "stalker",
            CloudPreset::Cinematic => "cinematic",
            CloudPreset::Rts => "rts",
            CloudPreset::ClearToHigh => "clear-to-high",
        }
    }
}

/// Sampling quality of the cloud shader (`--clouds-quality low|high`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudQuality {
    /// 1 noise octave, at most 2 layers.
    Low,
    /// 2 noise octaves, up to 3 layers.
    #[default]
    High,
}

impl CloudQuality {
    /// Parses `low|high`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "low" => Some(CloudQuality::Low),
            "high" => Some(CloudQuality::High),
            _ => None,
        }
    }

    /// Canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            CloudQuality::Low => "low",
            CloudQuality::High => "high",
        }
    }

    /// Maximum layer decks drawn at this quality.
    pub fn max_layers(self) -> usize {
        match self {
            CloudQuality::Low => 2,
            CloudQuality::High => CLOUD_LAYERS_MAX,
        }
    }
}

/// Weather / profile kind (`clear`, `cirrus`, ... `storm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum CloudProfileKind {
    /// Sunny gaps between small fair-weather cumulus cells.
    #[default]
    Clear,
    Cirrus,
    Altocumulus,
    Cumulus,
    Stratus,
    Nimbus,
    /// Thunderstorm / cyclone: nimbus + swirl.
    Storm,
    /// Three independent decks, from cirrus down to cumulus.
    Mixed,
}

impl CloudProfileKind {
    /// Parses `clear|cirrus|altocumulus|cumulus|mixed|stratus|nimbus|storm`.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "clear" => Some(CloudProfileKind::Clear),
            "cirrus" => Some(CloudProfileKind::Cirrus),
            "altocumulus" | "alto" => Some(CloudProfileKind::Altocumulus),
            "cumulus" => Some(CloudProfileKind::Cumulus),
            "mixed" => Some(CloudProfileKind::Mixed),
            "stratus" => Some(CloudProfileKind::Stratus),
            "nimbus" | "rain" => Some(CloudProfileKind::Nimbus),
            "storm" | "cyclone" | "groza" => Some(CloudProfileKind::Storm),
            _ => None,
        }
    }

    /// Canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            CloudProfileKind::Clear => "clear",
            CloudProfileKind::Cirrus => "cirrus",
            CloudProfileKind::Altocumulus => "altocumulus",
            CloudProfileKind::Cumulus => "cumulus",
            CloudProfileKind::Mixed => "mixed",
            CloudProfileKind::Stratus => "stratus",
            CloudProfileKind::Nimbus => "nimbus",
            CloudProfileKind::Storm => "storm",
        }
    }
}

/// Render path selector (`--clouds <value>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CloudMode {
    /// Follow the weather file (`CloudProfiles::for_weather`).
    #[default]
    Auto,
    /// No clouds at all (zero cloud cost).
    Off,
    /// The previous `sky_oblaka` two-layer look (parity).
    Legacy,
    /// Explicit profile, ignoring the weather mapping (demo / A-B).
    Profile(CloudProfileKind),
}

/// Complete engine cloud configuration (plan §1.9).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudSettings {
    pub enabled: bool,
    pub preset: CloudPreset,
    /// Coverage multiplier (`0` = empty, `0.2` = sparse, `1` = profile).
    pub density_scale: f32,
    /// Opacity multiplier (`0.3–0.5` = translucent clouds).
    pub opacity_scale: f32,
    /// Ground cloud shadow strength multiplier (`0` = no shadows).
    pub shadow_strength_scale: f32,
    /// Drift / evolution speed multiplier (`0` = static).
    pub speed_scale: f32,
    /// Form scale multiplier (bigger = larger, sparser clouds).
    pub scale: f32,
    /// Lowest layer altitude allowed, `None` = profile default.
    pub min_altitude: Option<f32>,
    /// Maximum number of layers, `None` = profile / quality default.
    pub max_layers: Option<u8>,
    /// Allowed layer types (bit mask of [`CloudType::bit`]), `None` = all.
    pub types: Option<u32>,
    pub quality: CloudQuality,
    /// How strongly clouds dissolve into the horizon haze (`0..1`).
    pub horizon_fade: f32,
    /// Render path selector (`--clouds ...`).
    pub mode: CloudMode,
}

impl Default for CloudSettings {
    /// STALKER profile defaults (plan §1.9, `preset = stalker`).
    fn default() -> Self {
        Self {
            enabled: true,
            preset: CloudPreset::Stalker,
            density_scale: 1.0,
            opacity_scale: 1.0,
            shadow_strength_scale: 1.0,
            speed_scale: 1.0,
            scale: 1.0,
            min_altitude: None,
            max_layers: None,
            types: None,
            quality: CloudQuality::High,
            horizon_fade: 1.0,
            mode: CloudMode::Auto,
        }
    }
}

impl CloudSettings {
    /// Builds a settings preset.
    pub fn preset(preset: CloudPreset) -> Self {
        let base = Self {
            preset,
            ..Self::default()
        };
        match preset {
            CloudPreset::Stalker => base,
            CloudPreset::Cinematic => Self {
                density_scale: 1.1,
                opacity_scale: 1.0,
                shadow_strength_scale: 1.0,
                speed_scale: 0.6,
                horizon_fade: 1.0,
                quality: CloudQuality::High,
                ..base
            },
            // RTS: sparse high cirrus only (coverage ≤ 15 %), translucent,
            // never any ground shadow, one layer, low cost.
            CloudPreset::Rts => Self {
                density_scale: 0.3,
                opacity_scale: 0.35,
                shadow_strength_scale: 0.0,
                speed_scale: 0.4,
                scale: 1.0,
                min_altitude: Some(6000.0),
                max_layers: Some(1),
                types: Some(CloudType::Cirrus.bit()),
                quality: CloudQuality::Low,
                horizon_fade: 1.0,
                mode: CloudMode::Profile(CloudProfileKind::Cirrus),
                ..base
            },
            CloudPreset::ClearToHigh => Self {
                density_scale: 0.8,
                opacity_scale: 0.8,
                shadow_strength_scale: 0.4,
                speed_scale: 1.0,
                scale: 1.0,
                min_altitude: Some(3000.0),
                max_layers: None,
                types: Some(CloudType::Cirrus.bit() | CloudType::Altocumulus.bit()),
                quality: CloudQuality::High,
                horizon_fade: 1.0,
                ..base
            },
        }
    }

    /// Clamps every field into a sane range (non-finite → default).
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let f = |v: f32, def: f32| if v.is_finite() { v } else { def };
        Self {
            enabled: self.enabled,
            preset: self.preset,
            density_scale: f(self.density_scale, d.density_scale).clamp(0.0, 4.0),
            opacity_scale: f(self.opacity_scale, d.opacity_scale).clamp(0.0, 2.0),
            shadow_strength_scale: f(self.shadow_strength_scale, d.shadow_strength_scale)
                .clamp(0.0, 4.0),
            speed_scale: f(self.speed_scale, d.speed_scale).clamp(0.0, 20.0),
            scale: f(self.scale, d.scale).clamp(0.05, 20.0),
            min_altitude: self
                .min_altitude
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 20000.0)),
            max_layers: self.max_layers.map(|v| v.min(CLOUD_LAYERS_MAX as u8)),
            types: self.types,
            quality: self.quality,
            horizon_fade: f(self.horizon_fade, d.horizon_fade).clamp(0.0, 1.0),
            mode: self.mode,
        }
    }
}

/// Settings overrides from one source (CLI flags or `gwe_clouds.ltx`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CloudOverrides {
    pub enabled: Option<bool>,
    pub preset: Option<CloudPreset>,
    pub mode: Option<CloudMode>,
    pub density_scale: Option<f32>,
    pub opacity_scale: Option<f32>,
    pub shadow_strength_scale: Option<f32>,
    pub speed_scale: Option<f32>,
    pub scale: Option<f32>,
    pub min_altitude: Option<f32>,
    pub max_layers: Option<u8>,
    pub types: Option<u32>,
    pub quality: Option<CloudQuality>,
    pub horizon_fade: Option<f32>,
}

impl CloudOverrides {
    /// `true` when nothing is overridden.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Parses a `appdata/gwe_clouds.ltx` text: every `<key> = <value>` line of
    /// the `[clouds]` section (any section is accepted when `[clouds]` is
    /// absent; unknown keys are ignored).
    pub fn parse_ltx(text: &str) -> Result<Self, String> {
        let mut out = Self::default();
        let mut section = String::new();
        for raw in text.lines() {
            let line = raw.split(';').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(name) = rest.strip_suffix(']') {
                    section = name.trim().to_ascii_lowercase();
                }
                continue;
            }
            if !section.is_empty() && section != "clouds" && section != "gwe_clouds" {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            out.set(k.trim(), v.trim())?;
        }
        Ok(out)
    }

    /// Sets one key (`enabled`, `preset`, `mode`, `density_scale`,
    /// `opacity_scale`, `shadow_strength_scale`, `speed_scale`, `scale`,
    /// `min_altitude`, `max_layers`, `types`, `quality`, `horizon_fade`).
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let key = key.trim().to_ascii_lowercase();
        let num = |text: &str| -> Result<f32, String> {
            text.trim()
                .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| format!("clouds: bad number '{text}' for {key}"))
        };
        match key.as_str() {
            "enabled" => {
                self.enabled = Some(!matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "off" | "no"
                ));
            }
            "preset" => {
                self.preset = Some(
                    CloudPreset::parse(value)
                        .ok_or_else(|| format!("clouds: bad preset '{value}'"))?,
                );
            }
            "mode" | "clouds" => self.set_mode(value)?,
            "density_scale" | "density" => self.density_scale = Some(num(value)?),
            "opacity_scale" | "opacity" => self.opacity_scale = Some(num(value)?),
            "shadow_strength_scale" | "shadow" | "cloud_shadow" => {
                self.shadow_strength_scale = Some(num(value)?)
            }
            "speed_scale" | "speed" | "cloud_speed" => self.speed_scale = Some(num(value)?),
            "scale" | "cloud_scale" => self.scale = Some(num(value)?),
            "min_altitude" => self.min_altitude = Some(num(value)?),
            "max_layers" => {
                self.max_layers = Some(num(value)?.max(0.0).min(CLOUD_LAYERS_MAX as f32) as u8)
            }
            "types" => {
                let mut mask = 0u32;
                for part in value.split(',') {
                    let t = part.trim();
                    if t.is_empty() || t == "all" || t == "auto" {
                        continue;
                    }
                    let ty = CloudType::parse(t)
                        .ok_or_else(|| format!("clouds: bad type '{t}' in types"))?;
                    mask |= ty.bit();
                }
                self.types = Some(mask);
            }
            "quality" | "clouds_quality" => {
                self.quality = Some(
                    CloudQuality::parse(value)
                        .ok_or_else(|| format!("clouds: bad quality '{value}'"))?,
                );
            }
            "horizon_fade" => self.horizon_fade = Some(num(value)?),
            _ => {}
        }
        Ok(())
    }

    /// Parses a `--clouds <value>` mode: `auto|off|legacy|<profile>|rts|cinematic`.
    pub fn set_mode(&mut self, text: &str) -> Result<(), String> {
        let v = text.trim().to_ascii_lowercase();
        match v.as_str() {
            "auto" => self.mode = Some(CloudMode::Auto),
            "off" | "none" => {
                self.enabled = Some(false);
                self.mode = Some(CloudMode::Off);
            }
            "legacy" => self.mode = Some(CloudMode::Legacy),
            "rts" => {
                self.preset = Some(CloudPreset::Rts);
                self.mode = Some(CloudMode::Auto);
            }
            "cinematic" => {
                self.preset = Some(CloudPreset::Cinematic);
                self.mode = Some(CloudMode::Auto);
            }
            other => {
                let kind = CloudProfileKind::parse(other).ok_or_else(|| {
                    format!(
                        "bad --clouds: {text} (expected auto|off|legacy|cirrus|altocumulus|cumulus|mixed|stratus|nimbus|storm|rts|cinematic)"
                    )
                })?;
                self.enabled = Some(true);
                self.mode = Some(CloudMode::Profile(kind));
            }
        }
        Ok(())
    }

    /// Applies the overrides on top of `s` (preset first, then fields).
    pub fn apply(&self, s: &mut CloudSettings) {
        if let Some(p) = self.preset {
            *s = CloudSettings::preset(p);
        }
        if let Some(m) = self.mode {
            match m {
                CloudMode::Off => {
                    s.enabled = false;
                    s.mode = CloudMode::Off;
                }
                CloudMode::Auto => {
                    s.mode = if s.preset == CloudPreset::Rts {
                        CloudMode::Profile(CloudProfileKind::Cirrus)
                    } else {
                        CloudMode::Auto
                    };
                }
                CloudMode::Legacy => {
                    s.enabled = true;
                    s.mode = CloudMode::Legacy;
                }
                CloudMode::Profile(k) => {
                    s.enabled = true;
                    s.mode = CloudMode::Profile(k);
                }
            }
        }
        if let Some(v) = self.enabled {
            s.enabled = v;
        }
        if let Some(v) = self.density_scale {
            s.density_scale = v;
        }
        if let Some(v) = self.opacity_scale {
            s.opacity_scale = v;
        }
        if let Some(v) = self.shadow_strength_scale {
            s.shadow_strength_scale = v;
        }
        if let Some(v) = self.speed_scale {
            s.speed_scale = v;
        }
        if let Some(v) = self.scale {
            s.scale = v;
        }
        if let Some(v) = self.min_altitude {
            s.min_altitude = Some(v);
        }
        if let Some(v) = self.max_layers {
            s.max_layers = Some(v);
        }
        if let Some(v) = self.types {
            s.types = Some(v);
        }
        if let Some(v) = self.quality {
            s.quality = v;
        }
        if let Some(v) = self.horizon_fade {
            s.horizon_fade = v;
        }
    }
}

/// Resolves the cloud settings with the documented priority
/// **code > LTX > CLI > auto** (plan §1.9): `code` replaces everything,
/// otherwise the weather-driven `auto` base takes the CLI overrides, then the
/// `appdata/gwe_clouds.ltx` overrides on top of them.
pub fn resolve_clouds(
    auto: &CloudSettings,
    cli: &CloudOverrides,
    ltx: &CloudOverrides,
    code: Option<&CloudSettings>,
) -> CloudSettings {
    if let Some(c) = code {
        return c.sanitized();
    }
    let mut s = auto.sanitized();
    cli.apply(&mut s);
    ltx.apply(&mut s);
    s.sanitized()
}

// ---------------------------------------------------------------------------
// Re-exports (the cloud system is one module for the callers)
// ---------------------------------------------------------------------------

pub use crate::clouds_profile::{
    cloud_coverage, cloud_shadow_multiplier, coverage_fraction, effective_profile,
    pack_cloud_uniform, CloudLayer, CloudProfile, CloudProfiles, CloudWeather,
};
pub use crate::clouds_wgsl::{
    cloud_shadow_strength, cloud_shadow_wgsl, cloud_sky_wgsl, CLOUD_COMMON_WGSL,
};
