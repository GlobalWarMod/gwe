//! Laser dot glow core (plan 48 §4.1, owner clarification 2026-12-26): one
//! additive emissive camera-facing billboard at the laser world hit point.
//!
//! No dynamic light, no second shadow / lighting pass: the dot is a single
//! additive quad built on the CPU (radial profile evaluated in
//! `bullet_fx.wgsl`, kind `3`) and drawn through the existing
//! `bullet_fx_pipeline` in Primary and active gameplay optics. `None` (the default)
//! builds nothing, writes no uniform / vertex data and records no draw call —
//! the frame stays bit-identical to one without the feature.
//!
//! Vertex layout is the shared bullet FX one (11 floats / 44 B, matches
//! `bullet_fx.wgsl`): `pos.xyz` (world), `uv.xy` (`-1..1` on both axes, radial
//! profile coordinates), `color.rgba` (`rgb` tint, `a` = intensity),
//! `misc.xy` (`x` kind `3`, `y` unused `0`).
//!
//! **Size.** `radius_m` is the world-space radius of the halo billboard
//! (half extent, so the full quad is `2 * radius_m` metres across). The
//! projected on-screen diameter is clamped to `[min_px, max_px]` pixels for the
//! view's target height and vertical FOV:
//!
//! ```text
//! px_per_m  = viewport_h_px / (2 * distance * tan(fov_y / 2))
//! px        = 2 * radius_m * px_per_m
//! half_m    = 0.5 * clamp(px, min_px, max_px) / px_per_m
//! ```
//!
//! so the dot never disappears in the distance (`min_px`) and never inflates
//! up close (`max_px`). Intensity is not attenuated by distance (the caller
//! scales `intensity` if it wants falloff); the HDR tone map turns the hot
//! core white.

use crate::bullet_fx::{
    billboard_axes, push_billboard, BULLET_FX_VERTEX_FLOATS, BULLET_FX_VERTEX_STRIDE,
};

/// Kind written to `misc.x` for the laser dot branch of `bullet_fx.wgsl`.
pub const LASER_DOT_KIND: f32 = 3.0;
/// Quads built for one active laser dot (one camera-facing billboard).
pub const LASER_DOT_QUADS: u32 = 1;
/// Vertices of one laser dot billboard (two triangles).
pub const LASER_DOT_VERTICES: usize = 4;
/// Floats per laser dot vertex (same layout as a bullet FX vertex).
pub const LASER_DOT_VERTEX_FLOATS: usize = BULLET_FX_VERTEX_FLOATS;
/// Size of the single laser dot vertex buffer in bytes (4 vertices × 44 B).
pub const LASER_DOT_VERTEX_BYTES: usize = LASER_DOT_VERTICES * BULLET_FX_VERTEX_STRIDE as usize;

/// Default laser tint (linear RGB, red laser).
pub const LASER_DOT_DEFAULT_COLOR: [f32; 3] = [1.0, 0.12, 0.08];
/// Default emissive intensity (HDR linear multiplier).
pub const LASER_DOT_DEFAULT_INTENSITY: f32 = 6.0;
/// Minimum intensity (`0` disables the dot).
pub const LASER_DOT_INTENSITY_MIN: f32 = 0.0;
/// Maximum intensity (sanitize clamp).
pub const LASER_DOT_INTENSITY_MAX: f32 = 16.0;
/// Default halo radius in metres.
pub const LASER_DOT_DEFAULT_RADIUS_M: f32 = 0.05;
/// Minimum halo radius in metres (sanitize clamp).
pub const LASER_DOT_RADIUS_MIN_M: f32 = 0.001;
/// Maximum halo radius in metres (sanitize clamp).
pub const LASER_DOT_RADIUS_MAX_M: f32 = 5.0;
/// Default minimum on-screen billboard diameter in pixels.
pub const LASER_DOT_DEFAULT_MIN_PX: f32 = 3.0;
/// Minimum of the `min_px` clamp.
pub const LASER_DOT_MIN_PX_MIN: f32 = 0.5;
/// Maximum of the `min_px` clamp.
pub const LASER_DOT_MIN_PX_MAX: f32 = 256.0;
/// Default maximum on-screen billboard diameter in pixels.
pub const LASER_DOT_DEFAULT_MAX_PX: f32 = 96.0;
/// Minimum of the `max_px` clamp.
pub const LASER_DOT_MAX_PX_MIN: f32 = 1.0;
/// Maximum of the `max_px` clamp.
pub const LASER_DOT_MAX_PX_MAX: f32 = 512.0;

