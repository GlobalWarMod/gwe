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
/// `inv_view_proj` (64 bytes) + 9 `vec4` (144 bytes) = 208 bytes.
pub const SKY_UNIFORM_BYTES: u64 = 208;
/// Floats in the sky uniform (= 208 bytes).
pub const SKY_UNIFORM_FLOATS: usize = 52;

/// Sky / atmosphere parameters of the sky pass.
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
    /// `sky_color` multiplier of the sky cube map texture.
    pub sky_color: [f32; 3],
    /// Y-axis rotation of the sky cube map in radians (`sky_rotation`).
    pub sky_rotation: f32,
    /// Direction *towards* the sun for the sky disc / glow; `[0; 3]` = use the
    /// environment sun direction.
    pub sun_dir: [f32; 3],
    /// Linear RGB tint of the cloud layer (`clouds_color.rgb * 0.5 * multiplier`
    /// as in X-Ray); unused when [`SkySettings::clouds_alpha`] is `0`.
    pub clouds_color: [f32; 3],
    /// Cloud layer opacity (`clouds_color.w`); `0` = no clouds.
    pub clouds_alpha: f32,
    /// Y-axis rotation of the cloud dome in radians (`clouds_rotation`).
    pub clouds_rotation: f32,
}

impl Default for SkySettings {
    /// Clear day sky: blue zenith, light bluish haze at the horizon, warm
    /// white sun. No sky textures and no clouds: the procedural gradient.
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
            sky_color: [1.0, 1.0, 1.0],
            sky_rotation: 0.0,
            sun_dir: [0.0, 0.0, 0.0],
            clouds_color: [0.0, 0.0, 0.0],
            clouds_alpha: 0.0,
            clouds_rotation: 0.0,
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
            sky_color: color(self.sky_color, d.sky_color),
            sky_rotation: clean(self.sky_rotation, d.sky_rotation),
            sun_dir: [
                clean(self.sun_dir[0], 0.0),
                clean(self.sun_dir[1], 0.0),
                clean(self.sun_dir[2], 0.0),
            ],
            clouds_color: color(self.clouds_color, d.clouds_color),
            clouds_alpha: clean(self.clouds_alpha, d.clouds_alpha).clamp(0.0, 1.0),
            clouds_rotation: clean(self.clouds_rotation, d.clouds_rotation),
        }
    }
}

/// Packs the sky uniform (`SkyUniform` in WGSL): `inv_view_proj` (16),
/// `cam_pos` (4), `sun_dir.xyz + intensity` (4), `sun_color.rgb` (4),
/// `zenith.rgb + horizon_exponent` (4), `horizon.rgb + haze` (4),
/// `ground.rgb` (4), `sky_params` = `(sky_rotation, has_sky_cube,
/// clouds_alpha, time)` (4), `clouds_color.rgb + clouds_rotation` (4),
/// `sky_color.rgb` (4).
///
/// `time` is the animation clock in seconds (cloud scroll); `has_sky_cube`
/// / `has_clouds` tell the shader whether the cube map atlas / cloud layer
/// are bound (`false` keeps the pure procedural gradient).
pub fn pack_sky_uniform_ex(
    sky: &SkySettings,
    env: &Environment,
    inv_view_proj: &[f32; 16],
    cam_pos: [f32; 3],
    time: f32,
    has_sky_cube: bool,
    has_clouds: bool,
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
    // A sky-level `sun_dir` (weather `sun_dir`) replaces the environment one.
    let dir = if s.sun_dir == [0.0, 0.0, 0.0] {
        [ep[0], ep[1], ep[2]]
    } else {
        let len = (s.sun_dir[0] * s.sun_dir[0]
            + s.sun_dir[1] * s.sun_dir[1]
            + s.sun_dir[2] * s.sun_dir[2])
            .sqrt();
        if len > 1e-6 {
            [s.sun_dir[0] / len, s.sun_dir[1] / len, s.sun_dir[2] / len]
        } else {
            [ep[0], ep[1], ep[2]]
        }
    };
    out[20..23].copy_from_slice(&dir);
    out[23] = ep[3] * s.sun_intensity;
    out[24..27].copy_from_slice(&s.sun_color);
    out[28..31].copy_from_slice(&s.zenith_color);
    out[31] = s.horizon_exponent;
    out[32..35].copy_from_slice(&s.horizon_color);
    out[35] = s.haze;
    out[36..39].copy_from_slice(&s.ground_color);
    out[40] = s.sky_rotation;
    out[41] = if has_sky_cube { 1.0 } else { 0.0 };
    out[42] = if has_clouds { s.clouds_alpha } else { 0.0 };
    out[43] = if time.is_finite() { time } else { 0.0 };
    out[44..47].copy_from_slice(&s.clouds_color);
    out[47] = s.clouds_rotation;
    out[48..51].copy_from_slice(&s.sky_color);
    out
}

