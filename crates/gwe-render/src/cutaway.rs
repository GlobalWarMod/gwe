//! Cutaway occlusion (plan 39): world-space "cut" spheres hide the geometry a
//! ray from a selected entity hits (a roof / ceiling above a marker).
//!
//! * [`CutawaySettings`] — enabled switch, mode, dither alpha, radius, ray flags
//!   and budgets (`Default` = disabled, a zero-cost no-op frame).
//! * [`CutPoint`] — one cut sphere (`center`, `radius`) uploaded via
//!   [`crate::Renderer::set_cutaway_points`].
//! * [`CutawayUniform`] — fixed 544-byte uniform (`shaders/gwe/cutaway.wgsl`,
//!   group 1 binding 8): `params = { count, default_radius, mode, alpha }`,
//!   `height = { max_height, wall_mask_low16, wall_mask_high16, plane_distance_squared }`,
//!   `points[32] = { center.xyz, radius }`.
//! * [`cutout_fade`] / [`cutout_should_discard`] — CPU reference of the WGSL
//!   cutout: `1 - smoothstep(0.65 r, r, d)` per sphere; `Hide` discards where
//!   `fade > 0`, `Dither` when the 4x4 Bayer threshold is `< fade * alpha`.
//!
//! With zero effective points the count is `0` and the shader returns without
//! discarding — frames stay bit-identical to the pre-cutaway path.
use glam::Vec3;
/// Maximum number of cut points in the uniform (plan §3.1/§3.3).
pub const CUTAWAY_MAX_POINTS: usize = 32;
/// Maximum number of ray-cast targets of one selection (plan §3.1).
pub const CUTAWAY_MAX_TARGETS: u32 = 8;
/// `CutawaySettings::max_points` upper bound (the uniform array size).
pub const CUTAWAY_MAX_POINTS_CAP: u32 = CUTAWAY_MAX_POINTS as u32;
/// `CutawaySettings::recast_ms` upper bound.
pub const CUTAWAY_MAX_RECAST_MS: u32 = 10_000;
/// Clamp range of a cut sphere radius in metres.
pub const CUTAWAY_MIN_RADIUS: f32 = 0.05;
/// Clamp range of a cut sphere radius in metres.
pub const CUTAWAY_MAX_RADIUS: f32 = 256.0;
/// Inner fraction of the cut sphere radius where the fade reaches `1`.
pub const CUTAWAY_FALLOFF_INNER: f32 = 0.65;
/// Maximum separation between a hit and the fragment plane, in metres.
/// The ray scheduler also limits layer merging and probe offsets to this depth.
pub const CUTAWAY_MAX_PLANE_DISTANCE: f32 = 0.30;
/// Ordered 4x4 Bayer matrix (row-major) used by the dither mode.
pub const CUTAWAY_BAYER4X4: [u32; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
/// Floats of [`CutawayUniform`]: 2 `vec4` + 32 `vec4` = 136.
pub const CUTAWAY_UNIFORM_FLOATS: usize = 8 + CUTAWAY_MAX_POINTS * 4;
/// Byte size of [`CutawayUniform`] (544 bytes, `vec4` aligned, ≤ 560 B plan).
pub const CUTAWAY_UNIFORM_BYTES: u64 = (CUTAWAY_UNIFORM_FLOATS * 4) as u64;
/// How cut fragments are hidden (plan §2.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CutawayMode {
    /// Screen-door transparency: `discard` when the Bayer threshold is below
    /// `fade * alpha` (a fraction `alpha` of the pixels inside a cut).
    #[default]
    Dither,
    /// `discard` every fragment inside the cut sphere.
    Hide,
}
impl CutawayMode {
    /// Code passed in `CutawayUniform::params.z` (`0` = dither, `1` = hide).
    pub fn code(self) -> f32 {
        match self { CutawayMode::Dither => 0.0, CutawayMode::Hide => 1.0 }
    }
    /// Short name (`dither` / `hide`).
    pub fn name(self) -> &'static str {
        match self { CutawayMode::Dither => "dither", CutawayMode::Hide => "hide" }
    }
    /// Parses `dither` / `hide` (case-insensitive).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            v if v.eq_ignore_ascii_case("dither") || v.eq_ignore_ascii_case("d") => Some(CutawayMode::Dither),
            v if v.eq_ignore_ascii_case("hide") || v.eq_ignore_ascii_case("h") => Some(CutawayMode::Hide),
            _ => None,
        }
    }
}
/// Which rays the app casts from a selected target (plan §2.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CutawayCasts {
    /// Straight up only (RTS top-down camera).
    Up,
    /// Towards the camera only (angled third-person view).
    Camera,
    /// Both (default).
    #[default]
    Both,
}
impl CutawayCasts {
    /// `true` when the vertical ("roof above the target") ray is cast.
    pub fn uses_up(self) -> bool {
        matches!(self, CutawayCasts::Up | CutawayCasts::Both)
    }
    /// `true` when the camera-directed occlusion rays are cast.
    pub fn uses_camera(self) -> bool {
        matches!(self, CutawayCasts::Camera | CutawayCasts::Both)
    }
    /// Short name (`up` / `camera` / `both`).
    pub fn name(self) -> &'static str {
        match self { CutawayCasts::Up => "up", CutawayCasts::Camera => "camera", CutawayCasts::Both => "both" }
    }
    /// Parses `up` / `camera` / `both` (case-insensitive).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            v if v.eq_ignore_ascii_case("up") || v.eq_ignore_ascii_case("vertical") => Some(CutawayCasts::Up),
            v if v.eq_ignore_ascii_case("camera") || v.eq_ignore_ascii_case("cam") => Some(CutawayCasts::Camera),
            v if v.eq_ignore_ascii_case("both") || v.eq_ignore_ascii_case("all") => Some(CutawayCasts::Both),
            _ => None,
        }
    }
}
/// Renderer-side cutaway options (`Default` = disabled).
///
/// `casts`, `recast_ms`, `max_targets`, `max_points` and `max_height` are pure
/// data for the app scheduler (phase 2); the renderer uses `enabled`, `mode`,
/// `alpha`, `radius`, `max_points` and packs `max_height` into the reserved
/// uniform slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CutawaySettings {
    /// Master switch; `false` uploads count `0` (no shader work, identical frame).
    pub enabled: bool,
    /// Display mode (`Dither` by default).
    pub mode: CutawayMode,
    /// Dither share of discarded pixels inside a cut (`0..=1`, default `0.75`).
    pub alpha: f32,
    /// Default radius in metres (default `1.5`; used for points without one).
    pub radius: f32,
    /// Ray directions cast by the app (`Up` / `Camera` / `Both`).
    pub casts: CutawayCasts,
    /// Ray-cast recast interval in milliseconds (default `50`).
    pub recast_ms: u32,
    /// Maximum number of selected targets (default `8`).
    pub max_targets: u32,
    /// Maximum number of cut points uploaded (default / cap `32`).
    pub max_points: u32,
    /// Vertical ray length in metres (default `60`; reserved in the shader).
    pub max_height: f32,
    /// Two extra shoulder rays per target and local inclined support protection.
    pub extra_probes: bool,
    /// Suppress level shadow casters inside a fully hidden cut.
    pub cut_shadows: bool,
}
impl Default for CutawaySettings {
    fn default() -> Self {
        Self {
            enabled: false, mode: CutawayMode::Dither, alpha: 0.75, radius: 1.5,
            casts: CutawayCasts::Both, recast_ms: 50, max_targets: CUTAWAY_MAX_TARGETS,
            max_points: CUTAWAY_MAX_POINTS_CAP, max_height: 60.0,
            extra_probes: false, cut_shadows: false,
        }
    }
}
impl CutawaySettings {
    /// Clamps every field into its valid range and replaces non-finite values
    /// with the defaults (never panics; safe for values coming from cvars).
    pub fn sanitized(self) -> Self {
        let d = CutawaySettings::default();
        let alpha = if self.alpha.is_finite() { self.alpha.clamp(0.0, 1.0) } else { d.alpha };
        let radius = if self.radius.is_finite() && self.radius > 0.0 {
            self.radius.clamp(CUTAWAY_MIN_RADIUS, CUTAWAY_MAX_RADIUS)
        } else {
            d.radius
        };
        let max_height = if self.max_height.is_finite() && self.max_height > 0.0 {
            self.max_height.clamp(0.1, 1000.0)
        } else {
            d.max_height
        };
        Self {
            enabled: self.enabled, mode: self.mode, alpha, radius, casts: self.casts,
            recast_ms: self.recast_ms.min(CUTAWAY_MAX_RECAST_MS),
            max_targets: self.max_targets.min(CUTAWAY_MAX_TARGETS),
            max_points: self.max_points.min(CUTAWAY_MAX_POINTS_CAP), max_height,
            extra_probes: self.extra_probes, cut_shadows: self.cut_shadows,
        }
    }
    /// `true` when cuts can be applied (enabled and at least one point slot).
    pub fn active(&self) -> bool {
        self.enabled && self.max_points > 0
    }
}
/// Reuse the color-pass mask in world-only cascade variants. The scope and
/// other independent views keep their ordinary shadow pipelines.
pub(crate) fn shadow_shader() -> Result<String, String> {
    let snippet = crate::shader_files::try_load_shader("cutaway.wgsl", false, &[])?;
    let snippet = snippet.replace("@group(1) @binding(8)", "@group(0) @binding(1)");
    Ok(snippet + r#"
struct ShadowPass {
    light_view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
}
@group(0) @binding(0) var<uniform> shadow_pass: ShadowPass;

struct WorldOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
}

@vertex
fn vs_main(
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
) -> WorldOut {
    let world = shadow_pass.model * vec4<f32>(position, 1.0);
    return WorldOut(shadow_pass.light_view_proj * world, world.xyz, normal);
}

@fragment
fn fs_main(in: WorldOut) {
    if (cutaway_discard(in.world_pos, in.clip.xy, in.normal, 0.0)) {
        discard;
    }
}

"#)
}

