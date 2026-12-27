//! Cascaded shadow maps (CSM) + tone mapping settings and the CPU-side
//! cascade math.
//!
//! Everything here is pure CPU (no RHI types): the renderer computes the
//! per-view cascade matrices on the stack each frame and uploads them into the
//! per-view [`SHADOW_UNIFORM_BYTES`] uniform; the WGSL side (`SHADOW_STRUCT`)
//! selects the cascade by view depth and does a manual PCF comparison against
//! the depth textures (`textureLoad`, no comparison sampler needed).
//!
//! Shadow maps are only enabled when [`ShadowSettings::enabled`] is `true`;
//! the default (`enabled: false`) leaves every scene shader on the original
//! `vis = 1.0` path, so existing scenes render pixel-identically.

use glam::{Mat4, Vec3};

use crate::environment::Environment;
use crate::view::Camera;

/// Maximum number of cascades supported (uniform + bind group layout are
/// fixed to this many slots).
pub const MAX_SHADOW_CASCADES: u32 = 4;

/// Depth margin (metres) of the light-space ortho box **toward the sun**:
/// casters (trees, poles, buildings) stand above the receiver slice and cast
/// into it; without the margin their upper geometry is clipped by the cascade
/// depth range and shadows lose parts / change shape as the cascade box moves
/// with the camera.
pub const SHADOW_CASTER_DEPTH_MARGIN_M: f32 = 120.0;
/// Size in bytes of the shadow sampling uniform (`ShadowUniform` in WGSL):
/// 4 cascade matrices (256) + splits (16) + params (16) + params2 (16) + pad (16).
pub const SHADOW_UNIFORM_BYTES: u64 = 320;
/// Floats in the shadow sampling uniform (= 320 bytes).
pub const SHADOW_UNIFORM_FLOATS: usize = 80;
/// Size in bytes of a depth-only shadow pass uniform (`view_proj` + `model`).
pub const SHADOW_PASS_UNIFORM_BYTES: u64 = 128;
/// Size in bytes of the batched-skinned shadow pass uniform
/// (`view_proj` + `bones` vec4<u32>).
pub const SHADOW_BATCH_UNIFORM_BYTES: u64 = 80;

/// Cascaded shadow map settings.
///
/// All values are clamped by [`ShadowSettings::sanitized`] when applied through
/// `Renderer::set_shadows` (never panics on out-of-range / non-finite input).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowSettings {
    /// Master switch. `false` (default) = no shadow passes, no shadowing.
    pub enabled: bool,
    /// Shadow map resolution per cascade (square), clamped to
    /// `256..=4096`. Default `2048`.
    pub resolution: u32,
    /// Number of cascades, clamped to `1..=4`. Default `2`.
    pub cascades: u32,
    /// Furthest camera distance covered by the last cascade (metres),
    /// clamped to `1..=5000`. Default `120`.
    pub max_distance: f32,
    /// Practical split scheme blend: `log` weight (`1.0` = logarithmic,
    /// `0.0` = uniform), clamped to `0..=1`. Default `0.8`.
    pub split_lambda: f32,
    /// Constant depth bias subtracted from the fragment's light-space depth
    /// before comparison (0..1 depth units), clamped to `0..=0.5`.
    pub depth_bias: f32,
    /// World-space offset along the surface normal applied before projecting
    /// into light space (`normal_bias`), clamped to `0..=5`.
    pub normal_bias: f32,
    /// PCF kernel radius: `0` = 1×1 (hard), `1` = 3×3, `2` = 5×5. Clamped to
    /// `0..=2`. Default `1`.
    pub pcf_radius: u32,
    /// How much the shadow darkens direct sun light (`0` = no shadow,
    /// `1` = full), clamped to `0..=1`. Default `1.0`.
    pub strength: f32,
}

impl Default for ShadowSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            resolution: 2048,
            cascades: 2,
            max_distance: 120.0,
            split_lambda: 0.8,
            depth_bias: 0.0015,
            normal_bias: 0.04,
            pcf_radius: 1,
            strength: 1.0,
        }
    }
}

impl ShadowSettings {
    pub const MIN_RESOLUTION: u32 = 256;
    pub const MAX_RESOLUTION: u32 = 4096;

    /// Clamps every field into its supported range (non-finite floats fall
    /// back to the default of that field).
    pub fn sanitized(self) -> Self {
        let clean = |v: f32, def: f32| if v.is_finite() { v } else { def };
        let d = Self::default();
        Self {
            enabled: self.enabled,
            resolution: self
                .resolution
                .clamp(Self::MIN_RESOLUTION, Self::MAX_RESOLUTION),
            cascades: self.cascades.clamp(1, MAX_SHADOW_CASCADES),
            max_distance: clean(self.max_distance, d.max_distance).clamp(1.0, 5000.0),
            split_lambda: clean(self.split_lambda, d.split_lambda).clamp(0.0, 1.0),
            depth_bias: clean(self.depth_bias, d.depth_bias).clamp(0.0, 0.5),
            normal_bias: clean(self.normal_bias, d.normal_bias).clamp(0.0, 5.0),
            pcf_radius: self.pcf_radius.min(2),
            strength: clean(self.strength, d.strength).clamp(0.0, 1.0),
        }
    }
}

