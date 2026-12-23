//! World lighting / atmosphere parameters (`sun + ambient + fog`).
//!
//! The GPU shaders (`WORLD_WGSL`, `SCENE_WGSL`, skinned pipelines) use one
//! shared uniform buffer filled by [`crate::Renderer::set_environment`].
//! Lighting is intentionally simple: Lambert sun + constant ambient, and
//! exponential fog by view-space depth (no shadows, no specular, no PBR yet).

/// World-space environment lighting uniform.
///
/// Directions point *towards* the light; the renderer normalizes `sun_dir`
/// and clamps negative intensities/densities before uploading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Environment {
    /// Direction towards the sun (normalized on upload; zero falls back to
    /// the default direction).
    pub sun_dir: [f32; 3],
    /// Linear RGB color of the sun.
    pub sun_color: [f32; 3],
    /// Diffuse sun intensity (`shade = ambient + sun_color * intensity * max(dot(n, l), 0)`).
    pub sun_intensity: f32,
    /// Constant linear RGB ambient term.
    pub ambient: [f32; 3],
    /// Linear RGB color the scene fades into with fog.
    pub fog_color: [f32; 3],
    /// Exponential fog density per world unit (`0.0` = fog disabled).
    /// Fog factor is `1 - exp(-density * depth)`.
    pub fog_density: f32,
}

impl Default for Environment {
    /// Default environment approximating the pre-environment look of the
    /// renderer: the old key light direction as the sun (`0.70` intensity,
    /// white), ambient `0.30` (replaces the old weak fill light), the original
    /// clear colour as fog colour and fog disabled (`0.0`).
    fn default() -> Self {
        Self {
            sun_dir: normalize_dir([0.45, 0.85, 0.35]),
            sun_color: [1.0, 1.0, 1.0],
            sun_intensity: 0.70,
            ambient: [0.30, 0.30, 0.30],
            fog_color: [0.045, 0.06, 0.09],
            fog_density: 0.0,
        }
    }
}

impl Environment {
    /// Packs the uniform into 16 floats matching `EnvironmentUniform` in the
    /// WGSL shaders: `sun_dir.xyz + intensity`, `sun_color`, `ambient`,
    /// `fog_color.rgb + density`.
    pub fn pack(&self) -> [f32; 16] {
        let dir = normalize_dir(self.sun_dir);
        let clean = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
        let clean_color = |c: [f32; 3]| -> [f32; 3] {
            [
                if c[0].is_finite() { c[0] } else { 0.0 },
                if c[1].is_finite() { c[1] } else { 0.0 },
                if c[2].is_finite() { c[2] } else { 0.0 },
            ]
        };
        let sun = clean_color(self.sun_color);
        let amb = clean_color(self.ambient);
        let fog = clean_color(self.fog_color);
        [
            dir[0],
            dir[1],
            dir[2],
            clean(self.sun_intensity),
            sun[0],
            sun[1],
            sun[2],
            0.0,
            amb[0],
            amb[1],
            amb[2],
            0.0,
            fog[0],
            fog[1],
            fog[2],
            clean(self.fog_density),
        ]
    }
}

fn normalize_dir(d: [f32; 3]) -> [f32; 3] {
    if !(d[0].is_finite() && d[1].is_finite() && d[2].is_finite()) {
        return normalize_dir(Environment::default().sun_dir);
    }
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if len <= 1e-6 || !len.is_finite() {
        // Fall back to the default key light direction.
        return normalize_dir([0.45, 0.85, 0.35]);
    }
    [d[0] / len, d[1] / len, d[2] / len]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_normalized_and_sane() {
        let e = Environment::default();
        let p = e.pack();
        let len = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
        assert!((len - 1.0).abs() < 1e-5);
        assert_eq!(p[3], 0.70);
        assert_eq!(&p[8..11], &[0.30, 0.30, 0.30]);
        assert_eq!(p[15], 0.0);
        // The legacy key light direction is preserved.
        assert!((p[0] - 0.43974).abs() < 1e-3);
        assert!((p[1] - 0.83062).abs() < 1e-3);
        assert!((p[2] - 0.34202).abs() < 1e-3);
    }

    #[test]
    fn pack_normalizes_and_sanitizes() {
        let e = Environment {
            sun_dir: [0.0, 0.0, 0.0],
            sun_color: [1.0, f32::NAN, 0.5],
            sun_intensity: -3.0,
            ambient: [f32::INFINITY, 0.2, 0.3],
            fog_color: [0.1, 0.2, 0.3],
            fog_density: 0.01,
        };
        let p = e.pack();
        let len = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
        assert!((len - 1.0).abs() < 1e-5, "zero dir falls back and normalizes");
        assert_eq!(p[3], 0.0, "negative intensity clamps to zero");
        assert_eq!(p[5], 0.0, "NaN color becomes zero");
        assert_eq!(p[8], 0.0, "infinite ambient becomes zero");
        assert_eq!(p[15], 0.01);

        let long = Environment {
            sun_dir: [2.0, 0.0, 0.0],
            ..Environment::default()
        };
        let p = long.pack();
        assert_eq!(&p[0..3], &[1.0, 0.0, 0.0]);
    }
}