/// Packs the sky uniform without animation time and sky textures (procedural
/// gradient path).
pub fn pack_sky_uniform(
    sky: &SkySettings,
    env: &Environment,
    inv_view_proj: &[f32; 16],
    cam_pos: [f32; 3],
) -> [f32; SKY_UNIFORM_FLOATS] {
    pack_sky_uniform_ex(sky, env, inv_view_proj, cam_pos, 0.0, false, false)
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
    /// `sky_texture` (`sky\sky_19_cube`); empty when the key is missing.
    pub sky_texture: String,
    /// `sky_rotation` in radians (X-Ray `deg2rad`).
    pub sky_rotation: f32,
    /// `clouds_texture` (`sky\sky_oblaka`); empty when the key is missing.
    pub clouds_texture: String,
    /// `clouds_color` rgb as written in the file (`clouds_color_effective`
    /// applies the X-Ray `* 0.5 * multiplier`).
    pub clouds_color: [f32; 3],
    /// `clouds_color` 4th value: cloud layer opacity (`0..=1`, `1` = dense).
    pub clouds_alpha: f32,
    /// `clouds_color` 5th value: colour multiplier of the rgb part.
    pub clouds_multiplier: f32,
    /// `clouds_rotation` in radians (defaults to `sky_rotation`).
    pub clouds_rotation: f32,
    /// `far_plane` in metres (X-Ray weather view distance; informational).
    pub far_plane: f32,
    /// RGB fog / horizon colour (`fog_color`).
    pub fog_color: [f32; 3],
    /// Raw `fog_density` (`0..=1`-ish X-Ray factor).
    pub fog_density: f32,
    /// `fog_distance` in metres.
    pub fog_distance: f32,
    /// RGB sun colour (`sun_color`).
    pub sun_color: [f32; 3],
    /// `sun_dir` as written: `[elevation, azimuth]` in degrees (X-Ray calls
    /// `setHP(azimuth, elevation)`; a negative elevation is below the horizon).
    pub sun_dir: [f32; 2],
    /// `hemi_color` rgba (informational).
    pub hemi_color: [f32; 4],
    /// RGB ambient (`ambient`), kept for reporting.
    pub ambient: [f32; 3],
    /// `rain_density` clamped to `0..=1`.
    pub rain_density: f32,
    /// RGB `rain_color`.
    pub rain_color: [f32; 3],
    /// `wind_velocity` (m/s), informational + rain drift.
    pub wind_velocity: f32,
    /// `wind_direction` in degrees as written in the file.
    pub wind_direction: f32,
    /// `water_intensity` (default `1.0`): absorption scale of the `high`
    /// water shader (missing key keeps the default).
    pub water_intensity: f32,
}

