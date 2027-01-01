//! Laser sight (ЛЦУ) integration for the HUD weapon viewmodel (plan 48 §4.1,
//! owner clarification 2026-12-26).
//!
//! The dot glow itself lives in the renderer (`gwe_render::laser_dot`,
//! [`gwe_render::Renderer::set_laser_dot`]): one additive camera-facing
//! billboard drawn through the existing bullet-FX pipeline in the **Primary**
//! view only, depth-tested without depth write. This module is the app-side
//! logic of §9.1 of `docs/viewmodel.md`:
//!
//! * **Position from the live `dot` bone.** The dot bone matrix of the
//!   *current pose* ([`ViewModelModel::bones`](super::model::ViewModelModel))
//!   goes through the applied HUD model transform of this frame
//!   ([`ViewModelApp::bone_world`](super::ViewModelApp::bone_world)) — in hip
//!   the bone follows the animation, in aim (`AimSlot::Laser`) the root offset
//!   puts it into the screen centre. No hidden duplicate model (`model_3`), no
//!   stored idle offset.
//! * **Ray through the screen projection.** `origin = camera position`,
//!   `dir = normalize(p_dot - camera_pos)`, `max_range = LaserConfig::range`:
//!   the hit point projects to the same pixel as the bone `dot`, while its
//!   depth is the real obstacle. The physics query excludes the player's own
//!   capsule ([`LaserWorld::exclude_character`]) so the ray never hits the
//!   shooter.
//! * **Hit bias.** The hit point is moved [`HIT_BIAS_M`] (6 mm) toward the
//!   camera to avoid z-fighting with the hit surface; the colour, radius,
//!   pixel clamps, brightness and distance attenuation come from the
//!   [`LaserConfig`] record (`gwe-items`).
//! * **Mesh of the dot.** A HUD model may carry geometry skinned to the `dot`
//!   bone; [`strip_bone_triangles`] removes those triangles once at load time
//!   (by dominant vertex weight, same rule as the body mask) so only the
//!   world-space glow is visible. Models without such geometry load unchanged.
//! * **Zero cost when off.** Without `--laser` no [`LaserState`] exists, no
//!   ray is cast and no `set_laser_dot` / `clear_laser_dot` call is made; the
//!   frame stays bit-identical to a build without the feature.
//!
//! Limits: one ray and one dot per frame (no beam ribbon, no dynamic light),
//! the HUD model is a single monolithic OGF (no separate addon models yet),
//! and the laser is never occluded by the viewmodel itself (only by the level
//! physics).

use glam::Vec3;
use gwe_items::hud::LaserConfig;
use gwe_physics::{CharacterId, PhysicsWorld, Vec3 as PVec3};
use gwe_render::{LaserDot, SkinnedMesh};
use gwe_render::laser_dot::LASER_DOT_DEFAULT_INTENSITY;

use crate::body_app::mask::dominant_bone;

/// Hit bias toward the camera in metres (plan 48 §4.1: `0.003..=0.01`).
pub const HIT_BIAS_M: f32 = 0.006;

/// Lower bound of the `--laser-range` flag, metres.
pub const LASER_RANGE_MIN_M: f32 = 0.1;
/// Upper bound of the `--laser-range` flag (the `LaserConfig` default), metres.
pub const LASER_RANGE_MAX_M: f32 = 20_000.0;

/// Minimum distance from the camera to the `dot` bone for a valid ray, metres.
const MIN_DOT_DISTANCE: f32 = 1e-4;
/// Minimum intensity floor of the distance attenuation (`0.05` = 5 %).
const MIN_ATTENUATION_FACTOR: f32 = 0.05;
/// Default minimum number of a triangle's vertices weighted to the hidden bone.
pub const DEFAULT_DOT_MIN_VOTES: u8 = 2;

/// Physics world used by the laser ray plus the character to exclude (the
/// player's own capsule, so the laser never hits the shooter).
pub struct LaserWorld<'a> {
    /// Physics world of the level (`--sim` world or the player's own world).
    pub world: &'a dyn PhysicsWorld,
    /// Character whose colliders are ignored (the local player), if any.
    pub exclude_character: Option<CharacterId>,
}

/// Parses a `--laser-color rrggbb` value (6 hex digits, optional leading `#`)
/// into an RGB tint in `0..=1`.
pub fn parse_color_hex(raw: &str) -> Result<[f32; 3], String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "'{raw}': expected 6 hex digits rrggbb (e.g. ff2010)"
        ));
    }
    let channel = |range: std::ops::Range<usize>| -> f32 {
        u8::from_str_radix(&hex[range], 16).unwrap_or(0) as f32 / 255.0
    };
    Ok([channel(0..2), channel(2..4), channel(4..6)])
}