/// One world-space cut sphere: the point a ray hit plus the cut radius.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CutPoint {
    /// World-space centre of the cut sphere (the ray hit point).
    pub center: Vec3,
    /// Radius in metres (`<= 0` / non-finite falls back to
    /// [`CutawaySettings::radius`]).
    pub radius: f32,
    /// Narrow the cut around the standing silhouette on steep surfaces.
    pub wall: bool,
}
impl CutPoint {
    /// New cut point at `center` with `radius` metres.
    pub fn new(center: Vec3, radius: f32) -> Self {
        Self { center, radius, wall: false }
    }

    pub fn with_wall(mut self, wall: bool) -> Self {
        self.wall = wall;
        self
    }
}
/// Fixed-layout uniform uploaded to `CutawayUniform` in `cutaway.wgsl`
/// (544 bytes, `vec4` aligned; see the module docs).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CutawayUniform {
    /// `{ count, default_radius, mode, alpha }`.
    pub params: [f32; 4],
    /// `{ max_height, wall_mask_low16, wall_mask_high16, plane_distance_squared }`.
    pub height: [f32; 4],
    /// `32 × { center.xyz, radius }`.
    pub points: [[f32; 4]; CUTAWAY_MAX_POINTS],
}
const _: () = assert!(
    std::mem::size_of::<CutawayUniform>() == CUTAWAY_UNIFORM_BYTES as usize,
    "CutawayUniform must stay 544 bytes"
);
impl Default for CutawayUniform {
    fn default() -> Self {
        Self { params: [0.0; 4], height: [0.0; 4], points: [[0.0; 4]; CUTAWAY_MAX_POINTS] }
    }
}
impl CutawayUniform {
    /// Packs the settings and cut points into the uniform.
    ///
    /// Disabled settings (or `max_points == 0`) give `count = 0`. Points with
    /// non-finite centres are skipped; a non-positive / non-finite radius falls
    /// back to the sanitized default radius. At most `min(max_points, 32)`
    /// points are packed.
    pub fn pack(points: &[CutPoint], settings: &CutawaySettings) -> Self {
        let s = settings.sanitized();
        let mut out = CutawayUniform::default();
        out.params = [0.0, s.radius, s.mode.code(), s.alpha];
        out.height[0] = s.max_height;
        out.height[3] = CUTAWAY_MAX_PLANE_DISTANCE * CUTAWAY_MAX_PLANE_DISTANCE;
        let cap = if s.enabled { (s.max_points as usize).min(CUTAWAY_MAX_POINTS) } else { 0 };
        let mut n = 0usize;
        for p in points {
            if n >= cap {
                break;
            }
            if !p.center.is_finite() {
                continue;
            }
            let r = effective_radius(p.radius, s.radius);
            if p.wall {
                out.height[1 + n / 16] += (1u32 << (n % 16)) as f32;
            }
            out.points[n] = [p.center.x, p.center.y, p.center.z, r];
            n += 1;
        }
        out.params[0] = n as f32;
        out
    }
    /// `params` / `height` / `points` as one flat float array (upload order,
    /// [`CUTAWAY_UNIFORM_FLOATS`] = 136 floats).
    pub fn to_floats(&self) -> [f32; CUTAWAY_UNIFORM_FLOATS] {
        let mut out = [0.0f32; CUTAWAY_UNIFORM_FLOATS];
        out[0..4].copy_from_slice(&self.params);
        out[4..8].copy_from_slice(&self.height);
        for (i, p) in self.points.iter().enumerate() {
            let o = 8 + i * 4;
            out[o..o + 4].copy_from_slice(p);
        }
        out
    }
    /// Little-endian bytes of the uniform ([`CUTAWAY_UNIFORM_BYTES`] = 544).
    pub fn to_bytes(&self) -> [u8; CUTAWAY_UNIFORM_BYTES as usize] {
        let mut out = [0u8; CUTAWAY_UNIFORM_BYTES as usize];
        for (i, v) in self.to_floats().iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }
}
/// Packs the settings and cut points into the flat float array the renderer
/// uploads into the `CutawayUniform` buffer (`CUTAWAY_UNIFORM_BYTES` bytes).
pub fn pack_cutaway_uniform(
    points: &[CutPoint],
    settings: &CutawaySettings,
) -> [f32; CUTAWAY_UNIFORM_FLOATS] {
    CutawayUniform::pack(points, settings).to_floats()
}
/// Mirrors the zero-initialized GPU buffer. Empty cuts share the disabled
/// state regardless of slider values, including the first frame after reset.
pub(crate) fn update_uniform(
    uploaded: &mut [f32; CUTAWAY_UNIFORM_FLOATS],
    points: &[CutPoint],
    settings: &CutawaySettings,
    contacts: bool,
) -> bool {
    if uploaded[0] == 0.0 && (!settings.enabled || points.is_empty()) {
        return false;
    }
    let mut next = pack_cutaway_uniform(points, settings);
    // Each point already carries its resolved radius. Reserve zero in
    // params.y (normally a positive default radius) for physics contacts.
    // Keep the 544-byte layout and the manual sphere API unchanged.
    if contacts {
        next[1] = 0.0;
    }
    if next == *uploaded || (next[0] == 0.0 && uploaded[0] == 0.0) {
        return false;
    }
    *uploaded = next;
    true
}