/// Tone mapping curve applied to the shaded colour after exposure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TonemapMode {
    /// No curve: `c * exposure` (with `exposure = 1.0` this is a no-op).
    None,
    /// Reinhard: `x / (1 + x)` per channel.
    Reinhard,
    /// ACES filmic approximation (Narkowicz 2015).
    Aces,
    /// X-Ray `tonemap()` curve from `gamedata/shaders/r3/common_functions.h`:
    /// `x * (1 + x / 1.7^2) / (x + 1)` (`fWhiteIntensity = 1.7`, `1.7^2 =
    /// 2.89`), clamped to `0..=1` like the X-Ray LDR `low` target. Maps
    /// `1.0 -> 0.673` (Reinhard maps it to `0.5`) and `2.0 -> 1.0`.
    Xray,
}

impl TonemapMode {
    /// Code packed into the environment uniform (`ambient.w`).
    pub fn code(self) -> f32 {
        match self {
            TonemapMode::None => 0.0,
            TonemapMode::Reinhard => 1.0,
            TonemapMode::Aces => 2.0,
            TonemapMode::Xray => 3.0,
        }
    }
}

/// Smallest accepted exposure multiplier (plan 87 T1): zero or negative
/// exposure would black out the frame and divide by zero in Reinhard, so it
/// clamps to this floor — the same lower bound as the `r_exposure` cvar
/// domain and the `--exposure` CLI clamp.
pub const MIN_EXPOSURE: f32 = 0.05;
/// Largest accepted exposure multiplier: the uniform value stays finite and
/// the tone curves are clamped to `[0, 1]` afterwards.
pub const MAX_EXPOSURE: f32 = 100.0;
/// Saturation point of the tone-curve input `colour * exposure`: the product
/// is clamped to `0..=TONEMAP_INPUT_MAX` so an `inf` can never reach
/// `x / (1 + x)` or the ACES/X-Ray rational curves (`inf / inf = NaN`); every
/// curve already maps this input to `1.0`.
const TONEMAP_INPUT_MAX: f32 = 1.0e12;

/// Exposure / tone mapping settings applied to all scene shaders.
///
/// Default (`exposure: 1.0`, `mode: None`) is a no-op: the output is
/// byte-identical to a renderer without tone mapping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TonemapSettings {
    /// Linear exposure multiplier applied before the curve
    /// (`MIN_EXPOSURE..=MAX_EXPOSURE` after [`Self::sanitized`]; non-finite
    /// falls back to 1.0, `0` / negative values clamp to [`MIN_EXPOSURE`] so a
    /// zero exposure can never zero the image or produce `-Inf` / NaN).
    pub exposure: f32,
    /// Tone mapping curve.
    pub mode: TonemapMode,
}

impl Default for TonemapSettings {
    fn default() -> Self {
        Self {
            exposure: 1.0,
            mode: TonemapMode::None,
        }
    }
}

impl TonemapSettings {
    pub fn sanitized(self) -> Self {
        let exposure = if self.exposure.is_finite() {
            self.exposure.clamp(MIN_EXPOSURE, MAX_EXPOSURE)
        } else {
            1.0
        };
        Self {
            exposure,
            mode: self.mode,
        }
    }
}

/// Packs the environment uniform with the tone mapping controls in the two
/// padding slots the shader reserves for them: `sun_color.w` = exposure,
/// `ambient.w` = tone mapping mode code.
pub fn pack_environment_with_tonemap(env: &Environment, tonemap: &TonemapSettings) -> [f32; 16] {
    let mut p = env.pack();
    let t = tonemap.sanitized();
    p[7] = t.exposure;
    p[11] = t.mode.code();
    p
}

/// One cascade: world-space -> light clip-space matrix (orthographic, depth
/// mapped to `0..=1` for wgpu) plus its view-depth split range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowCascade {
    /// `light_proj * light_view` (world space -> clip space `[-1,1] x [-1,1] x [0,1]`).
    pub view_proj: Mat4,
    /// Start of the cascade's view-depth range (camera-space distance along
    /// the view direction).
    pub split_near: f32,
    /// End of the cascade's view-depth range.
    pub split_far: f32,
}

impl Default for ShadowCascade {
    fn default() -> Self {
        Self {
            view_proj: Mat4::IDENTITY,
            split_near: 0.0,
            split_far: 0.0,
        }
    }
}

/// All cascades of one view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowCascades {
    pub cascades: [ShadowCascade; MAX_SHADOW_CASCADES as usize],
    /// Number of valid cascades (`1..=4`).
    pub count: u32,
}

impl Default for ShadowCascades {
    fn default() -> Self {
        Self {
            cascades: [ShadowCascade::default(); MAX_SHADOW_CASCADES as usize],
            count: 0,
        }
    }
}