/// Parses a `--laser-range <m>` value: finite, `0.1..=20000` metres.
pub fn parse_range(raw: &str) -> Result<f32, String> {
    let value: f32 = raw
        .trim()
        .parse()
        .map_err(|e| format!("'{raw}': {e}"))?;
    if !value.is_finite() || !(LASER_RANGE_MIN_M..=LASER_RANGE_MAX_M).contains(&value) {
        return Err(format!(
            "'{raw}': expected a finite distance in {LASER_RANGE_MIN_M}..={LASER_RANGE_MAX_M} m"
        ));
    }
    Ok(value)
}

/// Ray from the camera through the world position of the `dot` bone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaserRay {
    /// Camera position (ray origin), world space.
    pub origin: Vec3,
    /// Unit direction from the camera to the `dot` bone.
    pub direction: Vec3,
    /// Maximum distance (the `LaserConfig::range`), metres.
    pub max_range: f32,
    /// World position of the `dot` bone the ray was built through.
    pub dot: Vec3,
}

impl LaserRay {
    /// Point at `distance` metres along the ray.
    #[allow(dead_code)]
    pub fn at(&self, distance: f32) -> Vec3 {
        self.origin + self.direction * distance
    }
}

/// Builds the laser ray from the camera position through the world position
/// `dot_world` of the `dot` bone. `None` for non-finite input, a non-positive
/// range or a bone at (or behind) the camera.
pub fn laser_ray(camera_pos: Vec3, dot_world: Vec3, max_range: f32) -> Option<LaserRay> {
    if !camera_pos.is_finite()
        || !dot_world.is_finite()
        || !max_range.is_finite()
        || max_range <= 0.0
    {
        return None;
    }
    let delta = dot_world - camera_pos;
    let length = delta.length();
    if !length.is_finite() || length <= MIN_DOT_DISTANCE {
        return None;
    }
    Some(LaserRay {
        origin: camera_pos,
        direction: delta / length,
        max_range,
        dot: dot_world,
    })
}

/// Result of one laser ray cast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaserHit {
    /// World-space hit point on the obstacle.
    pub point: Vec3,
    /// Distance from the camera to the hit point, metres.
    pub distance: f32,
}

/// Casts `ray` against `world` (excluding the player's own character
/// capsule). Returns `None` on a miss, a hit beyond `max_range`, or non-finite
/// data — never panics.
pub fn cast_laser_ray(world: &LaserWorld<'_>, ray: &LaserRay) -> Option<(LaserHit, Vec3)> {
    let hit = world.world.cast_ray_excluding(
        PVec3::new(ray.origin.x, ray.origin.y, ray.origin.z),
        PVec3::new(ray.direction.x, ray.direction.y, ray.direction.z),
        ray.max_range,
        None,
        world.exclude_character,
    );
    if !hit.hit {
        return None;
    }
    let point = Vec3::new(hit.point.x, hit.point.y, hit.point.z);
    if !point.is_finite() {
        return None;
    }
    let distance = if hit.distance.is_finite() && hit.distance >= 0.0 {
        hit.distance
    } else {
        (point - ray.origin).length()
    };
    if !distance.is_finite() || distance > ray.max_range {
        return None;
    }
    Some((LaserHit { point, distance }, Vec3::new(hit.normal.x, hit.normal.y, hit.normal.z)))
}

/// Builds the renderer [`LaserDot`] for `hit`: the position is the hit point
/// shifted [`HIT_BIAS_M`] toward the camera (no z-fighting with the surface);
/// colour, halo radius, pixel clamps and brightness come from `config`;
/// intensity is `brightness * LASER_DOT_DEFAULT_INTENSITY` with the linear
/// distance attenuation of the config (`attenuation`, floored at 5 %).
pub fn laser_dot_from_hit(camera_pos: Vec3, hit: &LaserHit, config: &LaserConfig) -> LaserDot {
    let to_camera = camera_pos - hit.point;
    let length = to_camera.length();
    let position = if length.is_finite() && length > 1e-5 {
        hit.point + (to_camera / length) * HIT_BIAS_M
    } else {
        hit.point
    };
    let falloff = if config.attenuation > 0.0
        && config.range.is_finite()
        && config.range > 0.0
        && hit.distance.is_finite()
    {
        (1.0 - config.attenuation * (hit.distance / config.range).clamp(0.0, 1.0))
            .max(MIN_ATTENUATION_FACTOR)
    } else {
        1.0
    };
    let intensity = if config.brightness.is_finite() {
        config.brightness * LASER_DOT_DEFAULT_INTENSITY * falloff
    } else {
        LASER_DOT_DEFAULT_INTENSITY * falloff
    };
    LaserDot {
        position: [position.x, position.y, position.z],
        color: config.color,
        intensity,
        radius_m: config.glow_radius,
        min_px: config.min_pixels,
        max_px: config.max_pixels,
    }
}