/// Smallest accepted half-FOV tangent (guards degenerate / inverted FOV).
const TAN_HALF_MIN: f32 = 1e-4;

/// One laser dot glow: a camera-facing additive billboard at the world hit.
///
/// Pass it to [`crate::Renderer::set_laser_dot`] once per frame (or clear
/// with `None` / [`crate::Renderer::clear_laser_dot`]); the renderer
/// sanitizes every field (non-finite position -> cleared, non-finite scalars
/// -> defaults, ranges clamped) and never panics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaserDot {
    /// World-space hit point of the laser ray (metres); non-finite clears the dot.
    pub position: [f32; 3],
    /// Linear RGB tint (`0..=4` per channel; non-finite -> default).
    pub color: [f32; 3],
    /// Emissive intensity (`0..=16`; non-finite -> default, `0` -> no dot).
    pub intensity: f32,
    /// World-space radius of the halo billboard in metres (`0.001..=5`).
    pub radius_m: f32,
    /// Minimum on-screen billboard diameter in pixels (`0.5..=256`).
    pub min_px: f32,
    /// Maximum on-screen billboard diameter in pixels (`min_px..=512`).
    pub max_px: f32,
}

impl LaserDot {
    /// Laser dot at `position` with defaults: red tint, intensity 6,
    /// `radius_m` 0.05, `min_px` 3, `max_px` 96.
    pub fn new(position: [f32; 3]) -> Self {
        Self {
            position,
            color: LASER_DOT_DEFAULT_COLOR,
            intensity: LASER_DOT_DEFAULT_INTENSITY,
            radius_m: LASER_DOT_DEFAULT_RADIUS_M,
            min_px: LASER_DOT_DEFAULT_MIN_PX,
            max_px: LASER_DOT_DEFAULT_MAX_PX,
        }
    }

    /// Sanitizes every field; returns `None` when the dot cannot be drawn:
    /// non-finite `position` or `intensity <= 0`. Non-finite colour channels /
    /// scalars fall back to defaults; `max_px` is raised to `min_px` when it
    /// is smaller.
    pub fn sanitized(&self) -> Option<Self> {
        if !self.position.iter().all(|v| v.is_finite()) {
            return None;
        }
        let ch = |v: f32, d: f32| if v.is_finite() { v.clamp(0.0, 4.0) } else { d };
        let color = [
            ch(self.color[0], LASER_DOT_DEFAULT_COLOR[0]),
            ch(self.color[1], LASER_DOT_DEFAULT_COLOR[1]),
            ch(self.color[2], LASER_DOT_DEFAULT_COLOR[2]),
        ];
        let intensity = if self.intensity.is_finite() {
            self.intensity.clamp(LASER_DOT_INTENSITY_MIN, LASER_DOT_INTENSITY_MAX)
        } else {
            LASER_DOT_DEFAULT_INTENSITY
        };
        if intensity <= 0.0 {
            return None;
        }
        let radius_m = if self.radius_m.is_finite() {
            self.radius_m.clamp(LASER_DOT_RADIUS_MIN_M, LASER_DOT_RADIUS_MAX_M)
        } else {
            LASER_DOT_DEFAULT_RADIUS_M
        };
        let min_px = if self.min_px.is_finite() {
            self.min_px.clamp(LASER_DOT_MIN_PX_MIN, LASER_DOT_MIN_PX_MAX)
        } else {
            LASER_DOT_DEFAULT_MIN_PX
        };
        let max_px = if self.max_px.is_finite() {
            self.max_px.clamp(LASER_DOT_MAX_PX_MIN, LASER_DOT_MAX_PX_MAX)
        } else {
            LASER_DOT_DEFAULT_MAX_PX
        }
        .max(min_px);
        Some(Self {
            position: self.position,
            color,
            intensity,
            radius_m,
            min_px,
            max_px,
        })
    }
}