/// Practical split scheme: returns the end distance of each cascade
/// (`out[i]` = end of cascade `i`); unused slots repeat the last end so the
/// shader can compare against `splits[c]` unconditionally.
pub fn cascade_splits(near: f32, far: f32, lambda: f32, count: u32) -> [f32; 4] {
    let n = count.clamp(1, MAX_SHADOW_CASCADES) as usize;
    let near = if near.is_finite() { near.max(1e-3) } else { 0.1 };
    let far = if far.is_finite() {
        far.max(near + 1e-3)
    } else {
        near + 300.0
    };
    let lambda = if lambda.is_finite() {
        lambda.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let mut out = [far; 4];
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let p = (i + 1) as f32 / n as f32;
        let log = near * (far / near).powf(p);
        let uniform = near + (far - near) * p;
        *slot = lambda * log + (1.0 - lambda) * uniform;
    }
    let last = out[n - 1];
    for slot in out.iter_mut().skip(n) {
        *slot = last;
    }
    out
}

/// World-space corners of a camera frustum slice `[near, far]` (8 points:
/// 4 at `near`, 4 at `far`).
pub fn frustum_slice_corners(camera: &Camera, aspect: f32, near: f32, far: f32) -> [Vec3; 8] {
    let forward = (camera.target - camera.position).normalize_or_zero();
    let forward = if forward.length_squared() < 0.5 {
        Vec3::NEG_Z
    } else {
        forward
    };
    let mut up = camera.up;
    if up.length_squared() < 1e-8 {
        up = Vec3::Y;
    }
    let mut right = forward.cross(up);
    if right.length_squared() < 1e-8 {
        // Camera looks straight along its up vector: pick any perpendicular.
        let alt = if forward.y.abs() > 0.9 { Vec3::X } else { Vec3::Y };
        right = forward.cross(alt);
    }
    let right = right.normalize_or_zero();
    let up = right.cross(forward).normalize_or_zero();
    let tan_y = (camera.fov_y_deg.to_radians() * 0.5)
        .tan()
        .clamp(0.01, 10.0);
    let tan_x = tan_y * aspect.max(0.01);
    let mut out = [Vec3::ZERO; 8];
    for (i, &d) in [near, far].iter().enumerate() {
        let center = camera.position + forward * d;
        let hw = tan_x * d;
        let hh = tan_y * d;
        out[i * 4] = center - right * hw - up * hh;
        out[i * 4 + 1] = center + right * hw - up * hh;
        out[i * 4 + 2] = center + right * hw + up * hh;
        out[i * 4 + 3] = center - right * hw + up * hh;
    }
    out
}

fn light_up(sun: Vec3) -> Vec3 {
    if sun.y.abs() > 0.985 {
        Vec3::Z
    } else {
        Vec3::Y
    }
}

/// Computes the cascade matrices of one view from its camera frustum and the
/// sun direction. Pure stack math (no heap allocation).
///
/// Stable CSM: each cascade uses the bounding sphere of its frustum slice, so
/// the light-space box size (`2 * radius`) and therefore the shadow texel size
/// depend only on fov / aspect / split distances — never on camera rotation or
/// position. The sphere centre is snapped to whole texels of the fixed light
/// grid (the grid basis depends only on the sun direction), so texels stay
/// static in world space while the camera moves: shadow edges no longer
/// shimmer or slide. (The previous version fitted a tight light-space box to
/// the slice corners every frame: its width/height changed continuously with
/// camera rotation, rescaling the texel grid each frame.)
pub fn compute_shadow_cascades(
    camera: &Camera,
    aspect: f32,
    sun_dir: Vec3,
    settings: ShadowSettings,
) -> ShadowCascades {
    let s = settings.sanitized();
    let n = s.cascades.clamp(1, MAX_SHADOW_CASCADES);
    let near = if camera.near.is_finite() {
        camera.near.max(0.01)
    } else {
        0.1
    };
    let max_dist = if camera.far.is_finite() {
        camera.far.min(s.max_distance)
    } else {
        s.max_distance
    };
    let far = max_dist.max(near + 0.01);
    let ends = cascade_splits(near, far, s.split_lambda, n);
    let sun = if sun_dir.length_squared() > 1e-8 && sun_dir.is_finite() {
        sun_dir.normalize()
    } else {
        Vec3::new(0.45, 0.85, 0.35).normalize()
    };
    // Camera forward (same fallback as `frustum_slice_corners`).
    let forward = (camera.target - camera.position).normalize_or_zero();
    let forward = if forward.length_squared() < 0.5 {
        Vec3::NEG_Z
    } else {
        forward
    };
    let tan_y = (camera.fov_y_deg.to_radians() * 0.5)
        .tan()
        .clamp(0.01, 10.0);
    let tan_x = tan_y * aspect.max(0.01);
    let hint = light_up(sun);
    // Fixed light-space basis: depends only on the sun direction.
    let light_rot = glam::camera::rh::view::look_at_mat4(Vec3::ZERO, -sun, hint);
    let inv_light = light_rot.inverse();
    let res = s.resolution.max(1) as f32;
    let mut out = ShadowCascades::default();
    out.count = n;
    let mut prev = near;
    for (i, cascade) in out.cascades.iter_mut().enumerate().take(n as usize) {
        let end = ends[i].max(prev + 1e-3);
        // Bounding sphere of the frustum slice [prev, end] in camera space:
        // the farthest corners (at `end`) set the radius; it is independent of
        // the camera orientation.
        let half_depth = (end - prev) * 0.5;
        let radius = ((tan_x * end).powi(2) + (tan_y * end).powi(2) + half_depth * half_depth)
            .sqrt();
        let radius = if radius.is_finite() && radius > 1e-3 {
            radius
        } else {
            1.0
        };
        let center = camera.position + forward * ((prev + end) * 0.5);
        let c_l = light_rot.transform_point3(center);
        let texel = (2.0 * radius) / res;
        let sx = (c_l.x / texel).round() * texel;
        let sy = (c_l.y / texel).round() * texel;
        let snapped = inv_light.transform_point3(Vec3::new(sx, sy, c_l.z));
        let eye_d = radius + 64.0 + SHADOW_CASTER_DEPTH_MARGIN_M;
        let light_view = glam::camera::rh::view::look_at_mat4(snapped + sun * eye_d, snapped, hint);
        let near_d = 64.0f32;
        let far_d = 2.0 * radius + 64.0 + SHADOW_CASTER_DEPTH_MARGIN_M;
        let proj = glam::camera::rh::proj::directx::orthographic(
            -radius, radius, -radius, radius, near_d, far_d,
        );
        *cascade = ShadowCascade {
            view_proj: proj * light_view,
            split_near: prev,
            split_far: end,
        };
        prev = end;
    }
    out
}