/// Outcome of the pure laser solve (ray build + physics cast + dot build).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LaserSolve {
    /// Ray hit an obstacle within range: the renderer dot to set.
    Hit {
        /// Renderer dot (biased position, config colour/intensity/size).
        dot: LaserDot,
        /// Surface plane for short-lived worker hit reprojection.
        normal: Vec3,
        /// Raw world hit point (before the bias).
        point: Vec3,
        /// Distance from the camera to the hit, metres.
        distance: f32,
    },
    /// The ray missed or the obstacle is beyond `max_range` (dot cleared).
    Miss,
    /// The ray could not be built (bone at the camera / non-finite input).
    Degenerate,
}

// A replacement viewmodel can start at the same local pose and mount revisions.
// Allocate identities on discontinuities only, never on a camera update.
pub(super) fn next_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Timestamp the request on the window thread so a queued input ages
/// even if the worker has not started processing it yet.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    generation: u64,
    pub origin: Vec3,
    pub dot: Vec3,
    at: std::time::Instant,
}

impl Request {
    pub(super) fn new((origin, dot): (Vec3, Vec3), generation: u64) -> Self {
        Self { generation, origin, dot, at: std::time::Instant::now() }
    }

    pub(crate) fn resolve(
        self,
        previous: Self,
        result: LaserSolve,
        config: &LaserConfig,
    ) -> Option<LaserSolve> {
        if self.generation != previous.generation
            || previous.at.elapsed() > std::time::Duration::from_millis(100)
            || self.origin.distance_squared(previous.origin) > 0.15 * 0.15
        {
            return None;
        }
        let LaserSolve::Hit { point, normal, .. } = result else { return Some(result) };
        let ray = laser_ray(self.origin, self.dot, config.range)?;
        let to_hit = point - self.origin;
        if ray.direction.dot(to_hit) <= 0.0 {
            return None;
        }
        if ray.direction.cross(to_hit).length_squared() <= 0.004_f32.powi(2) * to_hit.length_squared() {
            return Some(result);
        }
        // A few millimetres of lateral motion can exceed the angular budget
        // at arm's length. Intersect the live ray with the last hit plane.
        // Bound extrapolation near edges and reject turns and grazing rays.
        let old_dir = (previous.dot - previous.origin).normalize_or_zero();
        let incidence = normal.dot(ray.direction);
        if old_dir.dot(ray.direction) < 0.999 || incidence.abs() < 0.1 {
            return None;
        }
        let distance = normal.dot(to_hit) / incidence;
        if !(distance > HIT_BIAS_M && distance <= config.range) {
            return None;
        }
        let projected = ray.at(distance);
        // The plane has no edge information. At close range a fixed 15 cm
        // allowance can carry a foreground hit far past a corner. Limit
        // travel to 10% of the nearer depth until physics confirms it.
        let max_shift = (0.1 * distance.min(point.distance(previous.origin))).min(0.15);
        if projected.distance_squared(point) > max_shift * max_shift {
            return None;
        }
        let hit = LaserHit { point: projected, distance };
        Some(LaserSolve::Hit {
            point: projected,
            distance,
            normal,
            dot: laser_dot_from_hit(self.origin, &hit, config),
        })
    }
}

const ZERO_DISTANCE_M: f32 = 25.0;

pub(super) fn ads_target(eye: Vec3, forward: Vec3, hip_target: Vec3, weight: f32) -> Vec3 {
    if weight <= 0.0 {
        return hip_target;
    }
    let Some(axis) = forward.try_normalize() else {
        return hip_target;
    };
    // Blend directions so a distant rail target does not bias the ADS ramp.
    let hip = (hip_target - eye).try_normalize().unwrap_or(axis);
    eye + hip.lerp(axis, weight.clamp(0.0, 1.0)) * ZERO_DISTANCE_M
}

#[test]
fn ads_zero_converges_on_the_view_axis_at_steep_pitch() {
    let eye = Vec3::new(4.0, 2.0, 8.0);
    let forward = Vec3::new(0.1, 0.96, -0.15);
    let hip = eye + Vec3::new(0.4, 1.6, -0.5);
    let hip_axis = (hip - eye).normalize();
    let axis = forward.normalize();
    let direction = |weight| (ads_target(eye, forward, hip, weight) - eye).normalize();
    assert!(direction(0.0).abs_diff_eq(hip_axis, 1e-6));
    assert!(direction(1.0).abs_diff_eq(axis, 1e-6));
    assert!(direction(0.5).dot(axis) > direction(0.0).dot(axis));
    assert_eq!(ads_target(eye, Vec3::ZERO, hip, 1.0), hip);
}

