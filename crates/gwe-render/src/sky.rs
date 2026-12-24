//! Procedural sky + weather settings (wave 14C).
//!
//! `gwe-render` draws a full-screen sky triangle at the far plane of every
//! scene pass (depth `<=` test against the cleared depth buffer, no depth
//! write), so geometry always covers it and closed levels stay unaffected.
//! The sky is a simple analytic gradient (horizon haze -> zenith) plus a sun
//! disc / glow in the direction of the environment sun.
//!
//! Weather parameters come from the X-Ray weather files
//! (`gamedata/configs/weathers/*.ltx`): the noon (`_12`) section of the file
//! provides `sky_color`, `fog_color`, `fog_density` / `fog_distance` and
//! `sun_color`. The app reads the file and hands the parsed [`Weather`] to
//! [`crate::Renderer::set_sky`] / [`crate::Environment`]; `gwe-render` never
//! touches the file system.

use crate::environment::Environment;

/// Size in bytes of the sky uniform (`SkyUniform` in WGSL):
/// `inv_view_proj` (64 bytes) + 6 `vec4` (96 bytes) = 160 bytes.
pub const SKY_UNIFORM_BYTES: u64 = 160;
/// Floats in the sky uniform (= 160 bytes).
pub const SKY_UNIFORM_FLOATS: usize = 40;

/// Sky / atmosphere parameters of the procedural sky pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkySettings {
    /// The sky triangle is drawn only when enabled (`--sky` / `--no-sky`).
    pub enabled: bool,
    /// Linear RGB colour straight up.
    pub zenith_color: [f32; 3],
    /// Linear RGB colour at the horizon (haze / fog tint).
    pub horizon_color: [f32; 3],
    /// Linear RGB colour below the horizon.
    pub ground_color: [f32; 3],
    /// Linear RGB colour of the sun disc and its glow.
    pub sun_color: [f32; 3],
    /// Scale of the sun disc / glow (multiplied with the environment sun
    /// intensity on upload).
    pub sun_intensity: f32,
    /// Gradient exponent: `mix(horizon, zenith, pow(dir.y, exponent))`.
    pub horizon_exponent: f32,
    /// Strength of the haze band hugging the horizon (`0..=1`).
    pub haze: f32,
}

impl Default for SkySettings {
    /// Clear day sky: blue zenith, light bluish haze at the horizon, warm
    /// white sun.
    fn default() -> Self {
        Self {
            enabled: true,
            zenith_color: [0.16, 0.33, 0.62],
            horizon_color: [0.62, 0.70, 0.80],
            ground_color: [0.12, 0.12, 0.13],
            sun_color: [1.0, 0.93, 0.78],
            sun_intensity: 1.0,
            horizon_exponent: 0.55,
            haze: 0.35,
        }
    }
}

impl SkySettings {
    /// Clamps every field into a sane range (non-finite floats fall back to
    /// the default of that field; colours are clamped to `0..=8`).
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
        Self {
            enabled: self.enabled,
            zenith_color: color(self.zenith_color, d.zenith_color),
            horizon_color: color(self.horizon_color, d.horizon_color),
            ground_color: color(self.ground_color, d.ground_color),
            sun_color: color(self.sun_color, d.sun_color),
            sun_intensity: clean(self.sun_intensity, d.sun_intensity).clamp(0.0, 8.0),
            horizon_exponent: clean(self.horizon_exponent, d.horizon_exponent).clamp(0.05, 8.0),
            haze: clean(self.haze, d.haze).clamp(0.0, 1.0),
        }
    }
}

