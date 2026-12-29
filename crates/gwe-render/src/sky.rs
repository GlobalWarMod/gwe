//! Procedural sky + weather settings (wave 14C).
//!
//! `gwe-render` draws a full-screen sky triangle at the far plane of every
//! scene pass (depth `<=` test against the cleared depth buffer, no depth
//! write), so geometry always covers it and closed levels stay unaffected.
//! The procedural sky and water share an analytic gradient and single
//! scattering model. The weather atlas retains its own authored lighting.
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
    /// Palette for the clear background shared by sky and water. Derive it
    /// from the interpolated weather, so a change of atlas at an hour boundary
    /// cannot introduce a jump. The unused cube tint carries the sunward glow.
    pub(crate) fn clear_background(mut self) -> Self {
        let [r, g, b] = self.horizon_color;
        let haze = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        // The night keys can still have a moon (sun intensity 0.1) and the
        // weather horizon has a constant 0.04 floor even with black fog.
        let direct = ((self.sun_intensity - 0.1) * 3.0).clamp(0.0, 1.0);
        let daylight = ((haze - 0.04) * 3.2 + direct * 0.3).clamp(0.0, 1.0);
        let clear = (direct + (haze - 0.28).max(0.0) * 3.0).min(1.0);
        let warmth = (self.sun_color[0] - self.sun_color[2] - 0.12).max(0.0);
        for i in 0..3 {
            let tint = self.sky_color[i];
            let night = [0.010, 0.018, 0.042][i] * tint;
            let diffuse = 0.62 * self.horizon_color[i] * tint;
            let blue = self.zenith_color[i] * 0.65;
            self.zenith_color[i] = lerp_f32(night, lerp_f32(diffuse, blue, clear), daylight);
            self.sky_color[i] = tint * self.sun_color[i] * (0.12 * direct + 1.6 * warmth);
        }
        self
    }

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

/// In the clear-sky path the two gradient vectors carry scattering strength
/// and weather haze. Fade solar scattering before the light switches to the
/// moon. The horizon mist is independent and can stay visible at night.
pub(crate) fn pack_atmosphere(
    gradient: &mut [f32],
    controls: crate::celestial::SkyControls,
    night: f32,
) {
    debug_assert_eq!(gradient.len(), 8);
    let scale = |v: f32| if v.is_finite() { v.clamp(0., 2.) } else { 1. };
    let day = (1. - night * 2.).clamp(0., 1.);
    gradient[3] = scale(controls.scattering) * day * day * (3. - 2. * day);
    gradient[7] *= scale(controls.haze);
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
    /// `sun_dir` as written: `[altitude, azimuth]` in degrees (X-Ray calls
    /// `setHP(azimuth, altitude)`); it is the light direction pointing down,
    /// so the daytime altitude is negative (noon `-47, 10` = 47 deg above the
    /// horizon, light travelling down); see [`Weather::sun_dir_vector`].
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
    /// `water_intensity` (default `1.0`): absorption scale of the `high`
    /// water shader (missing key keeps the default).
    pub water_intensity: f32,
    /// `flares` key: `flares.ltx` section (`flares_default`, `flares_moon`,
    /// `flares_sun_rise`, ...); empty when the weather has no flare.
    pub flares: String,
    /// `bolt_period` in seconds (mean interval between lightning flashes;
    /// `0` = the weather has no lightning).
    pub bolt_period: f32,
    /// `bolt_duration` in seconds (how long a lightning flash lasts).
    pub bolt_duration: f32,
    /// `thunderbolt` key: `thunderbolt.ltx` collection section
    /// (`thunderbolt_collection_default`, `thunderbolt_collection_stancia`,
    /// ...). Empty when the section names no collection. Compatibility: an
    /// absent key (old custom weather files) means the same as an explicitly
    /// empty `thunderbolt =` (the shipped clear / rain / pasmurno sections) —
    /// the X-Ray default, no lightning; only an existing collection named
    /// here enables bolts.
    pub thunderbolt: String,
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
            flares: get("flares").map(str::trim).unwrap_or("").to_string(),
            bolt_period: clean(get("bolt_period").and_then(parse_f32)),
            bolt_duration: clean(get("bolt_duration").and_then(parse_f32)),
            thunderbolt: get("thunderbolt").map(str::trim).unwrap_or("").to_string(),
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
    /// (`setHP(azimuth, elevation)`, both degrees, in X-Ray's convention where
    /// the stored altitude is negative above the horizon because `sun_dir` is
    /// the *light* direction pointing down; the visible sun sits opposite it).
    pub fn sun_dir_vector(&self) -> [f32; 3] {
        if self.sun_dir == [0.0, 0.0] {
            // Missing key: let the sky fall back to the environment sun.
            return [0.0, 0.0, 0.0];
        }
        let light =
            dir_from_hp(self.sun_dir[1].to_radians(), self.sun_dir[0].to_radians());
        [-light[0], -light[1], -light[2]]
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
/// Linear interpolation of two scalars.
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Linear interpolation of two RGB colours.
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        lerp_f32(a[0], b[0], t),
        lerp_f32(a[1], b[1], t),
        lerp_f32(a[2], b[2], t),
    ]
}