impl Default for LaserDot {
    fn default() -> Self {
        Self::new([0.0, 0.0, 0.0])
    }
}

/// Half-size (metres) of the camera-facing laser dot billboard at `distance`
/// metres from the camera: world radius `radius_m` clamped so the on-screen
/// diameter stays within `[min_px, max_px]` pixels for a viewport
/// `viewport_h_px` pixels tall and vertical FOV `fov_y_rad` radians.
/// Invalid / degenerate inputs return `0.0` (the caller skips the quad).
pub fn laser_dot_half_size(
    radius_m: f32,
    distance: f32,
    fov_y_rad: f32,
    viewport_h_px: f32,
    min_px: f32,
    max_px: f32,
) -> f32 {
    let vals = [radius_m, distance, fov_y_rad, viewport_h_px, min_px, max_px];
    if !vals.iter().all(|v| v.is_finite())
        || radius_m <= 0.0
        || distance <= 0.0
        || fov_y_rad <= 0.0
        || viewport_h_px <= 0.0
        || max_px <= 0.0
    {
        return 0.0;
    }
    let tan_half = (fov_y_rad * 0.5).tan();
    if !tan_half.is_finite() || tan_half <= TAN_HALF_MIN {
        return 0.0;
    }
    let px_per_m = viewport_h_px / (2.0 * distance * tan_half);
    if !px_per_m.is_finite() || px_per_m <= 0.0 {
        return 0.0;
    }
    let min_px = min_px.max(0.0);
    let max_px = max_px.max(min_px);
    let px = 2.0 * radius_m * px_per_m;
    let clamped_px = px.clamp(min_px, max_px);
    let half = 0.5 * clamped_px / px_per_m;
    if half.is_finite() && half > 0.0 {
        half
    } else {
        0.0
    }
}