pub(super) fn rail_target(socket: Vec3, forward: Vec3) -> Vec3 {
    socket + forward.normalize_or_zero() * ZERO_DISTANCE_M
}

#[test]
fn rail_projection_keeps_socket_offset_without_magnifying_it() {
    let socket = Vec3::new(0.15, -0.08, -0.7);
    let point = rail_target(socket, -Vec3::Z * 10.0);
    assert_eq!(point, Vec3::new(0.15, -0.08, -25.7));
    assert!(point.normalize().dot(-Vec3::Z) > 0.9999);
}

/// Solves one laser frame: ray from `camera_pos` through `dot_world`, physics
/// cast in `world`, and the [`LaserDot`] for the hit. Pure function (no
/// renderer calls) so the projection/bias behaviour is unit-testable.
pub fn solve_laser(
    camera_pos: Vec3,
    dot_world: Vec3,
    config: &LaserConfig,
    world: &LaserWorld<'_>,
) -> LaserSolve {
    let Some(ray) = laser_ray(camera_pos, dot_world, config.range) else {
        return LaserSolve::Degenerate;
    };
    match cast_laser_ray(world, &ray) {
        Some((hit, normal)) => LaserSolve::Hit {
            normal,
            dot: laser_dot_from_hit(camera_pos, &hit, config),
            point: hit.point,
            distance: hit.distance,
        },
        None => LaserSolve::Miss,
    }
}

/// Status of the laser for logs / the statistics snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaserStatus {
    /// `--laser` absent (the default): nothing is created or called.
    #[default]
    Disabled,
    /// The viewmodel is hidden (`set_visible(false)` / `hide`): dot cleared.
    Hidden,
    /// No Primary camera in the renderer views: dot cleared.
    NoCamera,
    /// The current pose has no `dot` bone: dot cleared.
    MissingBone,
    /// No physics world available (no `--play` / `--sim`): dot cleared.
    NoWorld,
    /// The `dot` bone sits at the camera (degenerate ray): dot cleared.
    Degenerate,
    /// The ray hit an obstacle within range: dot set.
    Hit,
    /// No hit within the laser range: dot cleared.
    Miss,
}

impl LaserStatus {
    /// Short stable name for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            LaserStatus::Disabled => "disabled",
            LaserStatus::Hidden => "hidden",
            LaserStatus::NoCamera => "no camera",
            LaserStatus::MissingBone => "missing bone",
            LaserStatus::NoWorld => "no physics world",
            LaserStatus::Degenerate => "degenerate ray",
            LaserStatus::Hit => "hit",
            LaserStatus::Miss => "miss",
        }
    }
}

/// Snapshot of the laser state (tests, logs, statistics overlay).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaserStats {
    /// The laser is enabled (`--laser`).
    pub enabled: bool,
    /// Status of the last [`super::ViewModelApp::update_laser`] frame.
    pub status: LaserStatus,
    /// World position of the `dot` bone of the last frame, metres.
    pub dot_world: [f32; 3],
    /// World hit point of the last frame (before the bias), metres.
    pub hit_point: [f32; 3],
    /// Distance from the camera to the last hit, metres (`0` on a miss).
    pub hit_distance: f32,
    /// Physics rays cast (one per frame while enabled and visible).
    pub rays: u64,
    /// Rays that hit an obstacle within range.
    pub hits: u64,
}

impl Default for LaserStats {
    fn default() -> Self {
        Self {
            enabled: false,
            status: LaserStatus::Disabled,
            dot_world: [0.0; 3],
            hit_point: [0.0; 3],
            hit_distance: 0.0,
            rays: 0,
            hits: 0,
        }
    }
}

/// Runtime state of the laser of one viewmodel: the config record plus the
/// per-frame statistics and the last logged status.
pub struct LaserState {
    /// Laser metadata (`gwe-items::hud::LaserConfig` defaults + CLI overrides).
    pub config: LaserConfig,
    /// Per-frame statistics / last status.
    pub stats: LaserStats,
    /// Last status written to the log (transitions are logged once).
    last_logged: Option<LaserStatus>,
}

impl LaserState {
    /// New laser state with the given config (`enabled` forced on: the state
    /// only exists when `--laser` was given).
    pub fn new(mut config: LaserConfig) -> Self {
        config.enabled = true;
        Self {
            config,
            stats: LaserStats {
                enabled: true,
                ..LaserStats::default()
            },
            last_logged: None,
        }
    }