/// Parses an X-Ray float (`1`, `0.5`, `5.f`) and returns `None` for junk.
fn parse_f32(text: &str) -> Option<f32> {
    let t = text.trim().trim_end_matches(|c: char| c.is_ascii_alphabetic());
    t.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Parses the first `n` comma separated floats (`0.4, 0.5, 0.6`).
fn parse_floats(text: &str, n: usize) -> Option<Vec<f32>> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() < n {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for p in parts.iter().take(n) {
        out.push(parse_f32(p)?);
    }
    Some(out)
}

/// Parses up to three comma separated floats (`0.4, 0.5, 0.6`).
fn parse_rgb(text: &str) -> Option<[f32; 3]> {
    let v = parse_floats(text, 3)?;
    Some([v[0], v[1], v[2]])
}

/// Parses `clouds_color = r, g, b, alpha[, multiplier]`: both the 5-value
/// form and the 4-value form (`weather_surge.ltx`, multiplier defaults to
/// `1.0`) are accepted; the rgb part, the clamped opacity and the
/// non-negative colour multiplier are returned (`None` for fewer than 4
/// numbers or unparsable values).
fn parse_clouds(text: &str) -> Option<([f32; 3], f32, f32)> {
    let v = parse_floats(text, 4)?;
    let multiplier = match text.split(',').nth(4) {
        Some(p) => parse_f32(p)?,
        None => 1.0,
    };
    Some((
        [v[0], v[1], v[2]],
        v[3].clamp(0.0, 1.0),
        multiplier.max(0.0),
    ))
}

/// X-Ray `Fvector::setHP(heading, pitch)` (both in radians): `x = cos(p)*cos(h)`,
/// `y = sin(p)`, `z = cos(p)*sin(h)`.
pub fn dir_from_hp(heading_rad: f32, pitch_rad: f32) -> [f32; 3] {
    let cp = pitch_rad.cos();
    [cp * heading_rad.cos(), pitch_rad.sin(), cp * heading_rad.sin()]
}

impl Weather {
    /// Parses the noon (`_12`) section of `<name>.ltx` text (see
    /// [`Weather::parse_at_hour`]).
    pub fn parse(name: &str, text: &str) -> Option<Self> {
        Self::parse_at_hour(name, text, 12)
    }

    /// Parses one hour section (`*_<hour>`) of `<name>.ltx` text.
    ///
    /// Sections are `[default_weather_clear_12]`-style blocks; the
    /// `*_<hour>` section (`hour` in `0..=23`, two digits) is preferred,
    /// otherwise the first section that carries colour keys is used. Returns
    /// `None` when the text has no usable weather section (no `fog_color` /
    /// `sky_color` / `sun_color`).
    pub fn parse_at_hour(name: &str, text: &str, hour: u8) -> Option<Self> {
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
        let suffix = format!("_{:02}", hour.min(23));
        let chosen = sections
            .iter()
            .find(|s| s.0.ends_with(&suffix) && has_weather_keys(s))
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
        // `clouds_color = r, g, b, alpha[, multiplier]`: the 5-value form
        // (rgb + opacity + colour multiplier) is used by most weathers, the
        // 4-value form (`weather_surge.ltx`) has an implicit multiplier 1.0.
        let (clouds_color, clouds_alpha, clouds_multiplier) =
            get("clouds_color").and_then(parse_clouds).unwrap_or_default();
        let hemi = get("hemi_color").and_then(|t| parse_floats(t, 4));
        let hemi_color = match hemi {
            Some(v) if v.len() >= 4 => [v[0], v[1], v[2], v[3]],
            _ => [1.0, 1.0, 1.0, 1.0],
        };
        let sun = get("sun_dir").and_then(|t| parse_floats(t, 2));
        let sun_dir = match sun {
            Some(v) if v.len() >= 2 => [v[0], v[1]],
            _ => [0.0, 0.0],
        };
        let sky_rotation = get("sky_rotation")
            .and_then(parse_f32)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .to_radians();
        let clouds_rotation = get("clouds_rotation")
            .and_then(parse_f32)
            .filter(|v| v.is_finite())
            .map(|v| v.to_radians())
            .unwrap_or(sky_rotation);
        let clean = |v: Option<f32>| v.filter(|x| x.is_finite()).unwrap_or(0.0).max(0.0);
        Some(Self {
            name: name.to_string(),
            section: chosen.0.clone(),
            sky_color,
            sky_texture: get("sky_texture").map(str::trim).unwrap_or("").to_string(),
            sky_rotation,
            clouds_texture: get("clouds_texture")
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            clouds_color,
            clouds_alpha,
            clouds_multiplier,
            clouds_rotation,
            far_plane: clean(get("far_plane").and_then(parse_f32)),
            fog_color,
            sun_color,
            sun_dir,
            hemi_color,
            ambient,
            fog_density: clean(get("fog_density").and_then(parse_f32)),
            fog_distance: clean(get("fog_distance").and_then(parse_f32)),
            rain_density: clean(get("rain_density").and_then(parse_f32)).clamp(0.0, 1.0),
            rain_color: get("rain_color")
                .and_then(parse_rgb)
                .unwrap_or([1.0, 1.0, 1.0]),
            wind_velocity: clean(get("wind_velocity").and_then(parse_f32)),
            wind_direction: clean(get("wind_direction").and_then(parse_f32)),
            water_intensity: get("water_intensity")
                .and_then(parse_f32)
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 4.0))
                .unwrap_or(1.0),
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

    /// Effective cloud tint as X-Ray computes it
    /// (`clouds_color.rgb *= 0.5 * multiplier`).
    pub fn clouds_color_effective(&self) -> [f32; 3] {
        let k = 0.5 * self.clouds_multiplier;
        [
            self.clouds_color[0] * k,
            self.clouds_color[1] * k,
            self.clouds_color[2] * k,
        ]
    }

    /// Unit direction *towards* the sun from `sun_dir`
    /// (`setHP(azimuth, elevation)`, both degrees).
    pub fn sun_dir_vector(&self) -> [f32; 3] {
        dir_from_hp(
            self.sun_dir[1].to_radians(),
            self.sun_dir[0].to_radians(),
        )
    }

    /// Sky parameters derived from this weather: zenith = base blue tinted by
    /// `sky_color`, horizon = `fog_color` haze, sun disc tinted by `sun_color`
    /// with its luminance as intensity, plus the sky cube rotation, the
    /// `sun_dir` direction and the cloud layer parameters.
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
            sky_color: self.sky_color,
            sky_rotation: self.sky_rotation,
            sun_dir: self.sun_dir_vector(),
            clouds_color: self.clouds_color_effective(),
            clouds_alpha: self.clouds_alpha,
            clouds_rotation: self.clouds_rotation,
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
sky_texture = sky\\sky_19_cube
sky_rotation = 0
clouds_texture = sky\\sky_oblaka
clouds_color = 0.675, 0.675, 0.620, 0.5, 1.7
far_plane = 350
fog_distance = 350
fog_color = 0.478, 0.506, 0.545
fog_density = 0.9
rain_density = 0.85 ;	=	0.85
rain_color = 0.62, 0.66, 0.76
wind_velocity = 20.0
wind_direction = 0.0
ambient = 0.0725, 0.075, 0.0775
hemi_color = 0.625, 0.65, 0.675, 1.0
sun_color = 0.50, 0.47, 0.415
sun_dir = -47.0, 10
";

    /// Later-hour section of the same file (differs in `sun_dir` + clouds).
    const SAMPLE_HOURS: &str = "\
[default_weather_clear_08]
sky_color = 1.0, 0.9, 0.8
fog_color = 0.6, 0.5, 0.4
sun_color = 0.9, 0.7, 0.5
sky_rotation = 180
clouds_rotation = 90
clouds_color = 0.5, 0.5, 0.5, 0.0, 1.0
far_plane = 9000
sun_dir = -25.0, 291
rain_density = 3.0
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
            sky_color: [f32::NAN, 1.0, 2.0],
            sky_rotation: f32::INFINITY,
            sun_dir: [f32::NAN, 1.0, 0.0],
            clouds_color: [-1.0, 0.5, 20.0],
            clouds_alpha: 5.0,
            clouds_rotation: f32::NAN,
        }
        .sanitized();
        let d = SkySettings::default();
        assert!(!s.enabled);
        assert_eq!(s.zenith_color, [d.zenith_color[0], 0.0, 8.0]);
        assert_eq!(s.horizon_color, [0.1, d.horizon_color[1], 0.3]);
        assert_eq!(s.sun_intensity, d.sun_intensity);
        assert_eq!(s.horizon_exponent, 0.05);
        assert_eq!(s.haze, 1.0);
        assert_eq!(s.sky_color, [d.sky_color[0], 1.0, 2.0]);
        assert_eq!(s.sky_rotation, 0.0, "non-finite rotation falls back");
        assert_eq!(s.sun_dir[1], 1.0);
        assert_eq!(s.clouds_color, [0.0, 0.5, 8.0]);
        assert_eq!(s.clouds_alpha, 1.0, "cloud alpha clamps to 0..=1");
        assert_eq!(s.clouds_rotation, 0.0);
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
        // Wave 20B keys: sky texture name, rotation, clouds, far plane, rain.
        assert_eq!(w.sky_texture, "sky\\sky_19_cube");
        assert_eq!(w.clouds_texture, "sky\\sky_oblaka");
        assert_eq!(w.sky_rotation, 0.0);
        assert_eq!(w.clouds_rotation, 0.0, "clouds_rotation defaults to sky_rotation");
        assert_eq!(w.clouds_color, [0.675, 0.675, 0.620]);
        assert_eq!(w.clouds_alpha, 0.5);
        assert_eq!(w.clouds_multiplier, 1.7);
        let eff = w.clouds_color_effective();
        assert!((eff[0] - 0.675 * 0.5 * 1.7).abs() < 1e-6, "X-Ray applies 0.5*multiplier");
        assert!((w.far_plane - 350.0).abs() < 1e-6);
        assert!((w.rain_density - 0.85).abs() < 1e-6);
        assert_eq!(w.rain_color, [0.62, 0.66, 0.76]);
        assert_eq!(w.hemi_color, [0.625, 0.65, 0.675, 1.0]);
        assert_eq!(w.sun_dir, [-47.0, 10.0]);
        let sv = w.sun_dir_vector();
        assert!(sv[1] < 0.0, "sun below the horizon (elevation -47 deg)");
        assert!((sv[0] * sv[0] + sv[1] * sv[1] + sv[2] * sv[2] - 1.0).abs() < 1e-5);
        assert!((sky.sky_rotation - 0.0).abs() < 1e-7);
        assert_eq!(sky.sky_color, [1.0, 1.0, 1.0]);
        assert_eq!(sky.clouds_alpha, 0.5);
        assert!((sky.clouds_color[0] - eff[0]).abs() < 1e-6);
        assert!((sky.sun_dir[1] - sv[1]).abs() < 1e-6);
        // The packed uniform carries the weather sky/cloud parameters.
        let p = pack_sky_uniform_ex(&sky, &Environment::default(), &[0.0; 16], [0.0; 3], 7.5, true, true);
        assert_eq!(p.len(), SKY_UNIFORM_FLOATS);
        assert_eq!(p[41], 1.0, "has sky cube flag");
        assert!((p[42] - 0.5).abs() < 1e-6, "clouds alpha");
        assert!((p[43] - 7.5).abs() < 1e-6, "cloud time");
        assert!((p[23] - 0.70 * sky.sun_intensity).abs() < 1e-5);
        // Without a bound texture/time the default sky pack is unchanged.
        let d = pack_sky_uniform(&SkySettings::default(), &Environment::default(), &[0.0; 16], [0.0; 3]);
        assert_eq!(d[41], 0.0);
        assert_eq!(d[42], 0.0);
        assert_eq!(d[43], 0.0);
        let mut env = Environment::default();
        let old_sun = env.sun_color;
        w.apply_to_environment(&mut env);
        assert_eq!(env.fog_color, sky.horizon_color);
        assert!((env.fog_density - 0.9 / 350.0).abs() < 1e-6);
        assert_eq!(env.sun_color, old_sun, "lighting stays untouched");
    }

    #[test]
    fn parses_weather_hour_sections_and_rotations() {
        let w = Weather::parse_at_hour("weather_default_clear", SAMPLE_HOURS, 8)
            .expect("hour 8 section");
        assert_eq!(w.section, "default_weather_clear_08");
        assert!((w.sky_rotation - std::f32::consts::PI).abs() < 1e-6, "180 deg -> pi");
        assert!((w.clouds_rotation - std::f32::consts::FRAC_PI_2).abs() < 1e-6, "90 deg -> pi/2");
        assert_eq!(w.clouds_alpha, 0.0, "clear hour: clouds invisible");
        assert!((w.far_plane - 9000.0).abs() < 1e-3);
        assert_eq!(w.rain_density, 1.0, "rain_density clamps to 0..=1");
        assert_eq!(w.sun_dir, [-25.0, 291.0]);
        // clouds_rotation defaults to sky_rotation when absent.
        let only_sky = Weather::parse(
            "w",
            "[w_3]\nfog_color = 0.1, 0.2, 0.3\nsky_rotation = 180\nrain_density = 0.25\n",
        )
        .expect("sky rotation only");
        assert!((only_sky.clouds_rotation - std::f32::consts::PI).abs() < 1e-6);
        assert!((only_sky.rain_density - 0.25).abs() < 1e-6);
        // An unknown hour falls back to the weather-named section (no panic).
        let any = Weather::parse_at_hour("weather_default_clear", SAMPLE_HOURS, 23).expect("fallback");
        assert_eq!(any.section, "default_weather_clear_08");
        // Missing sky/clouds keys stay empty and clouds stay invisible.
        let bare = Weather::parse("w", "[marsh_7]\nfog_color = 0.1, 0.2, 0.3\n").expect("bare");
        assert_eq!(bare.sky_texture, "");
        assert_eq!(bare.clouds_texture, "");
        assert_eq!(bare.clouds_alpha, 0.0);
        assert_eq!(bare.clouds_color_effective(), [0.0, 0.0, 0.0]);
        assert_eq!(bare.far_plane, 0.0);
        assert_eq!(bare.rain_density, 0.0);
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

    #[test]
    fn clouds_color_accepts_four_and_five_values() {
        // 5-value form (rgb, opacity, colour multiplier).
        let five = Weather::parse(
            "w5",
            "[w5_12]\nfog_color = 0.4, 0.4, 0.4\nclouds_color = 0.675, 0.675, 0.620, 0.5, 1.7\n",
        )
        .expect("five-value clouds_color");
        assert_eq!(five.clouds_color, [0.675, 0.675, 0.620]);
        assert_eq!(five.clouds_alpha, 0.5);
        assert_eq!(five.clouds_multiplier, 1.7);
        assert!((five.clouds_color_effective()[0] - 0.675 * 0.5 * 1.7).abs() < 1e-6);

        // 4-value form (`clouds_color = r, g, b, alpha`): the colour
        // multiplier defaults to 1.0. The real `weather_surge.ltx` carries
        // `clouds_color = 0.5, 0.5, 0.5, 0.0` (tabs) in all eight sections.
        let four = Weather::parse(
            "w4",
            "[w4_12]\nfog_color = 0.4, 0.4, 0.4\nclouds_color = 0.25, 0.5, 0.75, 0.0\n",
        )
        .expect("four-value clouds_color");
        assert_eq!(four.clouds_color, [0.25, 0.5, 0.75], "rgb kept for 4 values");
        assert_eq!(four.clouds_alpha, 0.0);
        assert_eq!(four.clouds_multiplier, 1.0, "multiplier defaults to 1.0");
        assert!((four.clouds_color_effective()[0] - 0.25 * 0.5).abs() < 1e-6);
        // A 4-value section with non-zero opacity is visible (the regression
        // the 5-value-only parser silently dropped).
        assert_eq!(four.sky_settings().clouds_alpha, 0.0);
        let four_visible = Weather::parse(
            "w4v",
            "[w4v_12]\nfog_color = 0.4, 0.4, 0.4\nclouds_color = 0.5, 0.5, 0.5, 0.75\n",
        )
        .expect("visible four-value clouds_color");
        assert_eq!(four_visible.clouds_alpha, 0.75);
        assert!(four_visible.sky_settings().clouds_alpha > 0.0);
        assert_ne!(four_visible.sky_settings().clouds_color, [0.0, 0.0, 0.0]);

        // Real data when the install is present (`weather_surge.ltx`).
        let surge = std::path::Path::new(r"D:\Games\GlobalWarRust\gamedata\configs\weathers\weather_surge.ltx");
        if let Ok(text) = std::fs::read_to_string(surge) {
            let w = Weather::parse_at_hour("weather_surge", &text, 12).expect("surge section");
            assert_eq!(w.clouds_color, [0.5, 0.5, 0.5], "4-value rgb parsed");
            assert_eq!(w.clouds_alpha, 0.0, "4-value alpha parsed");
            assert_eq!(w.clouds_multiplier, 1.0);
        }
    }
}