/// Packs the sky uniform (`SkyUniform` in WGSL):
/// `inv_view_proj` (16), `cam_pos` (4), `sun_dir.xyz + intensity` (4),
/// `sun_color.rgb` (4), `zenith.rgb + horizon_exponent` (4),
/// `horizon.rgb + haze` (4), `ground.rgb` (4).
pub fn pack_sky_uniform(
    sky: &SkySettings,
    env: &Environment,
    inv_view_proj: &[f32; 16],
    cam_pos: [f32; 3],
) -> [f32; SKY_UNIFORM_FLOATS] {
    let s = sky.sanitized();
    let ep = env.pack();
    let mut out = [0.0f32; SKY_UNIFORM_FLOATS];
    out[0..16].copy_from_slice(inv_view_proj);
    out[16..19].copy_from_slice(&[
        if cam_pos[0].is_finite() { cam_pos[0] } else { 0.0 },
        if cam_pos[1].is_finite() { cam_pos[1] } else { 0.0 },
        if cam_pos[2].is_finite() { cam_pos[2] } else { 0.0 },
    ]);
    // Sun direction (normalized) + intensity = environment sun * sky scale.
    out[20..23].copy_from_slice(&ep[0..3]);
    out[23] = ep[3] * s.sun_intensity;
    out[24..27].copy_from_slice(&s.sun_color);
    out[28..31].copy_from_slice(&s.zenith_color);
    out[31] = s.horizon_exponent;
    out[32..35].copy_from_slice(&s.horizon_color);
    out[35] = s.haze;
    out[36..39].copy_from_slice(&s.ground_color);
    out
}

/// Weather parameters parsed from an X-Ray weather file
/// (`gamedata/configs/weathers/<name>.ltx`).
#[derive(Clone, Debug, PartialEq)]
pub struct Weather {
    /// Weather file name (without `.ltx`).
    pub name: String,
    /// Name of the section the values were taken from.
    pub section: String,
    /// RGB sky tint (`sky_color`).
    pub sky_color: [f32; 3],
    /// RGB fog / horizon colour (`fog_color`).
    pub fog_color: [f32; 3],
    /// Raw `fog_density` (`0..=1`-ish X-Ray factor).
    pub fog_density: f32,
    /// `fog_distance` in metres.
    pub fog_distance: f32,
    /// RGB sun colour (`sun_color`).
    pub sun_color: [f32; 3],
    /// RGB ambient (`ambient`), kept for reporting.
    pub ambient: [f32; 3],
    /// `wind_velocity` (m/s) and `wind_direction` (degrees), informational.
    pub wind_velocity: f32,
    pub wind_direction: f32,
}

/// Parses an X-Ray float (`1`, `0.5`, `5.f`) and returns `None` for junk.
fn parse_f32(text: &str) -> Option<f32> {
    let t = text.trim().trim_end_matches(|c: char| c.is_ascii_alphabetic());
    t.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Parses up to three comma separated floats (`0.4, 0.5, 0.6`).
fn parse_rgb(text: &str) -> Option<[f32; 3]> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() < 3 {
        return None;
    }
    Some([
        parse_f32(parts[0])?,
        parse_f32(parts[1])?,
        parse_f32(parts[2])?,
    ])
}