    /// Records `status` and logs it once per transition (no per-frame spam,
    /// no allocation while the status stays the same).
    pub(crate) fn set_status(&mut self, status: LaserStatus) {
        self.stats.status = status;
        if self.last_logged == Some(status) {
            return;
        }
        self.last_logged = Some(status);
        match status {
            LaserStatus::Hit => log::info!(
                "viewmodel laser: hit at ({:.3}, {:.3}, {:.3}) in {:.3} m (dot bone at ({:.3}, {:.3}, {:.3}))",
                self.stats.hit_point[0],
                self.stats.hit_point[1],
                self.stats.hit_point[2],
                self.stats.hit_distance,
                self.stats.dot_world[0],
                self.stats.dot_world[1],
                self.stats.dot_world[2]
            ),
            LaserStatus::Miss => log::info!(
                "viewmodel laser: no hit within {:.1} m — dot cleared (dot bone at ({:.3}, {:.3}, {:.3}))",
                self.config.range,
                self.stats.dot_world[0],
                self.stats.dot_world[1],
                self.stats.dot_world[2]
            ),
            LaserStatus::MissingBone => log::warn!(
                "viewmodel laser: no '{}' bone in the current pose — dot cleared",
                self.config.dot_bone
            ),
            LaserStatus::Degenerate => log::warn!(
                "viewmodel laser: degenerate ray (dot bone at the camera) — dot cleared"
            ),
            other => log::warn!("viewmodel laser: {} — dot cleared", other.as_str()),
        }
    }
}

/// What [`strip_bone_triangles`] did to the HUD mesh (printed once at load).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DotMeshStats {
    /// Name of the hidden bone (`dot`).
    pub bone: String,
    /// The skeleton has the bone.
    pub bone_found: bool,
    /// `true` when the filtered mesh was used (not when the filter was skipped).
    pub applied: bool,
    /// Minimum number of the triangle's vertices weighted to the bone.
    pub min_votes: u8,
    /// Triangles of the decoded model.
    pub source_triangles: usize,
    /// Triangles of the uploaded mesh.
    pub kept_triangles: usize,
    /// Triangles dropped (skinned to the hidden bone).
    pub removed_triangles: usize,
    /// Vertices of the decoded model.
    pub source_vertices: usize,
    /// Vertices of the uploaded mesh (compacted).
    pub kept_vertices: usize,
    /// Vertices dropped by the compaction.
    pub removed_vertices: usize,
}

impl DotMeshStats {
    /// One-line summary for the load report.
    pub fn line(&self) -> String {
        if !self.bone_found {
            return format!(
                "laser dot mesh: no '{}' bone in the skeleton — mesh unchanged ({} triangles)",
                self.bone, self.source_triangles
            );
        }
        if !self.applied {
            return format!(
                "laser dot mesh: '{}' carries no removable triangles — mesh unchanged ({} triangles, {} vertices)",
                self.bone, self.source_triangles, self.source_vertices
            );
        }
        format!(
            "laser dot mesh: '{}' hidden — {} -> {} triangles ({} removed), {} -> {} vertices ({} unreferenced), min votes {}",
            self.bone,
            self.source_triangles,
            self.kept_triangles,
            self.removed_triangles,
            self.source_vertices,
            self.kept_vertices,
            self.removed_vertices,
            self.min_votes
        )
    }
}