/// Packs the shadow sampling uniform (see [`SHADOW_UNIFORM_BYTES`]):
/// `mats[4]`, `splits` (cascade end distances, unused repeat the last),
/// `params` = `(enabled, depth_bias, normal_bias, strength)`,
/// `params2` = `(cascades, resolution, pcf_radius, 0)`.
pub fn pack_shadow_uniform(cascades: &ShadowCascades, settings: &ShadowSettings) -> [f32; 80] {
    let s = settings.sanitized();
    let mut out = [0.0f32; SHADOW_UNIFORM_FLOATS];
    let n = cascades.count.clamp(1, MAX_SHADOW_CASCADES) as usize;
    for (c, slot) in out.chunks_exact_mut(16).take(4).enumerate() {
        let m = cascades.cascades[c].view_proj.to_cols_array();
        slot.copy_from_slice(&m);
    }
    for i in 0..4 {
        out[64 + i] = cascades.cascades[i.min(n - 1)].split_far;
    }
    out[68] = if s.enabled { 1.0 } else { 0.0 };
    out[69] = s.depth_bias;
    out[70] = s.normal_bias;
    out[71] = s.strength;
    out[72] = n as f32;
    out[73] = s.resolution as f32;
    out[74] = s.pcf_radius as f32;
    out[75] = 0.0;
    out
}