/// Builds the single additive camera-facing billboard quad of the laser dot in
/// the shared bullet FX vertex layout (`bullet_fx.wgsl`, kind `3`). `out` is
/// cleared first and receives `4 * LASER_DOT_VERTEX_FLOATS` floats when the
/// dot is drawn. `cam_pos` is the view camera position, `fov_y_rad` its
/// vertical FOV and `viewport_h_px` the view target height in pixels.
/// Returns the quad count (`1` = draw, `0` = no draw / empty `out`).
/// Deterministic: same dot + camera + viewport -> identical vertices.
pub fn build_laser_dot_vertices(
    out: &mut Vec<f32>,
    dot: Option<LaserDot>,
    cam_pos: [f32; 3],
    fov_y_rad: f32,
    viewport_h_px: f32,
) -> u32 {
    out.clear();
    if !cam_pos.iter().all(|v| v.is_finite()) {
        return 0;
    }
    let Some(dot) = dot.and_then(|d| d.sanitized()) else {
        return 0;
    };
    let d = [
        dot.position[0] - cam_pos[0],
        dot.position[1] - cam_pos[1],
        dot.position[2] - cam_pos[2],
    ];
    let distance = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if !distance.is_finite() || distance <= 1e-4 {
        return 0;
    }
    let half = laser_dot_half_size(
        dot.radius_m,
        distance,
        fov_y_rad,
        viewport_h_px,
        dot.min_px,
        dot.max_px,
    );
    if !half.is_finite() || half <= 1e-6 {
        return 0;
    }
    let axes = billboard_axes(dot.position, cam_pos, 0.0);
    push_billboard(
        out,
        dot.position,
        axes,
        half,
        [dot.color[0], dot.color[1], dot.color[2], dot.intensity],
        [LASER_DOT_KIND, 0.0],
    );
    LASER_DOT_QUADS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_sanitize_clamp_without_panics() {
        let d = LaserDot::default();
        assert_eq!(d.position, [0.0, 0.0, 0.0]);
        assert_eq!(d.color, LASER_DOT_DEFAULT_COLOR);
        assert_eq!(d.intensity, LASER_DOT_DEFAULT_INTENSITY);
        assert_eq!(d.radius_m, LASER_DOT_DEFAULT_RADIUS_M);
        assert_eq!((d.min_px, d.max_px), (LASER_DOT_DEFAULT_MIN_PX, LASER_DOT_DEFAULT_MAX_PX));
        assert_eq!(d.sanitized(), Some(d));

        // Non-finite position rejects the dot.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut p = LaserDot::new([bad, 0.0, 0.0]);
            assert_eq!(p.sanitized(), None);
            p.position = [0.0, 0.0, bad];
            assert_eq!(p.sanitized(), None);
        }
        // Zero / negative intensity disables the dot; non-finite falls back.
        for off in [0.0, -1.0, -1e9] {
            let mut p = LaserDot::new([1.0, 2.0, 3.0]);
            p.intensity = off;
            assert_eq!(p.sanitized(), None, "intensity {off} must disable the dot");
        }
        let mut p = LaserDot::new([1.0, 2.0, 3.0]);
        p.intensity = f32::NAN;
        assert_eq!(p.sanitized().unwrap().intensity, LASER_DOT_DEFAULT_INTENSITY);

        // Out-of-range scalars and colour channels are clamped / defaulted.
        let raw = LaserDot {
            position: [1.0, 2.0, 3.0],
            color: [f32::NAN, -3.0, 99.0],
            intensity: 1.0e9,
            radius_m: -1.0,
            min_px: 0.0,
            max_px: 0.0,
        };
        let s = raw.sanitized().unwrap();
        assert_eq!(s.color, [LASER_DOT_DEFAULT_COLOR[0], 0.0, 4.0]);
        assert_eq!(s.intensity, LASER_DOT_INTENSITY_MAX);
        assert_eq!(s.radius_m, LASER_DOT_RADIUS_MIN_M);
        assert_eq!(s.min_px, LASER_DOT_MIN_PX_MIN);
        assert_eq!(s.max_px, LASER_DOT_MAX_PX_MIN, "max_px clamped to its minimum");

        let raw2 = LaserDot {
            position: [0.0, 0.0, 0.0],
            color: [0.5, f32::INFINITY, 0.25],
            intensity: 0.5,
            radius_m: 1.0e9,
            min_px: 1.0e9,
            max_px: 1.0e9,
        };
        let s2 = raw2.sanitized().unwrap();
        assert_eq!(s2.color, [0.5, LASER_DOT_DEFAULT_COLOR[1], 0.25]);
        assert_eq!(s2.radius_m, LASER_DOT_RADIUS_MAX_M);
        assert_eq!(s2.min_px, LASER_DOT_MIN_PX_MAX);
        assert_eq!(s2.max_px, LASER_DOT_MAX_PX_MAX.max(s2.min_px));
        // Non-finite radius / pixel clamps fall back to defaults.
        let raw3 = LaserDot {
            position: [0.0, 0.0, 0.0],
            color: LASER_DOT_DEFAULT_COLOR,
            intensity: 1.0,
            radius_m: f32::NAN,
            min_px: f32::INFINITY,
            max_px: f32::NAN,
        };
        let s3 = raw3.sanitized().unwrap();
        assert_eq!(s3.radius_m, LASER_DOT_DEFAULT_RADIUS_M);
        assert_eq!(s3.min_px, LASER_DOT_DEFAULT_MIN_PX);
        assert_eq!(s3.max_px, LASER_DOT_DEFAULT_MAX_PX);
    }

    #[test]
    fn half_size_clamps_pixels_and_keeps_world_radius_in_range() {
        let fov = 60.0f32.to_radians();
        let vh = 72.0f32;
        let dist = 10.0f32;
        let px_per_m = vh / (2.0 * dist * (fov * 0.5).tan());
        // Mid-range: radius 1.0 m -> 20 px diameter, inside [3, 96] -> exact.
        let half = laser_dot_half_size(1.0, dist, fov, vh, 3.0, 96.0);
        assert!((half - 1.0).abs() < 1e-5, "world radius kept, got {half}");
        // Far / tiny radius -> clamped up to min_px.
        let half_min = laser_dot_half_size(0.01, dist, fov, vh, 6.0, 96.0);
        let px = 2.0 * half_min * px_per_m;
        assert!((px - 6.0).abs() < 1e-3, "min_px clamp, got {px} px");
        // Huge radius / close -> clamped down to max_px.
        let half_max = laser_dot_half_size(5.0, 1.0, fov, vh, 3.0, 40.0);
        let px_per_m_close = vh / (2.0 * 1.0 * (fov * 0.5).tan());
        let px_max = 2.0 * half_max * px_per_m_close;
        assert!((px_max - 40.0).abs() < 1e-2, "max_px clamp, got {px_max} px");
        assert!(half_max < 5.0, "close dot must shrink below radius_m");
        // min_px > max_px is resolved to min_px.
        let half_eq = laser_dot_half_size(0.01, dist, fov, vh, 10.0, 2.0);
        let px_eq = 2.0 * half_eq * px_per_m;
        assert!((px_eq - 10.0).abs() < 1e-3, "max < min -> min wins, got {px_eq}");
        // Degenerate inputs return 0 (no quad).
        for (r, d, f, h, mn, mx) in [
            (0.0, dist, fov, vh, 3.0, 96.0),
            (-1.0, dist, fov, vh, 3.0, 96.0),
            (1.0, 0.0, fov, vh, 3.0, 96.0),
            (1.0, dist, 0.0, vh, 3.0, 96.0),
            (1.0, dist, fov, 0.0, 3.0, 96.0),
            (1.0, dist, fov, vh, 3.0, 0.0),
            (f32::NAN, dist, fov, vh, 3.0, 96.0),
            (1.0, f32::INFINITY, fov, vh, 3.0, 96.0),
            (1.0, dist, 1.0e-9, vh, 3.0, 96.0),
        ] {
            assert_eq!(
                laser_dot_half_size(r, d, f, h, mn, mx),
                0.0,
                "degenerate ({r}, {d}, {f}, {h}, {mn}, {mx}) must return 0"
            );
        }
    }

    #[test]
    fn build_vertices_is_one_finite_billboard_or_nothing() {
        let cam = [7.0f32, 2.2, 0.0];
        let fov = 60.0f32.to_radians();
        let mut out = vec![9.0f32; 8];
        // Off: clears the output and builds nothing.
        assert_eq!(build_laser_dot_vertices(&mut out, None, cam, fov, 72.0), 0);
        assert!(out.is_empty());

        let dot = LaserDot::new([2.8, 2.6, 0.0]);
        let q = build_laser_dot_vertices(&mut out, Some(dot), cam, fov, 72.0);
        assert_eq!(q, LASER_DOT_QUADS);
        assert_eq!(out.len(), LASER_DOT_VERTICES * LASER_DOT_VERTEX_FLOATS);
        assert_eq!(out.len() * 4, LASER_DOT_VERTEX_BYTES);
        assert!(out.iter().all(|v| v.is_finite()));
        let verts: Vec<&[f32]> = out.chunks_exact(LASER_DOT_VERTEX_FLOATS).collect();
        assert_eq!(verts.len(), 4);
        for v in &verts {
            assert_eq!(v[9], LASER_DOT_KIND, "kind 3");
            assert_eq!(v[10], 0.0, "unused misc.y");
            assert_eq!(&v[5..8], &dot.color[..], "tint from settings");
            assert_eq!(v[8], dot.intensity, "alpha carries the intensity");
        }
        // UV corners cover -1..1 on both axes.
        assert_eq!((verts[0][3], verts[0][4]), (-1.0, -1.0));
        assert_eq!((verts[1][3], verts[1][4]), (-1.0, 1.0));
        assert_eq!((verts[2][3], verts[2][4]), (1.0, -1.0));
        assert_eq!((verts[3][3], verts[3][4]), (1.0, 1.0));
        // Quad centre is the world hit; its plane faces the camera.
        let centre = [
            verts.iter().map(|v| v[0]).sum::<f32>() / 4.0,
            verts.iter().map(|v| v[1]).sum::<f32>() / 4.0,
            verts.iter().map(|v| v[2]).sum::<f32>() / 4.0,
        ];
        for (i, c) in centre.iter().enumerate() {
            assert!((c - dot.position[i]).abs() < 1e-5, "centre axis {i}");
        }
        let to_cam = glam::Vec3::from(cam) - glam::Vec3::from(dot.position);
        let to_cam = to_cam.normalize();
        for v in &verts {
            let off = glam::Vec3::new(v[0] - dot.position[0], v[1] - dot.position[1], v[2] - dot.position[2]);
            assert!(off.dot(to_cam).abs() < 1e-4, "billboard must face the camera");
        }
        // Deterministic rebuild.
        let mut again = Vec::new();
        assert_eq!(build_laser_dot_vertices(&mut again, Some(dot), cam, fov, 72.0), 1);
        assert_eq!(again, out);
        // Zero intensity / non-finite camera / dot at the camera -> no draw.
        let mut off = dot;
        off.intensity = 0.0;
        assert_eq!(build_laser_dot_vertices(&mut again, Some(off), cam, fov, 72.0), 0);
        assert!(again.is_empty());
        assert_eq!(
            build_laser_dot_vertices(&mut again, Some(dot), [f32::NAN, 0.0, 0.0], fov, 72.0),
            0
        );
        assert_eq!(
            build_laser_dot_vertices(&mut again, Some(LaserDot::new(cam)), cam, fov, 72.0),
            0
        );
        // Zero viewport height -> no draw.
        assert_eq!(build_laser_dot_vertices(&mut again, Some(dot), cam, fov, 0.0), 0);
    }

    #[test]
    fn pixel_clamp_changes_billboard_size() {
        let cam = [7.0f32, 2.2, 0.0];
        let fov = 60.0f32.to_radians();
        let mut out = Vec::new();
        let mut dot = LaserDot::new([2.8, 2.6, 0.0]);
        dot.radius_m = 0.001; // tiny world radius
        dot.min_px = 4.0;
        dot.max_px = 8.0;
        assert_eq!(build_laser_dot_vertices(&mut out, Some(dot), cam, fov, 72.0), 1);
        let span = |out: &[f32]| -> f32 {
            let xs: Vec<f32> = out.chunks_exact(LASER_DOT_VERTEX_FLOATS).map(|v| v[1]).collect();
            xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max)
                - xs.iter().cloned().fold(f32::INFINITY, f32::min)
        };
        let small = span(&out);
        dot.min_px = 20.0;
        dot.max_px = 20.0;
        assert_eq!(build_laser_dot_vertices(&mut out, Some(dot), cam, fov, 72.0), 1);
        let big = span(&out);
        assert!(big > small * 4.0, "min_px 4 -> 20 must enlarge the quad ({small} -> {big})");
    }
}