/// Removes the triangles skinned to `hidden_bone` from `mesh` (the mesh of the
/// laser dot itself) and compacts the vertex buffer — the same rule as the
/// first-person body mask: a vertex belongs to its dominant bone (largest
/// weight), a triangle is dropped when at least `min_votes` (`1..=3`) of its
/// vertices are dominated by `hidden_bone`. The skeleton / palette /
/// `bone_count` stay untouched, so the remaining geometry still deforms.
///
/// Safe fallbacks (never breaks a load): a skeleton without the bone, a mesh
/// with no triangles on it, or a mesh whose every triangle is on the bone (the
/// result would be empty) all return the mesh unchanged with `applied = false`.
pub fn strip_bone_triangles(
    mesh: SkinnedMesh,
    bone_names: &[&str],
    hidden_bone: &str,
    min_votes: u8,
) -> (SkinnedMesh, DotMeshStats) {
    let source_vertices = mesh.vertices.len();
    let source_triangles = mesh.indices.len() / 3;
    let min_votes = min_votes.clamp(1, 3);
    let mut stats = DotMeshStats {
        bone: hidden_bone.to_string(),
        bone_found: false,
        applied: false,
        min_votes,
        source_triangles,
        kept_triangles: source_triangles,
        removed_triangles: 0,
        source_vertices,
        kept_vertices: source_vertices,
        removed_vertices: 0,
    };
    let Some(bone_index) = bone_names
        .iter()
        .position(|name| name.eq_ignore_ascii_case(hidden_bone))
    else {
        return (mesh, stats);
    };
    stats.bone_found = true;
    let bone_index = bone_index as u16;

    let dominant: Vec<u16> = mesh
        .vertices
        .iter()
        .map(|v| dominant_bone(v) as u16)
        .collect();
    let mut remap = vec![u32::MAX; source_vertices];
    let mut kept_indices: Vec<u32> = Vec::with_capacity(mesh.indices.len());
    let mut kept_vertices = 0usize;
    let mut removed_triangles = 0usize;
    for tri in mesh.indices.chunks_exact(3) {
        let idx = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
        let mut votes = 0u32;
        for &i in &idx {
            if dominant.get(i).copied() == Some(bone_index) {
                votes += 1;
            }
        }
        if votes >= min_votes as u32 {
            removed_triangles += 1;
            continue;
        }
        for &i in &idx {
            if let Some(slot) = remap.get_mut(i) {
                if *slot == u32::MAX {
                    *slot = kept_vertices as u32;
                    kept_vertices += 1;
                }
                kept_indices.push(*slot);
            }
        }
    }
    if removed_triangles == 0 || kept_indices.is_empty() {
        // Nothing to hide, or the whole mesh is the dot: keep the model as is.
        return (mesh, stats);
    }
    let mut vertices = vec![gwe_render::SkinnedVertex::default(); kept_vertices];
    for (i, v) in mesh.vertices.iter().enumerate() {
        let new = remap[i];
        if new != u32::MAX {
            vertices[new as usize] = *v;
        }
    }
    stats.applied = true;
    stats.kept_triangles = kept_indices.len() / 3;
    stats.removed_triangles = removed_triangles;
    stats.kept_vertices = vertices.len();
    stats.removed_vertices = source_vertices - vertices.len();
    let filtered = SkinnedMesh {
        vertices,
        indices: kept_indices,
        bone_count: mesh.bone_count,
    };
    (filtered, stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_render::SkinnedVertex;

    fn vertex(bone: u16, weight: f32, pos: [f32; 3]) -> SkinnedVertex {
        SkinnedVertex {
            position: pos,
            uv: [0.0, 0.0],
            normal: [0.0, 1.0, 0.0],
            bones: [bone, 0, 0, 0],
            weights: [weight, 0.0, 0.0, 0.0],
        }
    }

    /// 3 bones: root (0), dot (1), wpn_scope (2); 4 triangles: two on the
    /// root/scope (kept), two on the dot bone (removed).
    fn split_mesh() -> (SkinnedMesh, Vec<&'static str>) {
        let names = vec!["root", "dot", "wpn_scope"];
        let vertices = vec![
            vertex(0, 1.0, [0.0, 0.0, 0.0]),
            vertex(2, 1.0, [0.2, 0.0, 0.0]),
            vertex(2, 1.0, [0.2, 0.2, 0.0]),
            vertex(1, 1.0, [0.1, 0.1, 0.0]),
            vertex(1, 1.0, [0.12, 0.1, 0.0]),
            vertex(1, 0.9, [0.1, 0.12, 0.0]),
        ];
        let indices = vec![
            0, 1, 2, // root + scope + scope: kept
            0, 2, 1, // kept
            3, 4, 5, // all dot: removed
            3, 4, 0, // dot + dot + root: 2 votes -> removed
        ];
        (
            SkinnedMesh {
                vertices,
                indices,
                bone_count: 3,
            },
            names,
        )
    }

    #[test]
    fn color_and_range_parsing_validates() {
        assert_eq!(parse_color_hex("ff0000").unwrap(), [1.0, 0.0, 0.0]);
        assert_eq!(parse_color_hex("#00ff80").unwrap(), [0.0, 1.0, 128.0 / 255.0]);
        assert_eq!(parse_color_hex("102030").unwrap(), [16.0 / 255.0, 32.0 / 255.0, 48.0 / 255.0]);
        for bad in ["", "fff", "ffff", "fffffff", "gg0000", "ff 000", "-ff000", "0xff0000"] {
            assert!(parse_color_hex(bad).is_err(), "'{bad}' must be rejected");
        }
        assert_eq!(parse_range("50").unwrap(), 50.0);
        assert_eq!(parse_range(" 0.1 ").unwrap(), 0.1);
        assert_eq!(parse_range("20000").unwrap(), 20_000.0);
        for bad in ["", "0", "-1", "0.01", "20001", "nan", "inf", "abc"] {
            assert!(parse_range(bad).is_err(), "'{bad}' must be rejected");
        }
    }

    #[test]
    fn worker_rejects_laser_drift_and_overdue_requests() {
        let generation = next_generation();
        let request = Request::new((Vec3::ZERO, Vec3::NEG_Z), generation);
        let old = Request { at: request.at - std::time::Duration::from_secs(1), ..request };
        let cfg = LaserConfig::default();
        assert!(request.resolve(old, LaserSolve::Miss, &cfg).is_none());
        let result = LaserSolve::Hit {
            normal: Vec3::Z,
            point: Vec3::NEG_Z * 0.3,
            distance: 0.3,
            dot: laser_dot_from_hit(Vec3::ZERO, &LaserHit {
                point: Vec3::NEG_Z * 0.3,
                distance: 0.3,
            }, &LaserConfig::default()),
        };
        assert_eq!(request.resolve(request, result, &cfg), Some(result));
        // Even a perfectly aligned replacement must wait for its own ray.
        let replacement = Request { generation: next_generation(), ..request };
        assert!(replacement.resolve(request, result, &cfg).is_none());
        assert!(replacement.resolve(request, LaserSolve::Miss, &cfg).is_none());
        let moved = Request::new((Vec3::X * 0.01, Vec3::X * 0.01 - Vec3::Z), generation);
        let Some(LaserSolve::Hit { point, dot, .. }) = moved.resolve(request, result, &cfg) else {
            panic!("nearby wall should retain the dot while strafing");
        };
        assert!(point.distance(Vec3::new(0.01, 0.0, -0.3)) < 1e-6);
        assert!(Vec3::from_array(dot.position).distance(point + Vec3::Z * HIT_BIAS_M) < 1e-6);
        assert!(moved.resolve(old, result, &cfg).is_none());
        // A 6 cm strafe past a 30 cm foreground edge must wait for a fresh hit.
        let offset = Vec3::X * 0.06;
        let across_edge = Request::new((offset, offset - Vec3::Z), generation);
        assert!(across_edge.resolve(request, result, &cfg).is_none());
        let turned = Request::new((Vec3::ZERO, Vec3::X), generation);
        assert!(turned.resolve(request, result, &cfg).is_none());
    }

    #[test]
    fn laser_ray_points_from_camera_to_the_dot_bone() {
        let cam = Vec3::new(1.0, 1.7, -2.0);
        let dot = Vec3::new(1.3, 1.5, -2.5);
        let ray = laser_ray(cam, dot, 100.0).expect("valid ray");
        assert_eq!(ray.origin, cam);
        assert!((ray.direction.length() - 1.0).abs() < 1e-6);
        let expected = (dot - cam).normalize();
        assert!((ray.direction - expected).length() < 1e-6);
        assert_eq!(ray.dot, dot);
        // The bone itself lies on the ray at its distance.
        let d = (dot - cam).length();
        assert!((ray.at(d) - dot).length() < 1e-5);
        // Degenerate / non-finite inputs.
        assert!(laser_ray(cam, cam, 100.0).is_none());
        assert!(laser_ray(cam, dot, 0.0).is_none());
        assert!(laser_ray(cam, dot, f32::NAN).is_none());
        assert!(laser_ray(Vec3::new(f32::NAN, 0.0, 0.0), dot, 100.0).is_none());
        assert!(laser_ray(cam, Vec3::new(f32::INFINITY, 0.0, 0.0), 100.0).is_none());
    }

    #[test]
    fn dot_fields_come_from_the_laser_config_and_bias_the_hit() {
        let cfg = LaserConfig::dot("test");
        let cam = Vec3::new(0.0, 0.0, 0.0);
        let hit = LaserHit { point: Vec3::new(0.0, 0.0, -10.0), distance: 10.0 };
        let dot = laser_dot_from_hit(cam, &hit, &cfg);
        // Biased 6 mm toward the camera.
        assert!((dot.position[2] - (-10.0 + HIT_BIAS_M)).abs() < 1e-5, "{:?}", dot.position);
        assert_eq!(dot.color, cfg.color);
        assert_eq!(dot.radius_m, cfg.glow_radius);
        assert_eq!(dot.min_px, cfg.min_pixels);
        assert_eq!(dot.max_px, cfg.max_pixels);
        // intensity = brightness * 6 * (1 - attenuation * distance / range).
        let expected = cfg.brightness * LASER_DOT_DEFAULT_INTENSITY * (1.0 - 10.0 / cfg.range);
        assert!((dot.intensity - expected).abs() < 1e-3, "{} vs {expected}", dot.intensity);
        // Overrides flow into the dot.
        let custom = LaserConfig::dot("t").with_color([0.0, 1.0, 0.0]).with_glow_radius(0.2).with_pixels(4.0, 20.0).with_brightness(2.0);
        let dot = laser_dot_from_hit(cam, &hit, &custom);
        assert_eq!(dot.color, [0.0, 1.0, 0.0]);
        assert_eq!(dot.radius_m, 0.2);
        assert_eq!((dot.min_px, dot.max_px), (4.0, 20.0));
        assert!((dot.intensity - 2.0 * LASER_DOT_DEFAULT_INTENSITY * (1.0 - 10.0 / 20_000.0)).abs() < 1e-2);
        // A hit at the camera is not shifted into NaN.
        let at_cam = LaserHit { point: cam, distance: 0.0 };
        let dot = laser_dot_from_hit(cam, &at_cam, &cfg);
        assert!(dot.position.iter().all(|v| v.is_finite()));
        // The renderer sanitizer accepts the produced dot.
        assert!(dot.sanitized().is_some());
    }

    #[test]
    fn strip_bone_triangles_hides_the_dot_mesh_and_compacts_vertices() {
        let (mesh, names) = split_mesh();
        let (filtered, stats) = strip_bone_triangles(mesh, &names, "dot", 2);
        assert!(stats.bone_found);
        assert!(stats.applied);
        assert_eq!(stats.source_triangles, 4);
        assert_eq!(stats.kept_triangles, 2);
        assert_eq!(stats.removed_triangles, 2);
        assert_eq!(stats.source_vertices, 6);
        assert_eq!(stats.kept_vertices, 3, "only the root/scope vertices remain");
        assert_eq!(stats.removed_vertices, 3);
        assert_eq!(filtered.vertices.len(), 3);
        assert_eq!(filtered.indices.len(), 6);
        assert_eq!(filtered.bone_count, 3, "the palette stays the full skeleton");
        filtered.validate().expect("filtered mesh is valid");
        for v in &filtered.vertices {
            assert!(v.position[0] <= 0.2 && v.position[1] <= 0.2, "{v:?}");
        }
        assert!(stats.line().contains("'dot' hidden"), "{}", stats.line());
        // Case-insensitive bone name.
        let (mesh, names) = split_mesh();
        let (_, stats) = strip_bone_triangles(mesh, &names, "DOT", 2);
        assert_eq!(stats.removed_triangles, 2);
        // min_votes 3 keeps the mixed triangle (dot + dot + root has only 2).
        let (mesh, names) = split_mesh();
        let (_, stats) = strip_bone_triangles(mesh, &names, "dot", 3);
        assert_eq!(stats.removed_triangles, 1);
        assert_eq!(stats.kept_triangles, 3);
    }

    #[test]
    fn strip_bone_triangles_leaves_models_without_dot_geometry_untouched() {
        // No such bone in the skeleton: mesh unchanged, no failure.
        let (mesh, names) = split_mesh();
        let original_indices = mesh.indices.clone();
        let (kept, stats) = strip_bone_triangles(mesh, &names, "no_such_bone", 2);
        assert!(!stats.bone_found);
        assert!(!stats.applied);
        assert_eq!(stats.removed_triangles, 0);
        assert_eq!(kept.indices, original_indices);
        assert_eq!(kept.vertices.len(), 6);
        assert!(stats.line().contains("no 'no_such_bone' bone"), "{}", stats.line());
        // Bone exists but no triangle is skinned to it: mesh unchanged.
        let mesh = SkinnedMesh {
            vertices: vec![
                vertex(0, 1.0, [0.0, 0.0, 0.0]),
                vertex(0, 1.0, [1.0, 0.0, 0.0]),
                vertex(0, 1.0, [0.0, 1.0, 0.0]),
            ],
            indices: vec![0, 1, 2],
            bone_count: 3,
        };
        let (kept, stats) = strip_bone_triangles(mesh, &names, "dot", 2);
        assert!(stats.bone_found);
        assert!(!stats.applied);
        assert_eq!(kept.indices, vec![0, 1, 2]);
        assert!(stats.line().contains("no removable triangles"), "{}", stats.line());
        // A mesh that is entirely the dot is never emptied (load stays valid).
        let mesh = SkinnedMesh {
            vertices: vec![
                vertex(1, 1.0, [0.0, 0.0, 0.0]),
                vertex(1, 1.0, [0.1, 0.0, 0.0]),
                vertex(1, 1.0, [0.0, 0.1, 0.0]),
            ],
            indices: vec![0, 1, 2],
            bone_count: 3,
        };
        let (kept, stats) = strip_bone_triangles(mesh, &names, "dot", 2);
        assert!(!stats.applied);
        assert_eq!(kept.indices.len(), 3);
        assert_eq!(kept.vertices.len(), 3);
    }
}