/// Shortest-arc interpolation of two angles in degrees (azimuth wrap).
fn lerp_deg(a: f32, b: f32, t: f32) -> f32 {
    let d = (b - a + 180.0).rem_euclid(360.0) - 180.0;
    let r = (a + d * t).rem_euclid(360.0);
    if r > 180.0 {
        r - 360.0
    } else {
        r
    }
}

/// Per-hour weather of one `weathers/<name>.ltx`: the 24 sections
/// `_00.._23` sampled at a fractional hour (`--weather-cycle`). The numeric
/// keys are interpolated linearly, the texture / name keys follow the lower
/// hour (`t < 0.5`) or the upper one.
#[derive(Clone, Debug)]
pub struct WeatherDay {
    /// Weather file name (without `.ltx`).
    pub name: String,
    /// The 24 hourly samples (`None` when the file has no weather keys).
    pub hours: [Option<Weather>; 24],
}

impl WeatherDay {
    /// Parses every hour section (`_00.._23`) of `text`; `None` when no hour
    /// yields a usable weather section.
    pub fn parse(name: &str, text: &str) -> Option<Self> {
        let hours: [Option<Weather>; 24] =
            std::array::from_fn(|h| Weather::parse_at_hour(name, text, h as u8));
        let any = hours.iter().any(Option::is_some);
        any.then(|| Self {
            name: name.to_string(),
            hours,
        })
    }

    /// Weather at `hour` (`0..24`, fractional; wraps at midnight): linear
    /// interpolation between the two adjacent hour samples.
    pub fn at(&self, hour: f32) -> Option<Weather> {
        let h = if hour.is_finite() {
            hour.rem_euclid(24.0)
        } else {
            0.0
        };
        let i = (h.floor() as usize) % 24;
        let j = (i + 1) % 24;
        let t = h - h.floor();
        match (self.hours[i].as_ref(), self.hours[j].as_ref()) {
            (Some(a), Some(b)) => Some(Weather::lerp(a, b, t)),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        }
    }
}