/// CPU reference of the shader tone mapping curves (kept in sync with
/// `tonemap_color` in `shaders/gwe/env.wgsl` and `tonemap_hdr` in
/// `shaders/gwe/tonemap_quad.wgsl`; used by tests/examples to predict
/// values).
///
/// Rule table shared with the shaders (plan 87 T1):
/// * exposure is clamped to `MIN_EXPOSURE..=MAX_EXPOSURE` by
///   [`TonemapSettings::sanitized`], so `0` / negative / huge values never
///   reach the curve (no `-Inf` / NaN);
/// * `None` keeps the linear `colour * exposure` product;
/// * every curve zeroes negative and non-finite components before the curve
///   and saturates the scaled input at `TONEMAP_INPUT_MAX`, so the rational
///   curves cannot overflow to `inf / inf = NaN`;
/// * curve outputs are clamped to `[0, 1]` (Reinhard is monotonic in
///   `[0, inf)` with limit `1`, so it never needs a clamp but stays finite).
pub fn tonemap_cpu(c: [f32; 3], settings: &TonemapSettings) -> [f32; 3] {
    let s = settings.sanitized();
    if s.mode == TonemapMode::None {
        return [
            c[0] * s.exposure,
            c[1] * s.exposure,
            c[2] * s.exposure,
        ];
    }
    // Input of the curves: negative / NaN components are zeroed and the
    // scaled value saturates, exactly like `max(c, 0) * exposure` in WGSL
    // with the overflow guard the shaders get for free from the FP16 target.
    let x = [0usize, 1, 2].map(|i| {
        let v = if c[i].is_finite() {
            c[i].max(0.0)
        } else if c[i] > 0.0 {
            TONEMAP_INPUT_MAX
        } else {
            0.0
        };
        (v * s.exposure).min(TONEMAP_INPUT_MAX)
    });
    match s.mode {
        TonemapMode::None => unreachable!("handled above"),
        TonemapMode::Reinhard => x.map(|v| v / (1.0 + v)),
        TonemapMode::Aces => x.map(|v| {
            ((v * (2.51 * v + 0.03)) / (v * (2.43 * v + 0.59) + 0.14)).clamp(0.0, 1.0)
        }),
        TonemapMode::Xray => {
            // `common_functions.h`: white intensity 1.7 -> 1.7^2 = 2.89.
            x.map(|v| (v * (1.0 + v / 2.89) / (v + 1.0)).clamp(0.0, 1.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::default_views;

    fn test_camera() -> Camera {
        Camera::look_at(Vec3::new(7.0, 2.2, 0.0), Vec3::new(0.0, 1.0, 0.0), 60.0)
    }

    #[test]
    fn shadow_settings_sanitize_clamps_bad_values() {
        let bad = ShadowSettings {
            enabled: true,
            resolution: 0,
            cascades: 0,
            max_distance: -5.0,
            split_lambda: 9.0,
            depth_bias: -1.0,
            normal_bias: f32::NAN,
            pcf_radius: 99,
            strength: 4.0,
        }
        .sanitized();
        assert_eq!(bad.resolution, ShadowSettings::MIN_RESOLUTION);
        assert_eq!(bad.cascades, 1);
        assert_eq!(bad.max_distance, 1.0);
        assert_eq!(bad.split_lambda, 1.0);
        assert_eq!(bad.depth_bias, 0.0);
        assert_eq!(bad.normal_bias, ShadowSettings::default().normal_bias);
        assert_eq!(bad.pcf_radius, 2);
        assert_eq!(bad.strength, 1.0);

        let huge = ShadowSettings {
            resolution: u32::MAX,
            cascades: 100,
            max_distance: 1e12,
            split_lambda: f32::NAN,
            depth_bias: f32::INFINITY,
            normal_bias: 1e9,
            strength: -3.0,
            ..ShadowSettings::default()
        }
        .sanitized();
        assert_eq!(huge.resolution, ShadowSettings::MAX_RESOLUTION);
        assert_eq!(huge.cascades, MAX_SHADOW_CASCADES);
        assert_eq!(huge.max_distance, 5000.0);
        assert_eq!(huge.split_lambda, 0.8);
        assert_eq!(huge.depth_bias, ShadowSettings::default().depth_bias);
        assert_eq!(huge.normal_bias, 5.0);
        assert_eq!(huge.strength, 0.0);

        // Default is disabled.
        assert!(!ShadowSettings::default().enabled);
        assert_eq!(ShadowSettings::default().sanitized(), ShadowSettings::default());
    }

    #[test]
    fn tonemap_settings_sanitize_and_default_is_noop() {
        let d = TonemapSettings::default();
        assert_eq!(d.exposure, 1.0);
        assert_eq!(d.mode, TonemapMode::None);
        let bad = TonemapSettings {
            exposure: f32::NAN,
            mode: TonemapMode::Aces,
        }
        .sanitized();
        assert_eq!(bad.exposure, 1.0);
        // Negative / zero exposure clamps to the floor (plan 87 T1) so a zero
        // exposure can never zero the frame or divide by zero in Reinhard.
        assert_eq!(
            TonemapSettings {
                exposure: -2.0,
                mode: TonemapMode::Reinhard
            }
            .sanitized()
            .exposure,
            MIN_EXPOSURE
        );
        // X-Ray white-point curve (`common_functions.h`): 1.0 -> 0.673, 0.5 -> 0.391.
        let xr = tonemap_cpu(
            [1.0, 0.5, 2.0],
            &TonemapSettings {
                exposure: 1.0,
                mode: TonemapMode::Xray,
            },
        );
        assert!((xr[0] - 0.6727).abs() < 1e-3, "xray(1.0) = {}", xr[0]);
        assert!((xr[1] - 0.3906).abs() < 1e-3, "xray(0.5) = {}", xr[1]);
        assert!((xr[2] - 1.0).abs() < 1e-6, "xray(2.0) clamps to 1: {}", xr[2]);
        assert_eq!(TonemapMode::Xray.code(), 3.0);
        // None + exposure 1 is the identity; ACES compresses a bright value.
        let c = [0.9, 0.5, 0.2];
        assert_eq!(tonemap_cpu(c, &d), c);
        let aces = tonemap_cpu([2.0, 1.0, 0.5], &TonemapSettings { exposure: 1.0, mode: TonemapMode::Aces });
        assert!(aces[0] < 1.0 && aces[0] > 0.7);
        let rein = tonemap_cpu([1.0, 0.5, 0.25], &TonemapSettings { exposure: 1.0, mode: TonemapMode::Reinhard });
        assert!((rein[0] - 0.5).abs() < 1e-6);
        // Environment packing keeps exposure/mode in the reserved padding slots.
        let env = Environment::default();
        let p = pack_environment_with_tonemap(&env, &TonemapSettings { exposure: 1.5, mode: TonemapMode::Aces });
        assert_eq!(p[7], 1.5);
        assert_eq!(p[11], 2.0);
        assert_eq!(&p[0..7], &env.pack()[0..7]);
    }

    /// Plan 87 T1: exposure `0`, negative and very large values cannot
    /// produce `-Inf` / NaN in any curve and clamp to one documented range.
    #[test]
    fn tonemap_exposure_extremes_stay_finite_and_clamped() {
        // Sanitize: finite values clamp into MIN_EXPOSURE..=MAX_EXPOSURE.
        for (raw, expected) in [
            (0.0f32, MIN_EXPOSURE),
            (-0.0, MIN_EXPOSURE),
            (-1.0, MIN_EXPOSURE),
            (-1.0e30, MIN_EXPOSURE),
            (MIN_EXPOSURE, MIN_EXPOSURE),
            (2.0, 2.0),
            (MAX_EXPOSURE, MAX_EXPOSURE),
            (1.0e30, MAX_EXPOSURE),
            (f32::MAX, MAX_EXPOSURE),
            (f32::MIN, MIN_EXPOSURE),
        ] {
            let s = TonemapSettings { exposure: raw, mode: TonemapMode::Reinhard }.sanitized();
            assert_eq!(s.exposure, expected, "exposure {raw} sanitizes to {}", s.exposure);
        }
        // Non-finite exposure falls back to the neutral 1.0 (unchanged rule).
        for raw in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let s = TonemapSettings { exposure: raw, mode: TonemapMode::Aces }.sanitized();
            assert_eq!(s.exposure, 1.0, "exposure {raw} falls back to 1.0");
        }
        // Every mode stays finite for 0 / negative / huge exposure and for
        // negative / huge colour inputs (Reinhard used to return -Inf for
        // a negative component with x = -1).
        let colors = [
            [0.0f32, 0.0, 0.0],
            [-1.0, -0.5, 0.5],
            [1.0, 0.5, 0.25],
            [f32::MAX, 1.0e30, -1.0e30],
        ];
        let exposures = [0.0f32, -1.0, MIN_EXPOSURE, 1.0, MAX_EXPOSURE, f32::MAX];
        let modes = [TonemapMode::Reinhard, TonemapMode::Aces, TonemapMode::Xray];
        for mode in modes {
            for exposure in exposures {
                for c in colors {
                    let out = tonemap_cpu(c, &TonemapSettings { exposure, mode });
                    for (i, v) in out.iter().enumerate() {
                        assert!(
                            v.is_finite(),
                            "{mode:?} exposure {exposure} c {c:?} channel {i} = {v}"
                        );
                        assert!(
                            (0.0..=1.0).contains(v),
                            "{mode:?} exposure {exposure} c {c:?} channel {i} = {v} outside 0..1"
                        );
                    }
                }
            }
        }
        // Concrete: exponents that used to collapse or blow up.
        let zero = |mode| tonemap_cpu([1.0, 0.5, 0.25], &TonemapSettings { exposure: 0.0, mode });
        let floor = |mode| {
            tonemap_cpu(
                [1.0, 0.5, 0.25],
                &TonemapSettings { exposure: MIN_EXPOSURE, mode },
            )
        };
        for mode in [TonemapMode::None, TonemapMode::Reinhard, TonemapMode::Aces, TonemapMode::Xray] {
            assert_eq!(zero(mode), floor(mode), "{mode:?}: exposure 0 == MIN_EXPOSURE");
        }
        // Reinhard: negative components are zeroed before the curve (WGSL
        // rule), so [-1, -0.5, 0.5] -> [0, 0, 1/3] instead of [-Inf, -1, 0.333].
        let neg = tonemap_cpu(
            [-1.0, -0.5, 0.5],
            &TonemapSettings { exposure: 1.0, mode: TonemapMode::Reinhard },
        );
        assert_eq!([neg[0], neg[1]], [0.0, 0.0]);
        assert!((neg[2] - 1.0 / 3.0).abs() < 1e-6, "0.5 -> {}", neg[2]);
        // Very large exposure: curves stay finite and bounded, no inf/NaN.
        let big = tonemap_cpu(
            [10.0, 1.0, 0.5],
            &TonemapSettings { exposure: MAX_EXPOSURE, mode: TonemapMode::Reinhard },
        );
        assert!(big.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)), "{big:?}");
        // Reinhard(10 * 100) = 1000 / 1001.
        assert!(
            (big[0] - 1000.0 / 1001.0).abs() < 1e-5,
            "10 * 100 Reinhard = {}",
            big[0]
        );
        // The uniform packed for the GPU carries the clamped exposure too:
        // 0 never reaches the shader as `sun_color.w = 0`.
        let env = Environment::default();
        let p = pack_environment_with_tonemap(
            &env,
            &TonemapSettings { exposure: 0.0, mode: TonemapMode::Reinhard },
        );
        assert_eq!(p[7], MIN_EXPOSURE);
        let p = pack_environment_with_tonemap(
            &env,
            &TonemapSettings { exposure: 1.0e30, mode: TonemapMode::Reinhard },
        );
        assert_eq!(p[7], MAX_EXPOSURE);
    }

    #[test]
    fn cascade_splits_are_monotonic_and_bounded() {
        let near = 0.1f32;
        let far = 120.0f32;
        for lambda in [0.0f32, 0.5, 0.8, 1.0] {
            for count in 1..=4u32 {
                let s = cascade_splits(near, far, lambda, count);
                let mut prev = near;
                for i in 0..count as usize {
                    assert!(s[i] > prev && s[i] <= far + 1e-3, "split {i} of {count}: {}", s[i]);
                    prev = s[i];
                }
                assert!((s[count as usize - 1] - far).abs() < 1e-2, "last split reaches far");
                for i in count as usize..4 {
                    assert_eq!(s[i], s[count as usize - 1], "unused slots repeat last split");
                }
            }
        }
        // Logarithmic gives shorter near cascades than uniform.
        let log = cascade_splits(0.1, 100.0, 1.0, 2);
        let uni = cascade_splits(0.1, 100.0, 0.0, 2);
        assert!(log[0] < uni[0]);
        assert!((uni[0] - 50.05).abs() < 0.01);
        assert!((log[0] - 0.1 * (100.0f32 / 0.1).sqrt()).abs() < 0.01);
        // Bad input does not produce NaN.
        let s = cascade_splits(f32::NAN, f32::NAN, f32::NAN, 0);
        assert!(s.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn cascade_corners_project_inside_clip_and_depth_is_ordered() {
        let camera = test_camera();
        let aspect = 1280.0 / 720.0;
        let sun = Vec3::new(0.45, 0.85, 0.35).normalize();
        for cascades in 1..=4u32 {
            let settings = ShadowSettings {
                enabled: true,
                resolution: 1024,
                cascades,
                max_distance: 80.0,
                ..ShadowSettings::default()
            }
            .sanitized();
            let out = compute_shadow_cascades(&camera, aspect, sun, settings);
            assert_eq!(out.count, cascades);
            let mut prev_end = camera.near.max(0.01);
            for i in 0..cascades as usize {
                let c = &out.cascades[i];
                assert!((c.split_near - prev_end).abs() < 1e-4);
                assert!(c.split_far > c.split_near);
                prev_end = c.split_far;
                assert!(c.view_proj.is_finite());
                // Every corner of the slice lands inside the cascade's clip box.
                let corners = frustum_slice_corners(&camera, aspect, c.split_near, c.split_far);
                for p in corners {
                    let clip = c.view_proj * p.extend(1.0);
                    assert!(clip.w > 0.0);
                    let ndc = clip.truncate() / clip.w;
                    assert!(
                        ndc.x >= -1.0 - 1e-3 && ndc.x <= 1.0 + 1e-3,
                        "cascade {i} corner x {} out of clip",
                        ndc.x
                    );
                    assert!(
                        ndc.y >= -1.0 - 1e-3 && ndc.y <= 1.0 + 1e-3,
                        "cascade {i} corner y {} out of clip",
                        ndc.y
                    );
                    assert!(
                        ndc.z >= -1e-3 && ndc.z <= 1.0 + 1e-3,
                        "cascade {i} corner z {} out of 0..1",
                        ndc.z
                    );
                }
            }
            // The last cascade ends at min(camera.far, max_distance).
            let last = &out.cascades[cascades as usize - 1];
            assert!((last.split_far - 80.0).abs() < 1e-2);
        }
        // A point closer to the sun casts a smaller depth (nearer to light).
        let settings = ShadowSettings {
            enabled: true,
            resolution: 512,
            cascades: 1,
            max_distance: 60.0,
            ..ShadowSettings::default()
        };
        let out = compute_shadow_cascades(&camera, aspect, sun, settings);
        let m = out.cascades[0].view_proj;
        let base = Vec3::new(0.0, 0.0, 0.0);
        let lifted = base + sun * 2.0;
        let z0 = (m * base.extend(1.0)).z;
        let z1 = (m * lifted.extend(1.0)).z;
        assert!(z1 < z0, "point towards the sun must be closer: {z1} < {z0}");
        // Stable under tiny camera motion: texel snapping quantizes the box.
        let mut moved = camera;
        moved.position.x += 1e-5;
        let out2 = compute_shadow_cascades(&moved, aspect, sun, settings);
        let d = (out.cascades[0].view_proj - out2.cascades[0].view_proj)
            .to_cols_array()
            .iter()
            .fold(0.0f32, |a, v| a.max(v.abs()));
        assert!(d < 0.05, "tiny motion shifts the light matrix only slightly: {d}");
        // 4 views from default_views all produce finite cascades with their own aspect.
        for v in default_views((1280, 720)) {
            let (w, h) = v.render_size((1280, 720));
            let casc = compute_shadow_cascades(
                &v.camera,
                w as f32 / h as f32,
                sun,
                ShadowSettings {
                    enabled: true,
                    cascades: 3,
                    ..ShadowSettings::default()
                },
            );
            assert_eq!(casc.count, 3);
            assert!(casc.cascades.iter().all(|c| c.view_proj.is_finite()));
        }
    }

    #[test]
    fn shadow_uniform_pack_layout() {
        let camera = test_camera();
        let sun = Vec3::new(0.45, 0.85, 0.35).normalize();
        let settings = ShadowSettings {
            enabled: true,
            resolution: 2048,
            cascades: 2,
            max_distance: 90.0,
            depth_bias: 0.002,
            normal_bias: 0.05,
            pcf_radius: 2,
            strength: 0.75,
            ..ShadowSettings::default()
        }
        .sanitized();
        let casc = compute_shadow_cascades(&camera, 16.0 / 9.0, sun, settings);
        let u = pack_shadow_uniform(&casc, &settings);
        assert_eq!(u.len(), SHADOW_UNIFORM_BYTES as usize / 4);
        assert_eq!(&u[0..16], &casc.cascades[0].view_proj.to_cols_array());
        assert_eq!(&u[16..32], &casc.cascades[1].view_proj.to_cols_array());
        let last = casc.cascades[1].split_far;
        assert_eq!(&u[64..68], &[casc.cascades[0].split_far, last, last, last]);
        assert_eq!(&u[68..72], &[1.0, 0.002, 0.05, 0.75]);
        assert_eq!(&u[72..76], &[2.0, 2048.0, 2.0, 0.0]);
        // Disabled settings clear only the enabled flag.
        let off = pack_shadow_uniform(&casc, &ShadowSettings { enabled: false, ..settings });
        assert_eq!(off[68], 0.0);
    }

    #[test]
    fn shadow_cascades_keep_texel_scale_under_camera_motion() {
        // Stable CSM: the light-space texel size must not change when the
        // camera rotates or translates (otherwise shadow edges shimmer or
        // slide every frame while running).
        let camera = test_camera();
        let aspect = 1280.0 / 720.0;
        let sun = Vec3::new(0.45, 0.85, 0.35).normalize();
        let settings = ShadowSettings {
            enabled: true,
            resolution: 2048,
            cascades: 2,
            max_distance: 120.0,
            ..ShadowSettings::default()
        }
        .sanitized();
        let base = compute_shadow_cascades(&camera, aspect, sun, settings);
        // World-space step of 1 m -> NDC delta per cascade (ortho, w = 1).
        let scale = |m: Mat4| -> (f32, f32, f32) {
            let p0 = m.transform_point3(Vec3::ZERO);
            let px = m.transform_point3(Vec3::X);
            let py = m.transform_point3(Vec3::Y);
            (px.x - p0.x, px.y - p0.y, py.x - p0.x)
        };
        let base_scale: Vec<_> = (0..2)
            .map(|i| scale(base.cascades[i].view_proj))
            .collect();
        // Camera translates by several metres and rotates a fraction of a degree.
        let mut poses = Vec::new();
        let mut moved = camera;
        moved.position += Vec3::new(3.7, 0.2, -1.1);
        moved.target += Vec3::new(3.7, 0.3, -1.0);
        poses.push(moved);
        let d = camera.target - camera.position;
        let mut yawed = camera;
        let (s, c) = (1.5f32.to_radians().sin(), 1.5f32.to_radians().cos());
        yawed.target = yawed.position + Vec3::new(d.x * c - d.z * s, d.y, d.x * s + d.z * c);
        poses.push(yawed);
        let mut pitched = camera;
        pitched.target = pitched.position + Vec3::new(d.x, d.y + d.length() * 0.02, d.z);
        poses.push(pitched);
        for pose in poses {
            let out = compute_shadow_cascades(&pose, aspect, sun, settings);
            for i in 0..2 {
                let m = out.cascades[i].view_proj;
                assert!(m.is_finite());
                let sc = scale(m);
                let b = base_scale[i];
                assert!(
                    (sc.0 - b.0).abs() < 1e-4
                        && (sc.1 - b.1).abs() < 1e-4
                        && (sc.2 - b.2).abs() < 1e-4,
                    "cascade {i}: texel scale changed with camera motion: {sc:?} vs {b:?}"
                );
                // The slice corners still stay inside the cascade clip box.
                let corners = frustum_slice_corners(
                    &pose,
                    aspect,
                    out.cascades[i].split_near,
                    out.cascades[i].split_far,
                );
                for p in corners {
                    let clip = m * p.extend(1.0);
                    assert!(clip.w > 0.0);
                    let ndc = clip.truncate() / clip.w;
                    assert!(
                        ndc.x.abs() <= 1.0 + 1e-3 && ndc.y.abs() <= 1.0 + 1e-3,
                        "cascade {i} corner outside clip: {ndc:?}"
                    );
                    assert!(
                        ndc.z >= -1e-3 && ndc.z <= 1.0 + 1e-3,
                        "cascade {i} corner depth outside 0..1: {}",
                        ndc.z
                    );
                }
            }
        }
    }

    #[test]
    fn tall_casters_above_the_slice_stay_inside_the_cascade_depth_range() {
        // Foliage trees / poles / buildings stand up to ~100 m above the
        // receiver slice toward the sun; the light-space depth range must
        // include them, otherwise their upper geometry is clipped and the
        // shadow loses parts (or the whole caster) as the cascade moves.
        let camera = test_camera();
        let aspect = 1280.0 / 720.0;
        let sun = Vec3::new(0.45, 0.85, 0.35).normalize();
        let settings = ShadowSettings {
            enabled: true,
            resolution: 2048,
            cascades: 2,
            max_distance: 120.0,
            ..ShadowSettings::default()
        }
        .sanitized();
        let out = compute_shadow_cascades(&camera, aspect, sun, settings);
        for i in 0..out.count as usize {
            let m = out.cascades[i].view_proj;
            let c = &out.cascades[i];
            let mid = (c.split_near + c.split_far) * 0.5;
            let forward = (camera.target - camera.position).normalize();
            let receiver = camera.position + forward * mid;
            for height in [5.0f32, 20.0, 60.0, SHADOW_CASTER_DEPTH_MARGIN_M - 1.0] {
                let caster = receiver + sun * height;
                let clip = m * caster.extend(1.0);
                assert!(clip.w > 0.0);
                let ndc = clip.truncate() / clip.w;
                assert!(
                    ndc.z >= -1e-3 && ndc.z <= 1.0 + 1e-3,
                    "cascade {i}: caster {height} m toward the sun falls outside the depth range (z {}): it would be clipped from the shadow map",
                    ndc.z
                );
                assert!(
                    ndc.x.abs() <= 1.0 + 1e-3 && ndc.y.abs() <= 1.0 + 1e-3,
                    "cascade {i}: caster {height} m toward the sun falls outside the light box x/y"
                );
            }
        }
    }
}