/// Effective radius of one point: finite positive point radius clamped to the
/// valid range, otherwise the (sanitized) default radius.
fn effective_radius(point_radius: f32, default_radius: f32) -> f32 {
    if point_radius.is_finite() && point_radius > 0.0 {
        point_radius.clamp(CUTAWAY_MIN_RADIUS, CUTAWAY_MAX_RADIUS)
    } else {
        default_radius
    }
}
/// Ordered Bayer threshold of pixel `(x, y)` in `(0, 1)`, matching
/// `cutaway_bayer4x4` in `shaders/gwe/cutaway.wgsl`.
pub fn cutaway_bayer_threshold(x: u32, y: u32) -> f32 {
    let v = CUTAWAY_BAYER4X4[((y & 3) * 4 + (x & 3)) as usize];
    (v as f32 + 0.5) / 16.0
}
/// WGSL `smoothstep(edge0, edge1, x)`.
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
/// CPU reference of the shape and falloff, before material and surface
/// normal rejection in `cutaway.wgsl`. Maximum cut strength at
/// `world_pos` over the effective (sanitized, capped) cut points,
/// `1 - smoothstep(0.65 r, r, d)` inside a sphere and `0` outside every
/// sphere. Disabled settings / no points give `0`.
pub fn cutout_fade(world_pos: Vec3, points: &[CutPoint], settings: &CutawaySettings) -> f32 {
    let s = settings.sanitized();
    if !s.active() || points.is_empty() {
        return 0.0;
    }
    let cap = (s.max_points as usize).min(CUTAWAY_MAX_POINTS);
    let mut taken = 0usize;
    let mut fade = 0.0f32;
    for p in points {
        if taken >= cap {
            break;
        }
        if !p.center.is_finite() {
            continue;
        }
        taken += 1;
        let r = effective_radius(p.radius, s.radius).max(1e-4);
        let mut delta = world_pos - p.center;
        if p.wall {
            delta.x *= 2.0;
            delta.z *= 2.0;
        }
        let d = delta.length();
        if d < r {
            fade = fade.max(1.0 - smoothstep(r * CUTAWAY_FALLOFF_INNER, r, d));
        }
    }
    fade.clamp(0.0, 1.0)
}
/// CPU reference for an eligible surface: whether the fragment
/// at `world_pos` in pixel `(x, y)` is discarded. `Hide` discards whenever the
/// fade is positive; `Dither` discards when
/// `cutaway_bayer_threshold(x, y) < fade * alpha`.
pub fn cutout_should_discard(
    world_pos: Vec3,
    x: u32,
    y: u32,
    points: &[CutPoint],
    settings: &CutawaySettings,
) -> bool {
    let s = settings.sanitized();
    if !s.active() {
        return false;
    }
    let fade = cutout_fade(world_pos, points, &s);
    if fade <= 0.0 {
        return false;
    }
    match s.mode {
        CutawayMode::Hide => true,
        CutawayMode::Dither => cutaway_bayer_threshold(x, y) < fade * s.alpha.clamp(0.0, 1.0),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, MutexGuard};
    fn settings_hide(radius: f32) -> CutawaySettings {
        CutawaySettings { enabled: true, mode: CutawayMode::Hide, radius, ..Default::default() }
    }
    fn settings_dither(alpha: f32, radius: f32) -> CutawaySettings {
        CutawaySettings { enabled: true, mode: CutawayMode::Dither, alpha, radius, ..Default::default() }
    }
    fn point(x: f32, y: f32, z: f32, radius: f32) -> CutPoint {
        CutPoint::new(Vec3::new(x, y, z), radius)
    }
    // --- CPU math ---------------------------------------------------------
    #[test]
    fn upload_only_on_effective_changes() {
        let mut gpu = [0.0; CUTAWAY_UNIFORM_FLOATS];
        let mut settings = CutawaySettings::default();
        let points = [CutPoint::new(Vec3::ZERO, 1.0)];
        assert!(!update_uniform(&mut gpu, &points, &settings, false));
        settings.enabled = true;
        assert!(update_uniform(&mut gpu, &points, &settings, false));
        assert_eq!(gpu[0], 1.0);
        assert!(update_uniform(&mut gpu, &points, &settings, true));
        assert_eq!(gpu[1], 0.0);
        assert!(!update_uniform(&mut gpu, &points, &settings, true));
        assert!(update_uniform(&mut gpu, &points, &settings, false));
        assert_eq!(gpu[1], settings.radius);
        assert!(!update_uniform(&mut gpu, &points, &settings, false));
        settings.radius += 0.5;
        assert!(update_uniform(&mut gpu, &points, &settings, false));
        assert!(update_uniform(&mut gpu, &[], &settings, false));
        assert_eq!(gpu[0], 0.0);
        assert!(!update_uniform(&mut gpu, &[], &settings, false));
        assert!(update_uniform(&mut gpu, &points, &settings, false));
        settings.enabled = false;
        assert!(update_uniform(&mut gpu, &points, &settings, false));
        assert_eq!(gpu[0], 0.0);
        assert!(!update_uniform(&mut gpu, &points, &settings, false));
    }

    #[test]
    fn bayer_thresholds_match_the_table_and_wrap_every_4_pixels() {
        let table = [
            0u32, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5,
        ];
        for (i, v) in table.iter().enumerate() {
            let (x, y) = ((i % 4) as u32, (i / 4) as u32);
            let expect = (*v as f32 + 0.5) / 16.0;
            assert_eq!(cutaway_bayer_threshold(x, y), expect, "bayer({x},{y})");
            assert_eq!(cutaway_bayer_threshold(x + 4, y + 8), expect, "bayer tiles every 4 px");
        }
        let mut vals: Vec<f32> = (0..16).map(|i| cutaway_bayer_threshold(i % 4, i / 4)).collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        vals.dedup();
        assert_eq!(vals.len(), 16);
        assert!(vals[0] > 0.0 && *vals.last().unwrap() < 1.0);
    }
    #[test]
    fn fade_falloff_matches_the_wgsl_formula_values() {
        // r = 2 m: plateau ends at 0.65 * 2 = 1.3 m, zero at 2 m. The fades at
        // 1.5 / 1.7 / 1.9 m are exact fractions of 343 (t = 2/7, 4/7, 6/7).
        let pts = [point(0.0, 0.0, 0.0, 2.0)];
        let s = settings_dither(0.75, 1.5);
        let fade = |x: f32| cutout_fade(Vec3::new(x, 0.0, 0.0), &pts, &s);
        assert_eq!(fade(0.0), 1.0);
        assert_eq!(fade(1.0), 1.0);
        assert_eq!(fade(1.3), 1.0, "inner plateau ends at 0.65 r");
        for (d, expect) in [(1.5f32, 275.0 / 343.0), (1.7, 135.0 / 343.0), (1.9, 19.0 / 343.0)] {
            let f = fade(d);
            assert!((f - expect).abs() < 1e-5, "fade at d={d}: {f} vs {expect}");
        }
        assert_eq!(fade(2.0), 0.0, "zero at the sphere surface");
        assert_eq!(fade(3.0), 0.0, "zero outside the sphere");
        let f = cutout_fade(Vec3::new(-1.5, 0.0, 0.0), &pts, &s);
        assert!((f - 275.0 / 343.0).abs() < 1e-5, "falloff is radial: {f}");
    }
    #[test]
    fn multiple_points_take_the_maximum_fade() {
        let pts = [point(0.0, 0.0, 0.0, 2.0), point(1.5, 0.0, 0.0, 2.0)];
        let s = settings_dither(0.75, 1.5);
        assert_eq!(cutout_fade(Vec3::new(0.75, 0.0, 0.0), &pts, &s), 1.0);
        assert_eq!(cutout_fade(Vec3::new(1.55, 0.0, 0.0), &pts, &s), 1.0);
        let single = [pts[1]];
        let far = Vec3::new(2.5, 0.0, 0.0); // inside only the second sphere
        assert_eq!(cutout_fade(far, &pts, &s), cutout_fade(far, &single, &s));
    }
    #[test]
    fn hide_discards_inside_and_never_outside_the_radius() {
        let pts = [point(10.0, 5.0, -3.0, 1.5)];
        let s = settings_hide(1.5);
        assert!(cutout_should_discard(Vec3::new(10.0, 5.0, -3.0), 0, 0, &pts, &s));
        assert!(cutout_should_discard(Vec3::new(11.4, 5.0, -3.0), 3, 7, &pts, &s));
        assert!(!cutout_should_discard(Vec3::new(11.6, 5.0, -3.0), 0, 0, &pts, &s));
        assert!(!cutout_should_discard(Vec3::ZERO, 0, 0, &pts, &s));
    }
    #[test]
    fn dither_discards_exactly_the_alpha_fraction_of_a_4x4_tile() {
        let pts = [point(0.0, 0.0, 0.0, 10.0)];
        let at = Vec3::ZERO;
        for (alpha, expect) in [(0.0f32, 0usize), (0.25, 4), (0.5, 8), (0.75, 12), (1.0, 16)] {
            let s = settings_dither(alpha, 1.5);
            let cut = (0..4u32)
                .flat_map(|y| (0..4u32).map(move |x| (x, y)))
                .filter(|&(x, y)| cutout_should_discard(at, x, y, &pts, &s))
                .count();
            assert_eq!(cut, expect, "alpha {alpha} must discard {expect}/16 pixels");
        }
        let s = settings_dither(0.75, 1.5);
        for y in 0..8u32 {
            for x in 0..8u32 {
                assert_eq!(
                    cutout_should_discard(at, x, y, &pts, &s),
                    cutout_should_discard(at, x % 4, y % 4, &pts, &s),
                    "pattern is periodic"
                );
            }
        }
    }
    #[test]
    fn dither_fade_scales_the_discard_threshold_near_the_sphere_edge() {
        let pts = [point(0.0, 0.0, 0.0, 2.0)];
        let s = settings_dither(0.75, 1.5);
        let count = |pos: Vec3| -> usize {
            (0..4u32)
                .flat_map(|y| (0..4u32).map(move |x| (x, y)))
                .filter(|&(x, y)| cutout_should_discard(pos, x, y, &pts, &s))
                .count()
        };
        assert_eq!(count(Vec3::ZERO), 12, "fade 1 -> 12/16");
        // d = 1.5: fade = 0.8017, fade * 0.75 = 0.6013 -> v = 0..9 -> 10/16.
        assert_eq!(count(Vec3::new(1.5, 0.0, 0.0)), 10);
        // d = 1.7: fade = 0.3936, fade * 0.75 = 0.2952 -> v = 0..4 -> 5/16.
        assert_eq!(count(Vec3::new(1.7, 0.0, 0.0)), 5);
        assert_eq!(count(Vec3::new(2.1, 0.0, 0.0)), 0, "outside the sphere");
        let max = settings_dither(1.0, 1.5);
        assert!(!cutout_should_discard(Vec3::new(2.1, 0.0, 0.0), 0, 0, &pts, &max));
    }
    #[test]
    fn disabled_or_empty_settings_never_cut() {
        let pts = [point(0.0, 0.0, 0.0, 5.0)];
        let at = Vec3::ZERO;
        for enabled in [false, true] {
            for mode in [CutawayMode::Dither, CutawayMode::Hide] {
                let s = CutawaySettings { enabled, mode, ..Default::default() };
                assert_eq!(cutout_fade(at, &pts, &s) > 0.0, enabled);
                assert_eq!(cutout_should_discard(at, 0, 0, &pts, &s), enabled);
                assert_eq!(cutout_fade(at, &[], &s), 0.0);
                assert!(!cutout_should_discard(at, 0, 0, &[], &s));
            }
        }
        let s = CutawaySettings { enabled: true, max_points: 0, ..Default::default() };
        assert_eq!(cutout_fade(at, &pts, &s), 0.0);
        assert!(!cutout_should_discard(at, 0, 0, &pts, &s));
        assert_eq!(CutawayUniform::pack(&pts, &s).params[0], 0.0);
    }
    // --- uniform packing / sanitization ------------------------------------
    #[test]
    fn uniform_layout_size_and_offsets_are_fixed() {
        assert_eq!(CUTAWAY_UNIFORM_FLOATS, 136);
        assert_eq!(CUTAWAY_UNIFORM_BYTES, 544);
        assert_eq!(std::mem::size_of::<CutawayUniform>(), 544);
        assert_eq!(std::mem::offset_of!(CutawayUniform, params), 0);
        assert_eq!(std::mem::offset_of!(CutawayUniform, height), 16);
        assert_eq!(std::mem::offset_of!(CutawayUniform, points), 32);
        let u = CutawayUniform::pack(&[point(1.0, 2.0, 3.0, 4.0)], &settings_hide(1.5));
        let bytes = u.to_bytes();
        assert_eq!(bytes.len(), 544);
        let f = |i: usize| f32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(f(0), 1.0, "count");
        assert_eq!(f(1), 1.5, "default radius");
        assert_eq!(f(2), 1.0, "hide code");
        assert_eq!(f(3), 0.75, "alpha");
        assert_eq!(f(4), 60.0, "max_height in height.x");
        assert_eq!(f(7), CUTAWAY_MAX_PLANE_DISTANCE.powi(2));
        assert_eq!(&[f(8), f(9), f(10), f(11)], &[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(&u.to_floats()[8..12], &[1.0, 2.0, 3.0, 4.0]);
        // Point i sits at byte 32 + 16 * i (vec4 aligned); the last ends at 544.
        assert_eq!(32 + 16 * CUTAWAY_MAX_POINTS, 544);
    }
    #[test]
    fn uniform_pack_caps_points_and_sanitizes_values() {
        let many: Vec<CutPoint> = (0..40).map(|i| point(i as f32, 0.0, 0.0, 1.0)).collect();
        let s = settings_hide(1.5);
        let u = CutawayUniform::pack(&many, &s);
        assert_eq!(u.params[0], 32.0);
        assert_eq!(u.points[31][0], 31.0);
        let s16 = CutawaySettings { max_points: 16, ..s };
        assert_eq!(CutawayUniform::pack(&many, &s16).params[0], 16.0);
        assert_eq!(pack_cutaway_uniform(&many, &s16)[0], 16.0);
        let mixed = [
            point(f32::NAN, 0.0, 0.0, 1.0),
            point(1.0, 2.0, 3.0, 0.0),
            point(f32::INFINITY, 0.0, 0.0, 1.0),
            point(4.0, 5.0, 6.0, f32::NAN),
        ];
        let u = CutawayUniform::pack(&mixed, &s);
        assert_eq!(u.params[0], 2.0, "non-finite centres are skipped");
        assert_eq!(u.points[0], [1.0, 2.0, 3.0, 1.5], "zero radius -> default");
        assert_eq!(u.points[1], [4.0, 5.0, 6.0, 1.5], "NaN radius -> default");
        assert_eq!(cutout_fade(Vec3::new(1.0, 2.0, 3.0), &mixed, &s), 1.0);
        let bad = CutawaySettings {
            enabled: true,
            alpha: f32::NAN,
            radius: f32::NEG_INFINITY,
            max_targets: 100,
            max_points: 999,
            recast_ms: 1_000_000,
            max_height: f32::NAN,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(bad.alpha, 0.75);
        assert_eq!(bad.radius, 1.5);
        assert_eq!(bad.max_targets, CUTAWAY_MAX_TARGETS);
        assert_eq!(bad.max_points, CUTAWAY_MAX_POINTS_CAP);
        assert_eq!(bad.recast_ms, CUTAWAY_MAX_RECAST_MS);
        assert_eq!(bad.max_height, 60.0);
        let clamped = CutawaySettings { alpha: 9.0, radius: 1e9, max_height: -5.0, ..Default::default() }
            .sanitized();
        assert_eq!(clamped.alpha, 1.0);
        assert_eq!(clamped.radius, CUTAWAY_MAX_RADIUS);
        assert_eq!(clamped.max_height, 60.0);
        let d = CutawaySettings::default();
        assert!(!d.enabled && !d.active());
        assert_eq!(d.mode, CutawayMode::Dither);
        assert_eq!(d.casts, CutawayCasts::Both);
    }
    #[test]
    fn mode_and_cast_names_parse_round_trip() {
        for m in [CutawayMode::Dither, CutawayMode::Hide] {
            assert_eq!(CutawayMode::parse(m.name()), Some(m));
        }
        assert_eq!(CutawayMode::parse(" nope "), None);
        for c in [CutawayCasts::Up, CutawayCasts::Camera, CutawayCasts::Both] {
            assert_eq!(CutawayCasts::parse(c.name()), Some(c));
        }
        assert_eq!(CutawayCasts::parse("nope"), None);
        assert!(CutawayCasts::Up.uses_up() && !CutawayCasts::Up.uses_camera());
        assert!(!CutawayCasts::Camera.uses_up() && CutawayCasts::Camera.uses_camera());
        assert!(CutawayCasts::Both.uses_up() && CutawayCasts::Both.uses_camera());
    }
    // --- WGSL validation --------------------------------------------------
    fn naga_validate(name: &str, src: &str) {
        let module = naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: WGSL validation error:\n{}", e.emit_to_string(src)));
    }
    #[test]
    fn world_shadow_cutaway_reuses_the_color_mask_and_validates() {
        let source = shadow_shader().unwrap();
        assert!(source.contains("@group(0) @binding(1) var<uniform> cutaway"));
        assert_eq!(source.matches("cutaway_discard(in.world_pos").count(), 1);
        naga_validate("world_shadow_cutaway", &source);
    }

    #[test]
    fn cutaway_snippet_is_canonical_and_world_shaders_validate() {
        let snippet = crate::shader_files::try_load_shader("cutaway.wgsl", false, &[])
            .expect("canonical shaders/gwe/cutaway.wgsl must exist");
        for needle in [
            "struct CutawayUniform {",
            "@group(1) @binding(8) var<uniform> cutaway: CutawayUniform;",
            "fn cutaway_bayer4x4(x: u32, y: u32) -> f32 {",
            "fn cutaway_fade(world_pos: vec3<f32>, normal: vec3<f32>) -> f32 {",
            "fn cutaway_discard(world_pos: vec3<f32>, frag_xy: vec2<f32>, normal: vec3<f32>, blend_code: f32) -> bool {",
            "if (cutaway.params.x < 0.5) {",
            "1.0 - smoothstep(r * CUTAWAY_FALLOFF_INNER, r, d)",
            "return threshold < fade * clamp(cutaway.params.w, 0.0, 1.0);",
        ] {
            assert!(snippet.contains(needle), "cutaway.wgsl missing {needle}");
        }
        for (name, src) in [
            ("world_legacy", crate::shaders::world_wgsl()),
            ("world_hdr", crate::shaders::world_wgsl_for(true)),
            ("world_gbuffer", crate::shaders::world_gbuffer_wgsl()),
        ] {
            for needle in [
                "@group(1) @binding(8) var<uniform> cutaway: CutawayUniform;",
                "if (obj.cam_pos.w > 0.5 && cutaway_discard(in.world_pos, in.clip.xy, in.normal, material.params.z)) {",
                "discard;",
            ] {
                assert!(src.contains(needle), "{name}: missing {needle}");
            }
            assert!(!src.contains("{{"), "{name}: unresolved template placeholder");
            naga_validate(name, &src);
        }
        // The CPU reference table is the WGSL Bayer table.
        for (i, v) in CUTAWAY_BAYER4X4.iter().enumerate() {
            let (x, y) = ((i % 4) as u32, (i / 4) as u32);
            assert_eq!(cutaway_bayer_threshold(x, y), (*v as f32 + 0.5) / 16.0);
        }
    }
    // --- GPU tests --------------------------------------------------------
    fn gpu_test_lock() -> MutexGuard<'static, ()> {
        crate::renderer::tests::gpu_test_lock()
    }
    fn test_device() -> Option<Arc<dyn gwe_rhi::Device>> {
        use gwe_rhi::{DeviceDesc, RhiInstance};
        let inst = gwe_rhi_wgpu::WgpuInstance::new().ok()?;
        let dev = inst.open_device(None, &DeviceDesc::default()).ok()?;
        Some(Arc::from(dev))
    }
    // 1280x720: the HDR composite insets the secondary views in fixed-pixel
    // corners (ScopeLens 280x280 top-right, RearView 256x144 bottom-left), so
    // the centre region is pure Primary.
    const W: u32 = 1280;
    const H: u32 = 720;
    fn render_bytes(r: &mut crate::Renderer, device: &Arc<dyn gwe_rhi::Device>, warm: u32) -> Vec<u8> {
        for _ in 0..warm {
            r.frame(None).expect("frame");
            device.poll(false);
        }
        device.poll(true);
        device.read_texture(r.primary_texture()).expect("read primary").data
    }
    fn pixel(data: &[u8], x: u32, y: u32) -> [u8; 3] {
        let i = ((y * W + x) * 4) as usize;
        [data[i], data[i + 1], data[i + 2]]
    }
    fn is_red(p: [u8; 3]) -> bool {
        p[0] >= 80 && p[0] as i32 > p[1] as i32 + 50 && p[0] as i32 > p[2] as i32 + 50
    }
    fn is_green(p: [u8; 3]) -> bool {
        p[1] >= 60 && p[1] as i32 > p[0] as i32 + 30 && p[1] as i32 > p[2] as i32 + 30
    }
    fn solid_texture(rgba: [u8; 4]) -> crate::world::WorldTexture {
        let mut data = Vec::with_capacity(16);
        for _ in 0..4 {
            data.extend_from_slice(&rgba);
        }
        crate::world::WorldTexture::rgba8(2, 2, data)
    }
    /// World-space quad in the YZ plane (perpendicular to the default Primary
    /// camera at `(7, 2.2, 0)` looking at `(0, 1, 0)`).
    fn yz_quad(center: Vec3, half_h: f32, half_w: f32) -> [[f32; 3]; 4] {
        [
            [center.x, center.y - half_h, center.z - half_w],
            [center.x, center.y - half_h, center.z + half_w],
            [center.x, center.y + half_h, center.z + half_w],
            [center.x, center.y + half_h, center.z - half_w],
        ]
    }
    /// Test scene of plan §5: a green "marker" quad 6 m from the Primary
    /// camera and a larger red "roof" quad 3 m from it on the same view ray.
    /// The marker is drawn first (texture 0) so the roof's depth test wins;
    /// cutting the roof away reveals the marker behind it.
    fn cutaway_test_world() -> (
        crate::world::WorldMesh,
        Vec<crate::world::WorldTexture>,
        Vec<crate::world::MaterialBatch>,
        CutPoint,
    ) {
        let cam = Vec3::new(7.0, 2.2, 0.0);
        let target = Vec3::new(0.0, 1.0, 0.0);
        let dir = (target - cam).normalize();
        let roof_center = cam + dir * 3.0;
        let marker_center = cam + dir * 6.0;
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        for quad in [yz_quad(marker_center, 1.2, 1.2), yz_quad(roof_center, 2.4, 2.4)] {
            let base = (vertices.len() / 10) as u32;
            let uv = [(0.0f32, 1.0f32), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)];
            for (i, p) in quad.iter().enumerate() {
                vertices.extend_from_slice(&[
                    p[0], p[1], p[2], uv[i].0, uv[i].1, 1.0, 0.0, 0.0, 0.0, 0.0,
                ]);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        let textures = vec![solid_texture([0, 255, 0, 255]), solid_texture([255, 0, 0, 255])];
        let batch = |start, texture| crate::world::MaterialBatch {
            index_start: start,
            index_count: 6,
            texture,
            ..Default::default()
        };
        let batches = vec![batch(0, 0), batch(6, 1)];
        let cut = CutPoint::new(roof_center, 1.5);
        (crate::world::WorldMesh { vertices, indices }, textures, batches, cut)
    }
    fn test_renderer(device: &Arc<dyn gwe_rhi::Device>, deferred: bool) -> crate::Renderer {
        let mut r = crate::Renderer::new(
            device.clone(),
            crate::RendererConfig { width: W, height: H, surface_format: None, hdr: true },
        )
        .expect("renderer");
        let (mesh, textures, batches, _) = cutaway_test_world();
        r.set_world_batches(&mesh, &textures, &batches).expect("upload world");
        if deferred {
            r.set_deferred(true).expect("deferred");
        }
        r
    }
    // Pure Primary pixels: centre (640, 360) and a roof border 340 px up
    // (1.64 m at the roof distance: outside the 1.5 m cut, inside the roof).
    const CX: u32 = W / 2;
    const CY: u32 = H / 2;
    const BORDER: (u32, u32) = (CX, CY - 340);
    #[test]
    fn wall_mask_covers_both_halves_and_keeps_shadow_casters() {
        let mut points = [CutPoint::new(Vec3::ZERO, 1.5); 32];
        for i in [0, 15, 16, 31] {
            points[i].wall = true;
        }
        let settings = CutawaySettings { max_points: 32, ..settings_hide(1.5) };
        let uniform = CutawayUniform::pack(&points, &settings);
        assert_eq!(&uniform.height[1..3], &[32769.0, 32769.0]);
        assert_eq!(cutout_fade(Vec3::X, &points[..1], &settings), 0.0);
        assert!(cutout_fade(Vec3::Y, &points[..1], &settings) > 0.9);
        assert!(!crate::shaders::SHADOW_WGSL.contains("cutaway"));
        assert!(!crate::shaders::shadow_alpha_wgsl().contains("cutaway"));
    }

    #[test]
    fn gpu_cutaway_handles_partial_groups_and_high_wall_bits() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        let mut r = test_renderer(&device, true);
        let (_, _, _, cut) = cutaway_test_world();
        r.set_cutaway_settings(CutawaySettings { max_points: 32, ..settings_hide(1.5) });
        let far = CutPoint::new(Vec3::splat(500.0), 1.5);
        // A 1 m horizontal offset lies inside the sphere but outside the
        // 0.75 m half-width of the wall cut. Only the last slot is nearby.
        let near = CutPoint::new(cut.center + Vec3::Z, 1.5);
        for last in [3, 4, 15, 16, 29, 30, 31] {
            let mut points = [far; 32];
            for wall in [false, true] {
                points[last] = near.with_wall(wall);
                r.set_cutaway_points(&points[..=last]);
                let center = pixel(&render_bytes(&mut r, &device, 2), CX, CY);
                assert!(if wall { is_red(center) } else { is_green(center) },
                    "last={last} wall={wall} center={center:?}");
            }
        }
    }

    #[test]
    fn slab_contacts_preserve_adjoining_walls_and_manual_spheres_stay_unrestricted() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            let (mut mesh, textures, batches, cut) = cutaway_test_world();
            r.set_cutaway_settings(CutawaySettings { max_points: 32, ..settings_hide(1.5) });
            // A ceiling ends at the red wall. Only a separate wall contact
            // may reveal the green marker. Mix classes across the high bits.
            let mut hits = [CutPoint::new(Vec3::splat(500.0), 1.5); 32];
            hits[0] = cut;
            hits[31].wall = true;
            let center = |r: &mut crate::Renderer| pixel(&render_bytes(r, &device, 2), CX, CY);
            r.set_cutaway_contacts(&hits);
            assert!(is_red(center(&mut r)));
            hits[31] = cut.with_wall(true);
            r.set_cutaway_contacts(&hits);
            assert!(is_green(center(&mut r)));
            r.set_cutaway_contacts(&[cut]);
            assert!(is_red(center(&mut r)));
            r.set_cutaway_points(&[cut]);
            assert!(is_green(center(&mut r)));
            r.set_cutaway_contacts(&[cut]);
            for normal in [Vec3::Y, -Vec3::Y, Vec3::new(0.6, 0.8, 0.0)] {
                for vertex in mesh.vertices.chunks_exact_mut(10).skip(4) {
                    vertex[5..8].copy_from_slice(&normal.to_array());
                }
                r.set_world_batches(&mesh, &textures, &batches).unwrap();
                assert!(is_green(center(&mut r)), "deferred={deferred}, normal={normal:?}");
            }
        }
    }

    #[test]
    fn gpu_cutaway_wall_preserves_floor_and_sloped_normals() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            let (mut mesh, textures, batches, cut) = cutaway_test_world();
            r.set_cutaway_settings(settings_hide(1.5));
            r.set_cutaway_points(&[cut.with_wall(true)]);
            for (normal, visible) in [(Vec3::X, true), (Vec3::Y, false),
                (Vec3::new(0.6, 0.8, 0.0), false), (Vec3::new(0.8, 0.6 - 0.01, 0.0), true)] {
                for vertex in mesh.vertices.chunks_exact_mut(10).skip(4) {
                    vertex[5..8].copy_from_slice(&normal.to_array());
                }
                r.set_world_batches(&mesh, &textures, &batches).unwrap();
                let img = render_bytes(&mut r, &device, 2);
                let centre = pixel(&img, CX, CY);
                assert!(if visible { is_green(centre) } else { is_red(centre) },
                    "deferred={deferred} normal={normal:?} centre={centre:?}");
            }
        }
    }

    #[test]
    fn gpu_cutaway_only_removes_confirmed_layers_at_oblique_angles() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            // Visibility, independent of the sun facing away from the flipped
            // middle panel. All three red walls have the same radiance.
            r.set_environment(crate::Environment {
                ambient: [0.8; 3],
                sun_intensity: 0.0,
                ..Default::default()
            });
            r.set_cutaway_settings(settings_hide(1.5));
            for slope in [-0.75, 0.75] {
                let (mut mesh, textures, mut batches, cut) = cutaway_test_world();
                // Three parallel red walls. The centre of each lies in the
                // neighbouring ellipsoid but 0.4 m off its plane. Reversing
                // the middle normal must not change the depth test.
                let quad = mesh.vertices.split_off(40);
                mesh.indices.truncate(6);
                batches[1].index_count = 18;
                let mut points = Vec::new();
                for dx in [-0.5, 0.5, 0.0] {
                    let center = cut.center + Vec3::X * dx;
                    points.push(CutPoint::new(center, 1.5).with_wall(true));
                    let base = (mesh.vertices.len() / 10) as u32;
                    let sign = if dx == 0.0 { -1.0 } else { 1.0 };
                    for vertex in quad.chunks_exact(10) {
                        let mut v = vertex.to_vec();
                        v[0] = center.x + slope * v[2];
                        v[5..8].copy_from_slice(&[sign, 0.0, -slope * sign]);
                        mesh.vertices.extend(v);
                    }
                    mesh.indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
                }
                r.set_world_batches(&mesh, &textures, &batches).unwrap();
                for count in 0..=3 {
                    r.set_cutaway_points(&points[..count]);
                    let center = pixel(&render_bytes(&mut r, &device, 2), CX, CY);
                    assert!(if count == 3 { is_green(center) } else { is_red(center) },
                        "deferred={deferred}, slope={slope}, count={count}, center={center:?}");
                }
            }
        }
    }

    #[test]
    fn gpu_cutaway_preserves_alpha_tested_and_blended_batches() {
        use crate::world::WorldBlendMode;
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            let (mesh, textures, mut batches, cut) = cutaway_test_world();
            r.set_cutaway_settings(settings_hide(1.5));
            for blend in [WorldBlendMode::AlphaTest, WorldBlendMode::AlphaBlend] {
                batches[1].blend = blend;
                r.set_world_batches(&mesh, &textures, &batches).unwrap();
                r.set_cutaway_points(&[]);
                let baseline = pixel(&render_bytes(&mut r, &device, 2), CX, CY);
                assert!(is_red(baseline), "deferred={deferred}, blend={blend:?}, {baseline:?}");
                r.set_cutaway_points(&[cut]);
                let center = pixel(&render_bytes(&mut r, &device, 2), CX, CY);
                assert_eq!(center, baseline, "deferred={deferred}, blend={blend:?}");
            }
        }
    }

    #[test]
    fn gpu_cutaway_hide_reveals_marker_and_disabled_is_bit_identical() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            let (_, _, _, cut) = cutaway_test_world();
            // All three cameras see the same obstruction. Only Primary
            // should see through it, including on the rear view's next tick.
            let camera = r.views()[0].camera.clone();
            for view in &mut r.views_mut()[1..] {
                view.camera = camera.clone();
            }
            let baseline = render_bytes(&mut r, &device, 2);
            let centre = pixel(&baseline, CX, CY);
            assert!(is_red(centre), "deferred={deferred}: baseline centre must be the red roof, got {centre:?}");
            let border = pixel(&baseline, BORDER.0, BORDER.1);
            assert!(is_red(border), "deferred={deferred}: roof border must be red, got {border:?}");
            // Enabled + Hide: the roof is discarded at the cut, the marker shows.
            r.set_cutaway_settings(CutawaySettings { enabled: true, mode: CutawayMode::Hide, radius: 1.5, ..Default::default() });
            r.set_cutaway_points(&[cut]);
            let hidden = render_bytes(&mut r, &device, 2);
            for (x, y) in [(W - 168, 168), (156, H - 100)] {
                assert!(is_red(pixel(&baseline, x, y)), "missing roof at inset {x},{y}");
                assert_eq!(pixel(&hidden, x, y), pixel(&baseline, x, y),
                    "deferred={deferred}: Primary cut leaked into inset {x},{y}");
            }
            let centre = pixel(&hidden, CX, CY);
            assert!(is_green(centre), "deferred={deferred}: hide must reveal the marker, got {centre:?}");
            assert_eq!(
                pixel(&hidden, BORDER.0, BORDER.1),
                border,
                "deferred={deferred}: hide must stay local to the cut radius"
            );
            // A cut point in empty space changes nothing.
            r.set_cutaway_points(&[CutPoint::new(Vec3::new(-500.0, 50.0, 0.0), 1.5)]);
            assert_eq!(
                render_bytes(&mut r, &device, 2),
                baseline,
                "deferred={deferred}: a cut point away from geometry is a no-op"
            );
            // Enabled but zero points: identical to the baseline.
            r.set_cutaway_points(&[]);
            assert_eq!(render_bytes(&mut r, &device, 2), baseline, "no points is a no-op");
            // Disabled settings with leftover points: identical to the baseline.
            r.set_cutaway_points(&[cut]);
            r.set_cutaway_settings(CutawaySettings::default());
            assert_eq!(render_bytes(&mut r, &device, 2), baseline, "deferred={deferred}: disabled must be identical");
            r.set_cutaway_points(&[]);
            assert_eq!(render_bytes(&mut r, &device, 2), baseline);
        }
    }
    #[test]
    fn gpu_cutaway_dither_removes_alpha_fraction_in_forward_and_deferred() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        for deferred in [false, true] {
            let mut r = test_renderer(&device, deferred);
            let (_, _, _, cut) = cutaway_test_world();
            let baseline = render_bytes(&mut r, &device, 2);
            assert!(is_red(pixel(&baseline, CX, CY)));
            // 33x33 window around the centre: inside the fade = 1 plateau
            // (0.65 * 1.5 m = 0.975 m ~= 211 px at the roof distance) and
            // inside the marker behind the roof.
            let half = 16u32;
            let total = ((2 * half + 1) * (2 * half + 1)) as usize;
            for (alpha, lo, hi) in [(0.75f32, 0.69f32, 0.81f32), (0.5, 0.43, 0.57)] {
                r.set_cutaway_settings(settings_dither(alpha, 1.5));
                r.set_cutaway_points(&[cut]);
                let img = render_bytes(&mut r, &device, 2);
                let (mut green, mut red) = (0usize, 0usize);
                for y in (CY - half)..=(CY + half) {
                    for x in (CX - half)..=(CX + half) {
                        let p = pixel(&img, x, y);
                        if is_green(p) {
                            green += 1;
                        } else if is_red(p) {
                            red += 1;
                        } else {
                            panic!("deferred={deferred} alpha={alpha}: unexpected pixel ({x},{y}) {p:?}");
                        }
                    }
                }
                assert_eq!(green + red, total, "every window pixel is roof or marker");
                let frac = green as f32 / total as f32;
                assert!(frac >= lo && frac <= hi, "deferred={deferred} alpha={alpha}: share {frac:.3} not in {lo}..{hi}");
            }
            r.set_cutaway_settings(CutawaySettings::default());
            r.set_cutaway_points(&[]);
            assert_eq!(render_bytes(&mut r, &device, 2), baseline, "deferred={deferred}: reset restores baseline");
        }
    }
    #[test]
    fn gpu_cutaway_alpha_zero_dither_is_a_bit_identical_noop() {
        let _gpu = gpu_test_lock();
        let Some(device) = test_device() else { return; };
        let mut r = test_renderer(&device, false);
        let (_, _, _, cut) = cutaway_test_world();
        let baseline = render_bytes(&mut r, &device, 2);
        r.set_cutaway_settings(settings_dither(0.0, 1.5));
        r.set_cutaway_points(&[cut]);
        assert_eq!(render_bytes(&mut r, &device, 2), baseline, "alpha 0 discards nothing");
    }
}