impl Weather {
    /// Linear interpolation of two hourly weather samples (`t` in `0..=1`):
    /// colours / densities / wind / `sun_dir` (azimuth shortest arc) blend
    /// smoothly; the sky / clouds textures and `section` follow the nearer
    /// hour.
    pub fn lerp(a: &Weather, b: &Weather, t: f32) -> Weather {
        let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
        let from_b = t >= 0.5;
        let hemi = |k: usize| lerp_f32(a.hemi_color[k], b.hemi_color[k], t);
        Weather {
            name: a.name.clone(),
            section: if from_b {
                b.section.clone()
            } else {
                a.section.clone()
            },
            sky_color: lerp_rgb(a.sky_color, b.sky_color, t),
            sky_texture: if from_b {
                b.sky_texture.clone()
            } else {
                a.sky_texture.clone()
            },
            sky_rotation: lerp_f32(a.sky_rotation, b.sky_rotation, t),
            clouds_texture: if from_b {
                b.clouds_texture.clone()
            } else {
                a.clouds_texture.clone()
            },
            clouds_color: lerp_rgb(a.clouds_color, b.clouds_color, t),
            clouds_alpha: lerp_f32(a.clouds_alpha, b.clouds_alpha, t),
            clouds_multiplier: lerp_f32(a.clouds_multiplier, b.clouds_multiplier, t),
            clouds_rotation: lerp_f32(a.clouds_rotation, b.clouds_rotation, t),
            far_plane: lerp_f32(a.far_plane, b.far_plane, t),
            fog_color: lerp_rgb(a.fog_color, b.fog_color, t),
            fog_density: lerp_f32(a.fog_density, b.fog_density, t),
            fog_distance: lerp_f32(a.fog_distance, b.fog_distance, t),
            sun_color: lerp_rgb(a.sun_color, b.sun_color, t),
            sun_dir: [
                lerp_f32(a.sun_dir[0], b.sun_dir[0], t),
                lerp_deg(a.sun_dir[1], b.sun_dir[1], t),
            ],
            hemi_color: [hemi(0), hemi(1), hemi(2), hemi(3)],
            ambient: lerp_rgb(a.ambient, b.ambient, t),
            rain_density: lerp_f32(a.rain_density, b.rain_density, t).clamp(0.0, 1.0),
            rain_color: lerp_rgb(a.rain_color, b.rain_color, t),
            wind_velocity: lerp_f32(a.wind_velocity, b.wind_velocity, t),
            wind_direction: lerp_deg(a.wind_direction, b.wind_direction, t),
            water_intensity: lerp_f32(a.water_intensity, b.water_intensity, t),
            flares: if from_b {
                b.flares.clone()
            } else {
                a.flares.clone()
            },
            bolt_period: lerp_f32(a.bolt_period, b.bolt_period, t),
            bolt_duration: lerp_f32(a.bolt_duration, b.bolt_duration, t),
            // Reference key: follows the nearer hour, like `flares` (a
            // collection name cannot be blended; a switch between a storm
            // and a calm hour changes it at the midpoint).
            thunderbolt: if from_b {
                b.thunderbolt.clone()
            } else {
                a.thunderbolt.clone()
            },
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
    fn clear_sky_tracks_day_twilight_overcast_and_moonlight() {
        let mut weather = Weather::parse("weather_default_clear", SAMPLE).unwrap();
        let day = weather.sky_settings().clear_background();
        assert!(day.zenith_color[2] > day.zenith_color[0] * 3.0);
        weather.fog_color = [0.333, 0.341, 0.431];
        weather.sun_color = [0.729, 0.308, 0.206];
        let dusk = weather.sky_settings().clear_background();
        assert!(dusk.sky_color[0] > day.sky_color[0] * 2.0);
        assert!(dusk.sky_color[0] > dusk.sky_color[2] * 2.0);
        weather.fog_color = [0.172, 0.176, 0.196];
        weather.sun_color = [0.0; 3];
        let storm = weather.sky_settings().clear_background();
        assert!(storm.zenith_color[2] < storm.zenith_color[0] * 1.25);
        weather.fog_color = [0.0; 3];
        weather.sun_color = [0.1; 3];
        weather.sky_color = [0.3; 3];
        let night = weather.sky_settings().clear_background();
        assert!(night.zenith_color[2] < day.zenith_color[2] * 0.05);
        assert!(night.zenith_color[2] > night.zenith_color[0]);
        assert!(night.sky_color.iter().all(|v| *v < 1e-5));
    }

    #[test]
    fn atmosphere_fades_before_the_moon_and_keeps_the_weather_palette() {
        let mut clock = crate::celestial::SkyClock::default();
        let pack = |clock: crate::celestial::SkyClock| {
            let mut gradient = [0.1, 0.2, 0.3, 0.55, 0.4, 0.5, 0.6, 0.35];
            pack_atmosphere(&mut gradient, clock.controls, clock.sample().map_or(0., |s| s.night));
            gradient
        };
        assert_eq!(pack(clock), [0.1, 0.2, 0.3, 1., 0.4, 0.5, 0.6, 0.35]);
        clock.controls.haze = 2.;
        clock.hour = Some(0.);
        assert_eq!((pack(clock)[3], pack(clock)[7]), (0., 0.70));
        clock.hour = Some(12.);
        clock.controls.scattering = 0.;
        clock.controls.haze = 0.;
        assert_eq!((pack(clock)[3], pack(clock)[7]), (0., 0.));
        clock.controls.scattering = f32::NAN;
        clock.controls.haze = f32::INFINITY;
        assert_eq!((pack(clock)[3], pack(clock)[7]), (1., 0.35));
    }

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
        assert!(
            sv[1] > 0.0,
            "towards the sun is above the horizon (light altitude -47 deg -> +47)"
        );
        assert!((sv[0] * sv[0] + sv[1] * sv[1] + sv[2] * sv[2] - 1.0).abs() < 1e-5);
        // Missing sun_dir falls back to the environment direction.
        assert_eq!(
            Weather {
                sun_dir: [0.0, 0.0],
                ..w.clone()
            }
            .sun_dir_vector(),
            [0.0, 0.0, 0.0]
        );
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
    #[test]
    fn wave23_weather_parses_bolt_and_flare_keys() {
        let w = Weather::parse(
            "weather_default_groza",
            "[default_weather_groza_12]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nflares = flares_moon_amk\nbolt_period = 4.5\nbolt_duration = 0.35\n",
        )
        .expect("groza section");
        assert_eq!(w.flares, "flares_moon_amk");
        assert!((w.bolt_period - 4.5).abs() < 1e-6);
        assert!((w.bolt_duration - 0.35).abs() < 1e-6);
        // Missing keys -> empty flare and zero bolt period.
        let bare = Weather::parse("w", "[w_12]\nfog_color = 0.1, 0.2, 0.3\n").expect("bare");
        assert_eq!(bare.flares, "");
        assert_eq!(bare.bolt_period, 0.0);
        assert_eq!(bare.bolt_duration, 0.0);
        // Real weather files when the test root is present.
        let path = std::path::Path::new(
            r"D:\Games\GlobalWarRust\gamedata\configs\weathers\weather_default_groza.ltx",
        );
        if let Ok(text) = std::fs::read_to_string(path) {
            let g = Weather::parse_at_hour("weather_default_groza", &text, 12).expect("groza");
            assert!(g.bolt_period > 0.0 && g.bolt_duration > 0.0);
            assert!(!g.flares.is_empty());
        }
    }

    #[test]
    fn wave23_weather_day_interpolates_hours() {
        let text = "\
[default_h_08]
sky_color = 0.4, 0.4, 0.4
fog_color = 0.2, 0.2, 0.2
sun_color = 0.2, 0.2, 0.2
rain_density = 0.0
bolt_period = 0.0
sun_dir = -10, 350
flares = flares_moon_amk
[default_h_09]
sky_color = 0.6, 0.6, 0.6
fog_color = 0.4, 0.4, 0.4
sun_color = 0.4, 0.4, 0.4
rain_density = 1.0
bolt_period = 4.0
sun_dir = -20, 10
flares = flares_sun_rise
";
        let day = WeatherDay::parse("weather_h", text).expect("day");
        let a = day.at(8.0).expect("hour 8");
        assert_eq!(a.section, "default_h_08");
        assert!((a.sky_color[0] - 0.4).abs() < 1e-6);
        assert!((a.bolt_period - 0.0).abs() < 1e-6);
        let b = day.at(9.0).expect("hour 9");
        assert!((b.rain_density - 1.0).abs() < 1e-6);
        let mid = day.at(8.5).expect("hour 8.5");
        assert!((mid.sky_color[0] - 0.5).abs() < 1e-5, "sky lerp: {:?}", mid.sky_color);
        assert!((mid.fog_color[0] - 0.3).abs() < 1e-5);
        assert!((mid.rain_density - 0.5).abs() < 1e-5);
        assert!((mid.bolt_period - 2.0).abs() < 1e-5);
        assert!((mid.sun_dir[0] - -15.0).abs() < 1e-4, "elevation lerp");
        // Azimuth 350 -> 10 crosses 0: the shortest arc passes 0 (not 180).
        assert!((mid.sun_dir[1] - 0.0).abs() < 1e-4, "azimuth wrap: {}", mid.sun_dir[1]);
        assert_eq!(mid.flares, "flares_sun_rise", "t >= 0.5 follows the upper hour");
        assert_eq!(day.at(8.4).expect("hour 8.4").flares, "flares_moon_amk");
        assert_eq!(day.at(8.75).expect("hour 8.75").flares, "flares_sun_rise");
        // Hour wraps at midnight.
        assert!(day.at(24.0).is_some());
        assert!(day.at(-1.0).is_some());
        assert!(WeatherDay::parse("x", "no sections here").is_none());
        // Real 24-section weather file: interpolated noon is usable.
        let path = std::path::Path::new(
            r"D:\Games\GlobalWarRust\gamedata\configs\weathers\weather_default_clear.ltx",
        );
        if let Ok(text) = std::fs::read_to_string(path) {
            let day = WeatherDay::parse("weather_default_clear", &text).expect("day");
            let w = day.at(12.0).expect("noon");
            assert!(w.sky_color[0] > 0.0);
            assert!(day.at(12.5).is_some());
            assert_eq!(w.name, "weather_default_clear");
        }
    }

    #[test]
    fn l1_thunderbolt_key_follows_the_nearer_hour() {
        let text = "\
[default_h_08]
fog_color = 0.2, 0.2, 0.2
sun_color = 0.2, 0.2, 0.2
thunderbolt =
bolt_period = 3.0
bolt_duration = 0.25
[default_h_09]
fog_color = 0.3, 0.3, 0.3
sun_color = 0.2, 0.2, 0.2
thunderbolt = thunderbolt_collection_default
bolt_period = 4.5
bolt_duration = 0.35
";
        let day = WeatherDay::parse("weather_h", text).expect("day");
        assert_eq!(day.at(8.0).expect("hour 8").thunderbolt, "", "explicitly empty key");
        assert_eq!(
            day.at(9.0).expect("hour 9").thunderbolt,
            "thunderbolt_collection_default"
        );
        assert_eq!(
            day.at(8.4).expect("8.4").thunderbolt,
            "",
            "nearer lower hour keeps its empty collection"
        );
        assert_eq!(
            day.at(8.5).expect("8.5").thunderbolt,
            "thunderbolt_collection_default",
            "midpoint switches to the upper hour like `flares`"
        );
        assert_eq!(
            day.at(8.6).expect("8.6").thunderbolt,
            "thunderbolt_collection_default"
        );
        // Compatibility: an absent key in an old custom weather file is the
        // X-Ray default — the same as an explicitly empty `thunderbolt =`.
        let bare = Weather::parse(
            "w",
            "[w_12]\nfog_color = 0.1, 0.2, 0.3\nbolt_period = 3.0\nbolt_duration = 0.25\n",
        )
        .expect("bare");
        assert_eq!(bare.thunderbolt, "");
        let explicit = Weather::parse("w", "[w_12]\nfog_color = 0.1, 0.2, 0.3\nthunderbolt =\n")
            .expect("explicit empty");
        assert_eq!(explicit.thunderbolt, "");
        assert_eq!(bare.thunderbolt, explicit.thunderbolt);
        assert!(bare.bolt_period > 0.0 && bare.bolt_duration > 0.0);
        // A real groza section names the default collection.
        let groza = Weather::parse(
            "weather_default_groza",
            "[default_weather_groza_12]\nfog_color = 0.1, 0.1, 0.2\nsun_color = 0.2, 0.2, 0.2\nthunderbolt = \t thundERbolt_collection_default \n",
        )
        .expect("groza");
        assert_eq!(groza.thunderbolt, "thundERbolt_collection_default");
    }
}