impl Weather {
    /// Parses the weather section of `<name>.ltx` text.
    ///
    /// Sections are `[default_weather_clear_12]`-style blocks; the noon
    /// (`*_12`) section is preferred, otherwise the first section that
    /// carries colour keys is used. Returns `None` when the text has no
    /// usable weather section (no `fog_color` / `sky_color` / `sun_color`).
    pub fn parse(name: &str, text: &str) -> Option<Self> {
        type Section = (String, Vec<(String, String)>);
        let mut sections: Vec<Section> = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line
                .split(';')
                .next()
                .map(str::trim)
                .unwrap_or_default();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(sec) = rest.strip_suffix(']') {
                    sections.push((sec.trim().to_ascii_lowercase(), Vec::new()));
                }
                continue;
            }
            let Some(eq) = line.find('=') else {
                continue;
            };
            let key = line[..eq].trim().to_ascii_lowercase();
            let value = line[eq + 1..].trim().to_string();
            if let Some((_, entries)) = sections.last_mut() {
                entries.push((key, value));
            }
        }
        let has_weather_keys = |sec: &Section| -> bool {
            sec.1
                .iter()
                .any(|(k, _)| matches!(k.as_str(), "fog_color" | "sky_color" | "sun_color"))
        };
        let chosen = sections
            .iter()
            .find(|s| s.0.ends_with("_12") && has_weather_keys(s))
            .or_else(|| {
                sections
                    .iter()
                    .find(|s| s.0.contains("weather") && has_weather_keys(s))
            })
            .or_else(|| sections.iter().find(|s| has_weather_keys(s)))?;
        let get = |key: &str| -> Option<&str> {
            chosen
                .1
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let default = SkySettings::default();
        let sky_color = get("sky_color")
            .and_then(parse_rgb)
            .unwrap_or([1.0, 1.0, 1.0]);
        let fog_color = get("fog_color")
            .and_then(parse_rgb)
            .unwrap_or(default.horizon_color);
        let sun_color = get("sun_color")
            .and_then(parse_rgb)
            .unwrap_or(default.sun_color);
        let ambient = get("ambient").and_then(parse_rgb).unwrap_or([0.0; 3]);
        let clean = |v: Option<f32>| v.filter(|x| x.is_finite()).unwrap_or(0.0).max(0.0);
        Some(Self {
            name: name.to_string(),
            section: chosen.0.clone(),
            sky_color,
            fog_color,
            sun_color,
            ambient,
            fog_density: clean(get("fog_density").and_then(parse_f32)),
            fog_distance: clean(get("fog_distance").and_then(parse_f32)),
            wind_velocity: clean(get("wind_velocity").and_then(parse_f32)),
            wind_direction: clean(get("wind_direction").and_then(parse_f32)),
        })
    }

    /// Fog density per metre for the renderer fog term
    /// (`1 - exp(-density * depth)`): `fog_density / fog_distance`, `0` when
    /// either is missing.
    pub fn fog_density_per_meter(&self) -> f32 {
        if self.fog_distance > 0.0 && self.fog_density > 0.0 {
            (self.fog_density / self.fog_distance).min(1.0)
        } else {
            0.0
        }
    }

    /// Sky parameters derived from this weather: zenith = base blue tinted by
    /// `sky_color`, horizon = `fog_color` haze, sun disc tinted by `sun_color`
    /// with its luminance as intensity.
    pub fn sky_settings(&self) -> SkySettings {
        let base_zenith = [0.14f32, 0.30, 0.60];
        let zenith = [
            base_zenith[0] * self.sky_color[0],
            base_zenith[1] * self.sky_color[1],
            base_zenith[2] * self.sky_color[2],
        ];
        let horizon = [
            self.fog_color[0] * 1.15 + 0.04,
            self.fog_color[1] * 1.15 + 0.04,
            self.fog_color[2] * 1.15 + 0.04,
        ];
        let ground = [
            self.fog_color[0] * 0.35,
            self.fog_color[1] * 0.35,
            self.fog_color[2] * 0.35,
        ];
        let lum = 0.2126 * self.sun_color[0]
            + 0.7152 * self.sun_color[1]
            + 0.0722 * self.sun_color[2];
        SkySettings {
            enabled: true,
            zenith_color: zenith,
            horizon_color: horizon,
            ground_color: ground,
            sun_color: self.sun_color,
            sun_intensity: lum.clamp(0.0, 2.0),
            horizon_exponent: 0.55,
            haze: 0.35,
        }
        .sanitized()
    }

    /// Softly ties the environment fog to the weather: the fog colour follows
    /// the sky horizon (derived from `fog_color`), and the fog density becomes
    /// the weather density per metre. Sun/ambient lighting is left untouched
    /// so level shading stays comparable with the weather-less look.
    pub fn apply_to_environment(&self, env: &mut Environment) {
        let sky = self.sky_settings();
        env.fog_color = sky.horizon_color;
        let density = self.fog_density_per_meter();
        if density > 0.0 {
            env.fog_density = density;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[sect_default_weather_clear]
12:00:00 = default_weather_clear_12

[default_weather_clear_11]
sky_color = 0.9, 0.9, 0.9
fog_color = 0.4, 0.4, 0.4
fog_density = 0.9
sun_color = 0.3, 0.3, 0.3

[default_weather_clear_12]
sky_color = 1.0, 1.0, 1.0
fog_distance = 350
fog_color = 0.478, 0.506, 0.545
fog_density = 0.9
wind_velocity = 20.0
wind_direction = 0.0
ambient = 0.0725, 0.075, 0.0775
sun_color = 0.50, 0.47, 0.415
sun_dir = -47.0, 10
";

    #[test]
    fn default_sky_is_sane_and_packs() {
        let sky = SkySettings::default();
        let inv = [0.0f32; 16];
        let p = pack_sky_uniform(&sky, &Environment::default(), &inv, [1.0, 2.0, 3.0]);
        assert_eq!(p.len(), SKY_UNIFORM_BYTES as usize / 4);
        assert_eq!(&p[16..19], &[1.0, 2.0, 3.0]);
        let len = (p[20] * p[20] + p[21] * p[21] + p[22] * p[22]).sqrt();
        assert!((len - 1.0).abs() < 1e-4);
        assert!((p[23] - 0.70).abs() < 1e-4, "sun intensity = env * sky scale");
        assert_eq!(&p[28..31], &sky.zenith_color);
        assert_eq!(p[31], sky.horizon_exponent);
        assert_eq!(&p[36..39], &sky.ground_color);
    }

    #[test]
    fn settings_sanitize_bad_values() {
        let s = SkySettings {
            enabled: false,
            zenith_color: [f32::NAN, -2.0, 100.0],
            horizon_color: [0.1, f32::INFINITY, 0.3],
            ground_color: [0.0, 0.0, 0.0],
            sun_color: [1.0; 3],
            sun_intensity: f32::NAN,
            horizon_exponent: -5.0,
            haze: 9.0,
        }
        .sanitized();
        let d = SkySettings::default();
        assert!(!s.enabled);
        assert_eq!(s.zenith_color, [d.zenith_color[0], 0.0, 8.0]);
        assert_eq!(s.horizon_color, [0.1, d.horizon_color[1], 0.3]);
        assert_eq!(s.sun_intensity, d.sun_intensity);
        assert_eq!(s.horizon_exponent, 0.05);
        assert_eq!(s.haze, 1.0);
    }

    #[test]
    fn parses_noon_weather_section() {
        let w = Weather::parse("weather_default_clear", SAMPLE).expect("weather parsed");
        assert_eq!(w.section, "default_weather_clear_12");
        assert_eq!(w.sky_color, [1.0, 1.0, 1.0]);
        assert_eq!(w.fog_color, [0.478, 0.506, 0.545]);
        assert_eq!(w.sun_color, [0.50, 0.47, 0.415]);
        assert!((w.fog_density - 0.9).abs() < 1e-6);
        assert!((w.fog_distance - 350.0).abs() < 1e-6);
        assert!((w.fog_density_per_meter() - 0.9 / 350.0).abs() < 1e-6);
        let sky = w.sky_settings();
        assert!(
            sky.horizon_color[0] > w.fog_color[0],
            "horizon brightens the fog tint"
        );
        assert!(sky.sun_intensity > 0.4 && sky.sun_intensity < 0.55);
        let mut env = Environment::default();
        let old_sun = env.sun_color;
        w.apply_to_environment(&mut env);
        assert_eq!(env.fog_color, sky.horizon_color);
        assert!((env.fog_density - 0.9 / 350.0).abs() < 1e-6);
        assert_eq!(env.sun_color, old_sun, "lighting stays untouched");
    }

    #[test]
    fn rejects_text_without_weather_keys_and_accepts_fallback() {
        assert!(
            Weather::parse("x", "[weather_effects]\nsurge_day = sect_surge_day\n").is_none()
        );
        let w = Weather::parse(
            "w",
            "[marsh_7]\nweather = 1\nfog_color = 0.1, 0.2, 0.3\nsun_color = 0.0, 0.0, 0.0\n",
        )
        .expect("fallback section");
        assert_eq!(w.section, "marsh_7");
        assert!(w.sky_settings().sun_intensity == 0.0);
        // Missing sun colour keeps the default sun.
        let d = Weather::parse("w", "[sect_1]\nfog_color = 0.2, 0.2, 0.2\n").expect("fog only");
        assert_eq!(d.sun_color, SkySettings::default().sun_color);
        assert_eq!(d.fog_density_per_meter(), 0.0, "no fog distance => no fog");
    }
}
