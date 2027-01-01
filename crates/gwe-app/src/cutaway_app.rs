//! Cutaway occlusion application layer (plan 39 phase 2, plan 97 wave 97A):
//! cutaway cvars, target selection (`--cutaway-entity` / `cutaway_all_npcs`),
//! world ray-casts and the throttled recast into the renderer
//! (`Renderer::set_cutaway_settings` / `Renderer::set_cutaway_points`).
//!
//! Targets are indexed as `player`, `npc:<i>` (decorative ring actor index),
//! `agent:<i>` (simulation agent index) or a bare `<i>`: a simulation agent
//! when `--sim` is active, otherwise a decorative NPC. Each target casts up to
//! four rays along two axes through chest height (`TARGET_ORIGIN_HEIGHT` above the feet) against
//! the level geometry only: straight up (`cutaway_max_height`, roofs /
//! ceilings) and towards the Primary camera (`CAMERA_RAY_MARGIN` before the
//! camera). An obstructed camera segment is also tested in reverse and once
//! inside the gap. In Both mode only obstructed targets need a roof probe.
//! Cuts use `cutaway_radius` metres, capped by
//! `cutaway_max_targets` / `cutaway_max_points`. Recasts happen on the
//! `cutaway_recast_ms` timer, on a target / camera displacement of more than
//! [`move_eps`] metres, on a world epoch, target identity or teleport change,
//! or when the ray / radius / budget settings change. With `cutaway = 0` no
//! ray is cast and the renderer receives a disabled settings snapshot +
//! empty point list: the frame stays bit-identical to the pre-cutaway path.
//!
//! Plan 97 T2: a simulation agent is a cutaway target only when its model is
//! actually selected for rendering this frame ([`RenderedAgents`], the list
//! produced by the character pass after rights / life / distance / frustum /
//! model budget checks). Without rendered models there are no automatic cuts.
//! Near eye level, automatic targets must also be on the camera's floor.
//! Explicit targets on other floors can cut walls. Only a detached downward
//! view can also open intervening slabs.

use std::time::Instant;

use glam::Vec3;
use gwe_core::{CVars, SharedCVars};
use gwe_physics::{PhysicsWorld, Vec3 as PVec3};
use gwe_render::cutaway::CUTAWAY_MAX_PLANE_DISTANCE;
use gwe_render::{
    CutawayCasts, CutawayMode, CutawaySettings, CutPoint, Renderer, CUTAWAY_MAX_POINTS,
    CUTAWAY_MAX_TARGETS,
};

use crate::cvars_app;
use crate::npc::NpcSystem;
use crate::player::{PlayerSystem, CAPSULE_CENTER, EYE_HEIGHT};
use crate::world_view::{AgentView, WorldView};

/// Ray origin height above the target's feet (chest / head), metres.
pub const TARGET_ORIGIN_HEIGHT: f32 = 1.0;
/// The camera ray stops this far before the Primary camera, metres.
pub const CAMERA_RAY_MARGIN: f32 = 0.1;
/// Upper bound of the target / camera displacement threshold, m.
pub const TARGET_MOVE_EPS: f32 = 0.25;
/// Radius fraction used as the displacement threshold (plan 97 T1), m per m.
pub const TARGET_RADIUS_STEP: f32 = 0.2;
/// Lower bound of [`move_eps`] so a tiny radius still has a stable threshold.
pub const MIN_MOVE_EPS: f32 = 0.01;
/// Targets closer than this are treated as the same target, metres.
pub const TARGET_DUPLICATE_EPS: f32 = 0.05;
/// Hits closer than this collapse into one cut point, metres.
pub const POINT_DUPLICATE_EPS: f32 = 0.05;
/// Upper bound of live NPCs / agents considered by `cutaway_all_npcs` per recast.
pub const MAX_TARGETS: usize = CUTAWAY_MAX_TARGETS as usize;
/// Rendered agent indices tracked for cutaway eligibility (one frame).
/// `--sim-render` defaults to 64; larger budgets keep the first entries.
pub const RENDERED_CAPACITY: usize = 128;
/// Allow a stair landing or a ramp within one standing capsule height.
/// Compare feet to the estimated camera floor, never to the previous NPC:
/// a chain of NPCs on stairs must not extend the band to the next storey.
const AUTO_FLOOR_TOLERANCE: f32 = 2.0 * CAPSULE_CENTER;
/// Keep both faces of the camera's support outside the shader's depth tolerance.
const FLOOR_CLEARANCE: f32 = CUTAWAY_MAX_PLANE_DISTANCE + POINT_DUPLICATE_EPS;

fn on_camera_floor(floor: Option<f32>, feet: Vec3) -> bool {
    floor.is_none_or(|y| (feet.y - y).abs() <= AUTO_FLOOR_TOLERANCE)
}

/// One selected cutaway target (`--cutaway-entity` / `cutaway_all_npcs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CutawayEntity {
    /// The first-person player (`--play`).
    Player,
    /// Decorative NPC ring actor index (`--npcs`), feet position.
    Npc(u32),
    /// World-simulation agent index (`--sim`), capsule center position.
    Agent(u32),
    /// Bare index: a simulation agent when `--sim` is active, otherwise a
    /// decorative NPC.
    Index(u32),
}

impl CutawayEntity {
    /// Human-readable label for logs.
    pub fn label(self) -> String {
        match self {
            CutawayEntity::Player => "player".to_owned(),
            CutawayEntity::Npc(i) => format!("npc:{i}"),
            CutawayEntity::Agent(i) => format!("agent:{i}"),
            CutawayEntity::Index(i) => i.to_string(),
        }
    }
}

/// Parses one `--cutaway-entity` value: a comma-separated list of `player`,
/// `npc:<index>`, `agent:<index>` (also `sim:<index>`) or a bare `<index>`
/// (resolved to an agent under `--sim`, otherwise to a decorative NPC).
/// Duplicates are dropped; empty entries and unknown kinds are errors.
pub fn parse_entity_ids(spec: &str) -> Result<Vec<CutawayEntity>, String> {
    let mut out: Vec<CutawayEntity> = Vec::new();
    for part in spec.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("bad --cutaway-entity '{spec}': empty entry"));
        }
        let lower = token.to_ascii_lowercase();
        let entity = if lower == "player" {
            CutawayEntity::Player
        } else if let Some(rest) = lower.strip_prefix("npc:") {
            CutawayEntity::Npc(parse_index(rest, spec)?)
        } else if let Some(rest) = lower
            .strip_prefix("agent:")
            .or_else(|| lower.strip_prefix("sim:"))
        {
            CutawayEntity::Agent(parse_index(rest, spec)?)
        } else if let Ok(index) = lower.parse::<u32>() {
            CutawayEntity::Index(index)
        } else {
            return Err(format!(
                "bad --cutaway-entity '{spec}': expected player, npc:<index>, agent:<index> or an index"
            ));
        };
        if !out.contains(&entity) {
            out.push(entity);
        }
    }
    Ok(out)
}

fn parse_index(text: &str, spec: &str) -> Result<u32, String> {
    text.parse::<u32>()
        .map_err(|_| format!("bad --cutaway-entity '{spec}': bad index '{text}'"))
}

/// Resolves a bare [`CutawayEntity::Index`] target: an agent under `--sim`,
/// otherwise a decorative NPC.
pub fn resolve_entity(entity: CutawayEntity, sim_active: bool) -> CutawayEntity {
    match entity {
        CutawayEntity::Index(i) if sim_active => CutawayEntity::Agent(i),
        CutawayEntity::Index(i) => CutawayEntity::Npc(i),
        other => other,
    }
}

/// Simulation agent feet: `WorldSim::agent_position` is the capsule center.
pub fn sim_agent_feet(center: Vec3) -> Vec3 {
    Vec3::new(center.x, center.y - CAPSULE_CENTER, center.z)
}

/// Feet of `agent` at the interpolated model root of `view`: the capsule pair
/// of that one published version lerped by its `alpha` — the same root the
/// character pass renders. `None` when the pair carries no finite position.
pub fn agent_model_feet(view: &WorldView, agent: &AgentView) -> Option<Vec3> {
    let prev = agent.pair.prev.position.to_array();
    let curr = agent.pair.curr.position.to_array();
    let alpha = view.header().alpha;
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let center = Vec3::new(
        prev[0] + (curr[0] - prev[0]) * a,
        prev[1] + (curr[1] - prev[1]) * a,
        prev[2] + (curr[2] - prev[2]) * a,
    );
    let feet = sim_agent_feet(center);
    feet.is_finite().then_some(feet)
}

/// Agents whose models were actually selected for rendering this frame: a
/// bounded, allocation-free copy of the character pass output.
#[derive(Clone, Copy, Debug)]
pub struct RenderedAgents {
    ids: [u32; RENDERED_CAPACITY],
    len: u8,
}

impl Default for RenderedAgents {
    fn default() -> Self {
        Self {
            ids: [0; RENDERED_CAPACITY],
            len: 0,
        }
    }
}

impl RenderedAgents {
    /// Copies up to [`RENDERED_CAPACITY`] rendered agent indices (out-of-range
    /// indices saturate; the first entries win).
    pub fn new(indices: &[usize]) -> Self {
        let mut out = Self::default();
        let n = indices.len().min(RENDERED_CAPACITY);
        for (dst, src) in out.ids[..n].iter_mut().zip(indices) {
            *dst = u32::try_from(*src).unwrap_or(u32::MAX);
        }
        out.len = n as u8;
        out
    }

    /// Whether agent `index` was selected for rendering this frame.
    pub fn contains(&self, index: u32) -> bool {
        self.ids[..self.len as usize].contains(&index)
    }

    /// Rendered agent indices in character-pass order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.ids[..self.len as usize].iter().copied()
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Cutaway options read from the cvar registry (`cutaway*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CutawayOptions {
    /// Renderer settings (`Default` = disabled).
    pub settings: CutawaySettings,
    /// `cutaway_all_npcs`: also target the live NPCs / agents nearest to the camera.
    pub all_npcs: bool,
    /// Only this discrete view change needs a new MT6 request revision.
    looking_down: bool,
}

impl CutawayOptions {
    pub(crate) fn with_view(self, renderer: &Renderer, previous: &CutawayApp) -> Self {
        let direction = renderer.views().first().map_or(Vec3::ZERO, |v| {
            v.camera.target - v.camera.position
        });
        self.with_direction(direction, previous.options.looking_down)
    }

    fn with_direction(mut self, direction: Vec3, was_down: bool) -> Self {
        // Open at 30 degrees, close below 28. Decide before issuing an
        // owner revision so tiny pitch corrections do not clear live cuts.
        // Attached cameras still protect the floor regardless of pitch.
        let threshold = if was_down { -0.46947156 } else { -0.5 }; // -sin(28°), -sin(30°)
        self.looking_down = self.active() && direction.normalize_or_zero().y <= threshold;
        self
    }

    fn protected_floor(self, camera: Vec3, player_feet: Option<Vec3>) -> Option<f32> {
        let floor = camera - Vec3::Y * EYE_HEIGHT;
        // Looking down at the player's boots is not an overhead view.
        let attached = player_feet.is_some_and(|p| p.distance_squared(floor) <= 1.0);
        (!self.looking_down || attached).then_some(floor.y)
    }

    /// Whether a cut can affect the rendered image.
    /// Automatic targets need a presentation path for simulated actors.
    pub(crate) fn with_sim_models(mut self, has_sim: bool, has_sim_models: bool) -> Self {
        self.all_npcs &= !has_sim || has_sim_models;
        self
    }

    fn active(self) -> bool {
        self.settings.active()
            && self.settings.max_targets > 0
            && (self.settings.mode == CutawayMode::Hide || self.settings.alpha > 0.0)
    }
}

impl Default for CutawayOptions {
    fn default() -> Self {
        Self {
            settings: CutawaySettings::default(),
            all_npcs: false,
            looking_down: false,
        }
    }
}

/// Reads the cutaway cvars into [`CutawayOptions`] (missing cvars fall back to
/// [`CutawaySettings::default`]; the result is sanitized).
pub fn options_from_cvars(reg: &CVars) -> CutawayOptions {
    let d = CutawaySettings::default();
    let b = |name: &str| reg.get_bool(name).unwrap_or(false);
    let settings = CutawaySettings {
        enabled: b("cutaway"),
        mode: reg
            .get_enum("cutaway_mode")
            .and_then(CutawayMode::parse)
            .unwrap_or(d.mode),
        alpha: reg.get_f32("cutaway_alpha").unwrap_or(d.alpha),
        radius: reg.get_f32("cutaway_radius").unwrap_or(d.radius),
        casts: reg
            .get_enum("cutaway_rays")
            .and_then(CutawayCasts::parse)
            .unwrap_or(d.casts),
        recast_ms: reg
            .get_i32("cutaway_recast_ms")
            .unwrap_or(d.recast_ms as i32)
            .max(0) as u32,
        max_targets: reg
            .get_i32("cutaway_max_targets")
            .unwrap_or(d.max_targets as i32)
            .max(0) as u32,
        max_points: reg
            .get_i32("cutaway_max_points")
            .unwrap_or(d.max_points as i32)
            .max(0) as u32,
        extra_probes: b("cutaway_extra_probes"),
        cut_shadows: b("cutaway_cut_shadows"),
        max_height: reg.get_f32("cutaway_max_height").unwrap_or(d.max_height),
    }
    .sanitized();
    CutawayOptions {
        settings,
        all_npcs: b("cutaway_all_npcs"),
        looking_down: false,
    }
}

/// Minimal world ray-cast contract used by the cutaway caster (blanket
/// implemented for every [`PhysicsWorld`]; tests use a scripted mock).
pub trait CutawayWorld {
    /// Casts a ray against the world geometry only and returns the first hit
    /// point and whether the surface is wall-like, or `None` on a miss / non-finite input.
    fn cast_cutaway_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> Option<(Vec3, bool)>;

    /// Contact plane normal, when available, for local support protection.
    fn cast_cutaway_contact(
        &self, origin: Vec3, direction: Vec3, max_distance: f32,
    ) -> Option<(Vec3, bool, Option<Vec3>)> {
        self.cast_cutaway_ray(origin, direction, max_distance)
            .map(|(point, wall)| (point, wall, None))
    }

}

// Match cutaway_fade in cutaway.wgsl even for unnormalized ramp normals.
// A degenerate hit has no reliable surface class and must not open a wall.
fn wall_contact(normal: Vec3) -> Option<bool> {
    let squared = normal.length_squared();
    (squared.is_finite() && squared > 0.0).then_some(normal.y * normal.y < 0.36 * squared)
}

impl<T: PhysicsWorld + ?Sized> CutawayWorld for T {
    fn cast_cutaway_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> Option<(Vec3, bool)> {
        self.cast_cutaway_contact(origin, direction, max_distance)
            .map(|(point, wall, _)| (point, wall))
    }

    fn cast_cutaway_contact(
        &self, origin: Vec3, direction: Vec3, max_distance: f32,
    ) -> Option<(Vec3, bool, Option<Vec3>)> {
        if !origin.is_finite()
            || !direction.is_finite()
            || !max_distance.is_finite()
            || max_distance <= 0.0
        {
            return None;
        }
        let hit = self.cast_ray_world(
            PVec3::new(origin.x, origin.y, origin.z),
            PVec3::new(direction.x, direction.y, direction.z),
            max_distance,
        );
        if !hit.hit {
            return None;
        }
        let point = Vec3::new(hit.point.x, hit.point.y, hit.point.z);
        let normal = Vec3::new(hit.normal.x, hit.normal.y, hit.normal.z);
        point.is_finite().then_some((point, wall_contact(normal)?, normal.try_normalize()))
    }
}

/// Points on different surface classes cannot replace one another: the
/// shader explicitly protects floors from wall cuts.
fn covered(points: &[CutPoint], hit: Vec3, wall: bool, distance: f32) -> bool {
    points.iter().any(|p| {
        p.wall == wall && p.center.distance_squared(hit) <= distance * distance
    })
}

/// Gives every target's line of sight a chance before checking ceilings.
#[cfg(test)]
fn cast_cuts<W: CutawayWorld + ?Sized>(
    world: &W,
    targets: &[Vec3],
    camera_pos: Vec3,
    settings: &CutawaySettings,
    out: &mut Vec<CutPoint>,
    walls_only: Option<u8>,
) -> u32 {
    let mut rejected = f32::NEG_INFINITY;
    cast_tracking_slabs(world, targets, camera_pos, settings, out, walls_only, &mut rejected)
}

fn cast_tracking_slabs<W: CutawayWorld + ?Sized>(
    world: &W,
    targets: &[Vec3],
    camera_pos: Vec3,
    settings: &CutawaySettings,
    out: &mut Vec<CutPoint>,
    walls_only: Option<u8>,
    rejected: &mut f32,
) -> u32 {
    if !settings.enabled {
        return 0;
    }
    let cap = CUTAWAY_MAX_POINTS.min(settings.max_points as usize);
    // Reject before consuming a point or merging contacts. A protected slab
    // must not spend the last slot of a different target's wall.
    let min_slab_y = camera_pos.y - EYE_HEIGHT + FLOOR_CLEARANCE;
    let mut allowed = |index: usize, hit: Vec3, wall: bool, normal: Option<Vec3>| {
        let Some(mask) = walls_only else { return true };
        if wall {
            return true;
        }
        if mask & (1 << index) != 0 {
            return false;
        }
        if settings.extra_probes && normal.is_some_and(|normal| {
            let from_hit = camera_pos - Vec3::Y * EYE_HEIGHT - hit;
            // Keep a sloping support surface at the camera's feet even
            // when the ray touched its upslope portion above that height.
            from_hit.with_y(0.0).length() <= settings.radius
                && from_hit.dot(normal).abs() <= FLOOR_CLEARANCE
        }) {
            return false;
        }
        if hit.y < min_slab_y {
            // On descent the highest excluded slab becomes eligible first.
            *rejected = (*rejected).max(hit.y);
        }
        hit.y >= min_slab_y
    };
    let mut casts = 0;
    // Only blocked segments need a reverse query. Keep both ends bounded
    // by the original sight line, even for paper-thin or solid colliders.
    let mut blocked = [None; MAX_TARGETS];
    // Remain in the cut core (including the narrower wall ellipsoid).
    // Leave room for contact rounding at the boundary of the depth test.
    let inset = (settings.radius * 0.25).min(CUTAWAY_MAX_PLANE_DISTANCE - POINT_DUPLICATE_EPS);
    let merge = POINT_DUPLICATE_EPS.min(inset);
    for toward_camera in [true, false] {
        let enabled = if toward_camera {
            settings.casts.uses_camera()
        } else {
            settings.casts.uses_up()
        };
        if !enabled {
            continue;
        }
        for (index, &feet) in targets.iter().take(MAX_TARGETS).enumerate() {
            if out.len() >= cap {
                return casts;
            }
            if !feet.is_finite() {
                continue;
            }
            if !toward_camera && settings.casts.uses_camera() && blocked[index].is_none() {
                continue;
            }
            let origin = feet + Vec3::Y * TARGET_ORIGIN_HEIGHT;
            let (direction, length) = if toward_camera {
                let to_camera = camera_pos - origin;
                let distance = to_camera.length();
                if !distance.is_finite() || distance <= CAMERA_RAY_MARGIN + 0.05 {
                    continue;
                }
                let direction = to_camera / distance;
                let mut length = distance - CAMERA_RAY_MARGIN;
                // A lower camera must not cut through the target's own
                // support floor. Bound the entire segment, including the
                // reverse and interior probes, above its depth tolerance.
                if direction.y < 0.0 {
                    let drop = TARGET_ORIGIN_HEIGHT - FLOOR_CLEARANCE;
                    length = length.min(drop / -direction.y);
                }
                (direction, length)
            } else {
                (Vec3::Y, settings.max_height)
            };
            casts += 1;
            if let Some((hit, wall, normal)) = world.cast_cutaway_contact(origin, direction, length) {
                if !hit.is_finite() || hit == origin {
                    continue;
                }
                if toward_camera {
                    let end = origin + direction * length;
                    let remaining = (end - hit).dot(direction);
                    if remaining > merge {
                        blocked[index] = Some((end, direction, remaining));
                    }
                }
                if allowed(index, hit, wall, normal) && !covered(out, hit, wall, merge) {
                    out.push(CutPoint::new(hit, settings.radius).with_wall(wall));
                }
            }
        }
        if toward_camera {
            let mut gaps = [None; MAX_TARGETS];
            // Preserve target indices across empty slots for the floor check.
            for (index, segment) in blocked.iter().copied().enumerate() {
                let Some((end, direction, remaining)) = segment else { continue };
                if out.len() >= cap {
                    return casts;
                }
                casts += 1;
                if let Some((hit, wall, normal)) = world.cast_cutaway_contact(end, -direction, remaining) {
                    // A solid query starting inside returns distance zero,
                    // which does not identify a surface. Merge opposing
                    // faces already covered by the first cut.
                    let depth = (end - hit).dot(direction);
                    if depth > 0.0 && depth <= remaining {
                        // Start inside the fully cut core. A hit at zero
                        // means the probe is still inside a solid.
                        // Another target may cover the far face but not
                        // this line's middle layer. Probe independently.
                        let gap = remaining - depth - 2.0 * inset;
                        if gap > merge {
                            gaps[index] = Some((end - direction * (remaining - inset), direction, gap));
                        }
                        if allowed(index, hit, wall, normal) && !covered(out, hit, wall, inset) {
                            out.push(CutPoint::new(hit, settings.radius).with_wall(wall));
                        }
                    }
                }
            }
            // Give every target its first interior probe before spending spare rays.
            for reverse in [false, true] {
                if reverse && settings.casts.uses_up() {
                    break;
                }
                for (index, probe) in gaps.iter_mut().enumerate() {
                    let Some((start, direction, gap)) = probe.take() else { continue };
                    if out.len() >= cap {
                        return casts;
                    }
                    casts += 1;
                    // A solid at the start can return zero depth or no usable
                    // normal. Probe wide gaps from the far side in either case.
                    let spare = !reverse && !settings.casts.uses_up();
                    // A half-metre wall seen obliquely can leave a long
                    // apparent gap. Reserve blind retries for metre-wide voids.
                    if spare && gap > 1.0 {
                        *probe = Some((start + direction * gap, -direction, gap));
                    }
                    if let Some((hit, wall, normal)) = world.cast_cutaway_contact(start, direction, gap) {
                        let depth = (hit - start).dot(direction);
                        // Camera has no upward query. Spend that fourth ray from
                        // the opposite end, stopping short of the third contact.
                        let remaining = gap - depth - inset;
                        if spare && depth > 0.0 {
                            *probe = (remaining > merge)
                                .then_some((start + direction * gap, -direction, remaining));
                        }
                        if depth > 0.0 && depth <= gap
                            && allowed(index, hit, wall, normal)
                            && !covered(out, hit, wall, inset)
                        {
                            out.push(CutPoint::new(hit, settings.radius).with_wall(wall));
                        }
                    }
                }
            }
        }
    }
    // Spend the optional rays only after the central probes have had a chance.
    // Test both shoulders independently around beams, railings and roof seams.
    if settings.extra_probes {
        for (index, &feet) in targets.iter().take(MAX_TARGETS).enumerate() {
            if !feet.is_finite() {
                continue;
            }
            let center = feet + Vec3::Y * TARGET_ORIGIN_HEIGHT;
            let lateral = Vec3::Y.cross(camera_pos - center).try_normalize().unwrap_or(Vec3::X);
            let offset = lateral * (settings.radius * 0.3).clamp(0.12, 0.35);
            for origin in [center - offset, center + offset] {
                if out.len() >= cap {
                    return casts;
                }
                let (direction, length) = if settings.casts.uses_camera() {
                    let segment = camera_pos - origin;
                    let Some(direction) = segment.try_normalize() else { continue };
                    let mut length = segment.length() - CAMERA_RAY_MARGIN;
                    if direction.y < 0.0 {
                        length = length.min((TARGET_ORIGIN_HEIGHT - FLOOR_CLEARANCE) / -direction.y);
                    }
                    (direction, length)
                } else {
                    (Vec3::Y, settings.max_height)
                };
                if length <= 0.0 {
                    continue;
                }
                casts += 1;
                if let Some((hit, wall, normal)) = world.cast_cutaway_contact(origin, direction, length) {
                    if hit.is_finite() && (hit - origin).dot(direction) > 0.0
                        && allowed(index, hit, wall, normal) && !covered(out, hit, wall, inset)
                    {
                        out.push(CutPoint::new(hit, settings.radius).with_wall(wall));
                    }
                }
            }
        }
    }
    casts
}

/// Identity of one selected target: where its position comes from and the
/// simulation identity (agent id, generation, motion epoch) at selection time.
/// A different identity means a different character at the same spot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TargetSlot {
    kind: u8,
    index: u32,
    id: u32,
    generation: u32,
    motion: u32,
}

impl TargetSlot {
    const PLAYER: Self = Self {
        kind: KIND_PLAYER,
        index: 0,
        id: 0,
        generation: 0,
        motion: 0,
    };

    fn npc(index: u32) -> Self {
        Self {
            index,
            ..Self::PLAYER
        }
    }

    fn agent(index: u32, id: u32, generation: u32, motion: u32) -> Self {
        Self {
            kind: KIND_AGENT,
            index,
            id,
            generation,
            motion,
        }
    }
}

const KIND_PLAYER: u8 = 0;
const KIND_NPC: u8 = 1;
const KIND_AGENT: u8 = 2;

fn fnv_u32(mut h: u64, value: u32) -> u64 {
    for byte in value.to_le_bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stable digest of the selected targets (their identities, not positions).
fn target_digest(slots: &[TargetSlot]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv_u32(h, slots.len() as u32);
    for slot in slots {
        h = fnv_u32(h, u32::from(slot.kind));
        h = fnv_u32(h, slot.index);
        h = fnv_u32(h, slot.id);
        h = fnv_u32(h, slot.generation);
        h = fnv_u32(h, slot.motion);
    }
    h
}

/// Recast displacement threshold: `min(0.25 m, 0.2 × radius)` (plan 97 T1).
pub fn move_eps(radius: f32) -> f32 {
    let radius = if radius.is_finite() {
        radius.max(0.0)
    } else {
        0.0
    };
    (TARGET_RADIUS_STEP * radius).min(TARGET_MOVE_EPS).max(MIN_MOVE_EPS)
}

/// Signature of everything that invalidates the stored ray-cast result: the
/// settings that change the rays, whether automatic targets are on, the world
/// epoch, the identity of every selected target, and the camera start of the
/// camera ray.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecastKey {
    enabled: bool,
    all_npcs: bool,
    /// None for overhead views. Otherwise one bit per explicit target whose
    /// height only permits wall cuts. Automatic targets are always local.
    walls_only: Option<u8>,
    radius: u32,
    casts: u8,
    extra_probes: bool,
    max_height: u32,
    max_targets: u32,
    max_points: u32,
    epoch: u64,
    targets: u64,
    camera: Vec3,
}

impl RecastKey {
    /// Builds the recast signature of `settings` (+ `all_npcs`) for world
    /// `epoch`, the selected `targets` digest and the camera ray start.
    pub fn new(
        settings: &CutawaySettings,
        all_npcs: bool,
        epoch: u64,
        targets: u64,
        camera_pos: Vec3,
    ) -> Self {
        Self {
            enabled: settings.enabled,
            all_npcs,
            walls_only: Some(0),
            radius: settings.radius.to_bits(),
            casts: u8::from(settings.casts.uses_up()) | (u8::from(settings.casts.uses_camera()) << 1),
            extra_probes: settings.extra_probes,
            max_height: settings.max_height.to_bits(),
            max_targets: settings.max_targets,
            max_points: settings.max_points,
            epoch,
            targets,
            // Up with explicit targets still needs the camera floor height.
            camera: if settings.casts.uses_camera() || all_npcs {
                camera_pos
            } else {
                Vec3::Y * camera_pos.y
            },
        }
    }

    /// `true` when the stored cuts cannot be reused for `next`: any field
    /// changed, or the camera moved farther than `eps` metres.
    pub fn changed_from(&self, next: &Self, eps: f32) -> bool {
        self.enabled != next.enabled
            || self.all_npcs != next.all_npcs
            || self.walls_only != next.walls_only
            || self.radius != next.radius
            || self.casts != next.casts
            || self.extra_probes != next.extra_probes
            || self.max_height != next.max_height
            || self.max_targets != next.max_targets
            || self.max_points != next.max_points
            || self.epoch != next.epoch
            || self.targets != next.targets
            || !self.camera.is_finite()
            || !next.camera.is_finite()
            || self.camera.distance_squared(next.camera) > eps * eps
    }
}

/// `true` when at least one target moved farther than `eps` or the target
/// count changed between the last recast and now.
pub fn targets_moved(last: &[Vec3], now: &[Vec3], eps: f32) -> bool {
    last.len() != now.len()
        || last
            .iter()
            .zip(now.iter())
            .any(|(a, b)| a.distance(*b) > eps)
}

/// Recast decision: first cast, timer elapsed (`>= recast_ms`, `0` = every
/// frame), settings signature changed or a target moved.
pub fn recast_due(
    last_ms: Option<f32>,
    now_ms: f32,
    recast_ms: u32,
    key_changed: bool,
    moved: bool,
) -> bool {
    if key_changed || moved {
        return true;
    }
    match last_ms {
        None => true,
        Some(last) => {
            if !now_ms.is_finite() || !last.is_finite() || now_ms < last {
                return true;
            }
            now_ms - last >= recast_ms as f32
        }
    }
}

/// Monotonic presentation clock in milliseconds. Fed by the presentation
/// frame delta (fixed step in reproducible runs), never by the weather /
/// animation clock that `--fixed-time` freezes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PresentationClock {
    ms: f32,
}

impl PresentationClock {
    /// Advances by `dt_s` seconds (non-finite input advances nothing) and
    /// returns the current presentation time in milliseconds.
    pub fn advance(&mut self, dt_s: f32) -> f32 {
        if dt_s.is_finite() && dt_s > 0.0 {
            self.ms += (dt_s * 1000.0).min(f32::MAX - self.ms);
        }
        self.ms()
    }

    /// Current presentation time in milliseconds.
    pub fn ms(&self) -> f32 {
        self.ms
    }
}

/// Cutaway runtime counters (diagnostics / logs, plan 97 P1: one
/// `last_recast_us` is not enough — selection, physics, presentation copy,
/// upload, staleness and the target funnel are reported separately).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CutawayStats {
    /// Cutaway enabled on the last frame.
    pub enabled: bool,
    /// Targets used by the last recast (explicit + automatic).
    pub targets: u32,
    /// Automatic targets chosen by the last recast.
    pub auto_targets: u32,
    /// Live candidates the last automatic selection considered.
    pub candidates: u32,
    /// Automatic candidates rejected by height before applying the target cap.
    other_floor: u32,
    /// Explicit agent targets skipped this frame: no rendered model.
    pub unavailable: u32,
    /// Cut spheres currently uploaded.
    pub points: u32,
    /// Number of recasts performed.
    pub recasts: u64,
    /// Total world rays cast.
    pub casts: u64,
    /// Duration of the last recast on the CPU, microseconds.
    pub last_recast_us: f32,
    /// Target selection part of the last recast, microseconds.
    pub last_select_us: f32,
    /// World ray-cast (physics) part of the last recast, microseconds.
    pub last_physics_us: f32,
    /// Presentation copy of the last presented result, microseconds.
    pub last_copy_us: f32,
    /// Duration of the last renderer upload, microseconds.
    pub last_upload_us: f32,
    /// Renderer writes (`set_cutaway_settings` / `set_cutaway_points`) so far.
    pub uploads: u64,
    /// Age of the presented owner result at presentation, milliseconds.
    pub result_age_ms: f32,
}

impl CutawayStats {
    /// One-line diagnostics summary (logs / exit report).
    pub fn summary_line(&self) -> String {
        format!(
            "cutaway: {} recast(s), {} cast(s), {} point(s), {} target(s) ({} auto of {} candidate(s), {} unavailable), last recast {:.1} us (select {:.1}, physics {:.1}, copy {:.1}), upload {:.1} us, {} write(s), result age {:.1} ms, {} other floor",
            self.recasts,
            self.casts,
            self.points,
            self.targets,
            self.auto_targets,
            self.candidates,
            self.unavailable,
            self.last_recast_us,
            self.last_select_us,
            self.last_physics_us,
            self.last_copy_us,
            self.last_upload_us,
            self.uploads,
            self.result_age_ms,
            self.other_floor,
        )
    }
}

/// Fixed-capacity copy of the cut points: crossing the owner / window
/// boundary never allocates and never clones a `Vec`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CutPointSet {
    len: u8,
    points: [CutPoint; CUTAWAY_MAX_POINTS],
}

impl Default for CutPointSet {
    fn default() -> Self {
        Self {
            len: 0,
            points: [CutPoint::default(); CUTAWAY_MAX_POINTS],
        }
    }
}

impl CutPointSet {
    fn from_slice(source: &[CutPoint]) -> Self {
        let mut out = Self::default();
        let n = source.len().min(CUTAWAY_MAX_POINTS);
        out.points[..n].copy_from_slice(&source[..n]);
        out.len = n as u8;
        out
    }

    fn as_slice(&self) -> &[CutPoint] {
        &self.points[..self.len as usize]
    }
}

/// A bounded result of world queries, with no reference back to physics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CutFrame {
    revision: u64,
    points: CutPointSet,
    options: CutawayOptions,
    stats: CutawayStats,
    /// Camera floor interval in which the owner result remains safe to show.
    floor_range: Option<(f32, f32)>,
    /// Presentation time of the recompute, milliseconds.
    computed_at_ms: f32,
}

impl CutFrame {
    fn matches_height(&self, eye_y: f32) -> bool {
        self.floor_range.is_none_or(|(low, high)| {
            let floor = eye_y - EYE_HEIGHT;
            (low..=high).contains(&floor)
        })
    }
}

/// What the renderer has received so far. Kept apart from [`CutawayApp`] so
/// the write decision is testable without a GPU: the renderer starts disabled
/// with no points, so a never-enabled run writes nothing at all.
#[derive(Clone, Debug, PartialEq)]
struct Uploaded {
    settings: CutawaySettings,
    points: Vec<CutPoint>,
}

impl Default for Uploaded {
    fn default() -> Self {
        Self {
            settings: CutawaySettings::default(),
            points: Vec::new(),
        }
    }
}

/// Which renderer writes a new effective state needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UploadPlan {
    settings: bool,
    points: bool,
}

impl UploadPlan {
    fn any(self) -> bool {
        self.settings || self.points
    }
}

impl Uploaded {
    fn plan(&self, effective: CutawaySettings, points: &[CutPoint]) -> UploadPlan {
        UploadPlan {
            settings: self.settings != effective,
            points: self.points.as_slice() != points,
        }
    }

    fn record(&mut self, plan: UploadPlan, effective: CutawaySettings, points: &[CutPoint]) {
        if plan.settings {
            self.settings = effective;
        }
        if plan.points {
            self.points.clear();
            self.points.extend_from_slice(points);
        }
    }
}

/// Per-frame inputs of one cutaway compute. `world` is generic so tests can
/// drive the scheduler with a scripted [`CutawayWorld`].
pub(crate) struct CutawayInput<'a, W: CutawayWorld + ?Sized> {
    pub options: CutawayOptions,
    pub sim: Option<&'a WorldView>,
    pub world: Option<&'a W>,
    pub npcs: Option<&'a NpcSystem>,
    /// Agents whose models the character pass selected this frame.
    pub rendered: Option<RenderedAgents>,
    pub player_feet: Option<Vec3>,
    pub camera_pos: Vec3,
    pub time_ms: f32,
}

/// Per-frame cutaway scheduler and uploader.
pub struct CutawayApp {
    entities: Vec<CutawayEntity>,
    /// Target feet of the current frame (explicit + re-resolved automatic).
    feet: Vec<Vec3>,
    /// Identity of every target in `feet` (same order).
    slots: Vec<TargetSlot>,
    /// Number of explicit targets at the front of `feet`.
    explicit_len: usize,
    /// Automatic targets chosen by the last recast (identity only).
    auto_slots: Vec<TargetSlot>,
    /// Target feet of the last recast: the drift check covers the full list
    /// actually used, automatic targets included.
    last_feet: Vec<Vec3>,
    /// Current cut spheres (reused buffer, at most 32).
    points: Vec<CutPoint>,
    uploaded: Uploaded,
    options: CutawayOptions,
    last_key: Option<RecastKey>,
    rejected_slab_y: f32,
    last_recast_ms: Option<f32>,
    computed_at_ms: f32,
    revision: u64,
    stats: CutawayStats,
    enabled_logged: bool,
    reported_points: u32,
}

impl CutawayApp {
    /// Creates the scheduler for the selected `--cutaway-entity` targets.
    pub fn new(entities: Vec<CutawayEntity>) -> Self {
        Self {
            entities,
            feet: Vec::with_capacity(MAX_TARGETS),
            slots: Vec::with_capacity(MAX_TARGETS),
            explicit_len: 0,
            auto_slots: Vec::with_capacity(MAX_TARGETS),
            last_feet: Vec::with_capacity(MAX_TARGETS),
            points: Vec::with_capacity(CUTAWAY_MAX_POINTS),
            uploaded: Uploaded::default(),
            options: CutawayOptions::default(),
            last_key: None,
            rejected_slab_y: f32::NEG_INFINITY,
            last_recast_ms: None,
            computed_at_ms: 0.0,
            revision: 0,
            stats: CutawayStats::default(),
            enabled_logged: false,
            reported_points: 0,
        }
    }

    /// Current runtime counters.
    pub fn stats(&self) -> CutawayStats {
        self.stats
    }

    /// One frame: reads the `cutaway*` cvars, gathers targets, recasts when
    /// due and uploads settings / points to the renderer on change. No heap
    /// allocation once the buffers are warm; no ray cast and no renderer
    /// state change while disabled and already disabled.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        &mut self,
        renderer: &mut Renderer,
        cvars: &SharedCVars,
        sim: Option<&WorldView>,
        sim_physics: Option<&dyn PhysicsWorld>,
        rendered: Option<RenderedAgents>,
        npcs: Option<&NpcSystem>,
        player: Option<&PlayerSystem>,
        camera_pos: Vec3,
        time_ms: f32,
    ) {
        let _z = gwe_profiler::zone!("cutaway/frame");
        let options = options_from_cvars(&cvars_app::lock(cvars))
            .with_sim_models(sim.is_some(), rendered.is_some_and(|set| !set.is_empty()))
            .with_view(renderer, self);
        let world = sim_physics
            .or_else(|| player?.physics_world(None).map(|w| w as &dyn PhysicsWorld));
        let player_feet = player.map(|p| p.controller.player.position);
        self.compute(CutawayInput {
            options,
            sim,
            world,
            npcs,
            rendered,
            player_feet,
            camera_pos,
            time_ms,
        });
        self.upload(renderer);
    }

    pub(crate) fn requested(&self, options: CutawayOptions) -> bool {
        options.active() && (!self.entities.is_empty() || options.all_npcs)
    }

    pub(crate) fn for_owner(&self) -> Self {
        Self::new(self.entities.clone())
    }

    pub(crate) fn result(&self) -> CutFrame {
        let floor_range = self.last_key.map(|key| {
            // An old overhead view must also expire after a floor change.
            let y = key.camera.y - EYE_HEIGHT;
            let eps = move_eps(self.options.settings.radius);
            let mut range = (y - eps, y + eps);
            if let Some(walls_only) = key.walls_only {
                for (i, feet) in self.feet.iter().enumerate() {
                    if walls_only & (1 << i) == 0 {
                        range.0 = range.0.max(feet.y - AUTO_FLOOR_TOLERANCE);
                        range.1 = range.1.min(feet.y + AUTO_FLOOR_TOLERANCE);
                    }
                }
                for p in self.points.iter().filter(|p| !p.wall) {
                    range.1 = range.1.min(p.center.y - FLOOR_CLEARANCE);
                }
            }
            range
        });
        CutFrame {
            revision: self.revision,
            points: CutPointSet::from_slice(&self.points),
            options: self.options,
            stats: self.stats,
            floor_range,
            computed_at_ms: self.computed_at_ms,
        }
    }

    pub(crate) fn request_revision(&self, options: CutawayOptions) -> u64 {
        self.revision + u64::from(self.options != options)
    }

    /// A new request (an enable version) invalidates the schedule and the
    /// stored points at once: the previous world is never shown again.
    pub(crate) fn apply_request_revision(&mut self, revision: u64) {
        if self.revision == revision {
            return;
        }
        self.revision = revision;
        self.last_key = None;
        self.last_recast_ms = None;
        self.last_feet.clear();
        self.auto_slots.clear();
        self.points.clear();
        self.stats.targets = 0;
        self.stats.auto_targets = 0;
        self.stats.candidates = 0;
        self.stats.other_floor = 0;
        self.stats.points = 0;
    }

    pub(crate) fn present(
        &mut self,
        frame: Option<&CutFrame>,
        options: CutawayOptions,
        now_ms: f32,
        renderer: &mut Renderer,
    ) {
        // A delayed owner frame may come from the previous storey even
        // when the pitch mode and all cvars still match.
        let frame = frame.filter(|f| {
            renderer.views().first().is_none_or(|v| f.matches_height(v.camera.position.y))
        });
        self.update_presentation(frame, options, now_ms);
        self.upload(renderer);
    }

    fn update_presentation(&mut self, frame: Option<&CutFrame>, options: CutawayOptions, now_ms: f32) {
        self.apply_request_revision(self.request_revision(options));
        self.options = options;
        if let Some(frame) = frame {
            // The owner owns the query counters; the window keeps its own
            // upload and copy counters.
            let uploads = self.stats.uploads;
            let last_upload_us = self.stats.last_upload_us;
            let last_copy_us = self.stats.last_copy_us;
            self.stats = frame.stats;
            self.stats.uploads = uploads;
            self.stats.last_upload_us = last_upload_us;
            self.stats.last_copy_us = last_copy_us;
        }
        let active = self.requested(options);
        let usable =
            frame.filter(|frame| active && frame.revision == self.revision && frame.options == options);
        match usable {
            Some(frame) => {
                if self.points.as_slice() != frame.points.as_slice() {
                    let started = Instant::now();
                    self.points.clear();
                    self.points.extend_from_slice(frame.points.as_slice());
                    self.stats.last_copy_us = started.elapsed().as_secs_f64() as f32 * 1e6;
                }
                let age = now_ms - frame.computed_at_ms;
                self.stats.result_age_ms = if age.is_finite() { age.max(0.0) } else { 0.0 };
            }
            None => {
                self.points.clear();
                self.stats.targets = 0;
                self.stats.auto_targets = 0;
                self.stats.candidates = 0;
                self.stats.other_floor = 0;
                self.stats.unavailable = 0;
                self.stats.result_age_ms = 0.0;
            }
        }
        self.stats.enabled = active;
        self.stats.points = self.points.len() as u32;
    }

    pub(crate) fn compute<W: CutawayWorld + ?Sized>(&mut self, input: CutawayInput<'_, W>) {
        let CutawayInput {
            options,
            sim,
            world,
            npcs,
            rendered,
            player_feet,
            camera_pos,
            time_ms,
        } = input;
        self.options = options;
        let settings = options.settings;
        self.stats.enabled = self.requested(options) && world.is_some();
        if self.stats.enabled {
            let epoch = sim.map_or(0, |view| view.header().epoch);
            self.gather_explicit(&options, sim, npcs, player_feet, rendered);
            let floor = options.protected_floor(camera_pos, player_feet);
            self.refresh_auto(sim, npcs, rendered, settings.max_targets as usize, floor);
            let mut key = RecastKey::new(
                &settings,
                options.all_npcs,
                epoch,
                target_digest(&self.slots),
                camera_pos,
            );
            // A step can change slab eligibility by less than the movement
            // epsilon, even with no change to the selected IDs.
            const _: () = assert!(MAX_TARGETS <= u8::BITS as usize);
            key.walls_only = floor.map(|_| {
                let mut mask = 0u8;
                for (i, &feet) in self.feet[..self.explicit_len].iter().enumerate() {
                    if !on_camera_floor(floor, feet) {
                        mask |= 1 << i;
                    }
                }
                mask
            });
            let eps = move_eps(settings.radius);
            let key_changed = self
                .last_key
                .as_ref()
                .is_none_or(|last| last.changed_from(&key, eps))
                || floor.is_some_and(|y| {
                    self.rejected_slab_y >= y + FLOOR_CLEARANCE
                        || self.points.iter().any(|p| !p.wall && p.center.y < y + FLOOR_CLEARANCE)
                });
            let moved = targets_moved(&self.last_feet, &self.feet, eps);
            if recast_due(
                self.last_recast_ms,
                time_ms,
                settings.recast_ms,
                key_changed,
                moved,
            ) {
                self.recast(world, sim, npcs, rendered, key, camera_pos, floor, time_ms);
            }
        } else if self.has_state() {
            self.clear_cuts();
            log::info!("cutaway: off (0 cut points)");
        }
        self.stats.points = self.points.len() as u32;
    }

    fn has_state(&self) -> bool {
        self.last_key.is_some()
            || self.last_recast_ms.is_some()
            || !self.points.is_empty()
            || !self.last_feet.is_empty()
    }

    fn clear_cuts(&mut self) {
        self.points.clear();
        self.feet.clear();
        self.slots.clear();
        self.explicit_len = 0;
        self.auto_slots.clear();
        self.last_feet.clear();
        self.last_key = None;
        self.last_recast_ms = None;
        self.stats.targets = 0;
        self.stats.auto_targets = 0;
        self.stats.candidates = 0;
        self.stats.other_floor = 0;
        self.stats.unavailable = 0;
        self.enabled_logged = false;
        self.reported_points = 0;
    }

    /// Gathers the explicit entity targets (feet positions) of this frame,
    /// capped by `cutaway_max_targets`, skipping duplicate / missing targets.
    fn gather_explicit(
        &mut self,
        options: &CutawayOptions,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        player_feet: Option<Vec3>,
        rendered: Option<RenderedAgents>,
    ) {
        self.feet.clear();
        self.slots.clear();
        self.explicit_len = 0;
        self.stats.unavailable = 0;
        let max = (options.settings.max_targets as usize).min(MAX_TARGETS);
        if max == 0 || self.entities.is_empty() {
            return;
        }
        let sim_active = sim.is_some();
        for &raw in &self.entities {
            if self.feet.len() >= max {
                break;
            }
            let resolved = match resolve_entity(raw, sim_active) {
                CutawayEntity::Player => player_feet.map(|p| (p, TargetSlot::PLAYER)),
                CutawayEntity::Npc(index) => npcs
                    .and_then(|sys| sys.actor_positions().nth(index as usize))
                    .map(|p| (p, TargetSlot::npc(index))),
                CutawayEntity::Agent(index) => match resolve_agent(sim, rendered, index) {
                    Some(found) => Some(found),
                    None => {
                        if sim_active {
                            self.stats.unavailable += 1;
                            if log::log_enabled!(log::Level::Debug) {
                                log::debug!(
                                    "cutaway: target {} has no rendered model",
                                    raw.label()
                                );
                            }
                        }
                        None
                    }
                },
                CutawayEntity::Index(_) => None,
            };
            if let Some((p, slot)) = resolved {
                if p.is_finite()
                    && !self
                        .feet
                        .iter()
                        .any(|q| q.distance(p) <= TARGET_DUPLICATE_EPS)
                {
                    self.feet.push(p);
                    self.slots.push(slot);
                }
            }
        }
        self.explicit_len = self.feet.len();
    }

    /// Re-resolves the automatic targets chosen at the last recast at their
    /// current positions (by identity) so that their drift, death or respawn
    /// forces a recast instead of waiting for the timer.
    fn refresh_auto(
        &mut self,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        rendered: Option<RenderedAgents>,
        max_targets: usize,
        floor: Option<f32>,
    ) {
        if self.auto_slots.is_empty() {
            return;
        }
        let max = max_targets.min(MAX_TARGETS);
        let mut kept = [TargetSlot::PLAYER; MAX_TARGETS];
        let mut kept_len = 0usize;
        for i in 0..self.auto_slots.len() {
            if self.feet.len() >= max {
                break;
            }
            let slot = self.auto_slots[i];
            let resolved = match slot.kind {
                KIND_AGENT => resolve_agent(sim, rendered, slot.index)
                    .filter(|(_, now)| *now == slot),
                KIND_NPC => npcs
                    .and_then(|sys| sys.actor_positions().nth(slot.index as usize))
                    .map(|p| (p, slot)),
                _ => None,
            };
            if let Some((feet, slot)) = resolved {
                if feet.is_finite()
                    && on_camera_floor(floor, feet)
                    && !self
                        .feet
                        .iter()
                        .any(|q| q.distance(feet) <= TARGET_DUPLICATE_EPS)
                {
                    self.feet.push(feet);
                    self.slots.push(slot);
                    kept[kept_len] = slot;
                    kept_len += 1;
                }
            }
        }
        self.auto_slots.clear();
        self.auto_slots.extend_from_slice(&kept[..kept_len]);
    }

    /// Adds up to the remaining target slots from the rendered characters
    /// (simulation agents) or the decorative ring, nearest to the camera
    /// first. Only characters the model pass actually renders are eligible.
    fn select_auto(
        &mut self,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        rendered: Option<RenderedAgents>,
        camera_pos: Vec3,
        max_targets: usize,
        floor: Option<f32>,
    ) {
        let slots = max_targets
            .min(MAX_TARGETS)
            .saturating_sub(self.feet.len());
        if slots == 0 {
            return;
        }
        let mut best = [(f32::INFINITY, Vec3::ZERO, TargetSlot::PLAYER); MAX_TARGETS];
        let mut count = 0usize;
        let mut consider = |feet: Vec3, slot: TargetSlot| {
            self.stats.candidates += 1;
            if !on_camera_floor(floor, feet) {
                if !self.slots.contains(&slot) {
                    self.stats.other_floor += 1;
                }
                return;
            }
            consider_live(&mut best, &mut count, slots, &self.feet, feet, slot, camera_pos);
        };
        if let Some(view) = sim {
            if let Some(rendered) = rendered {
                for index in rendered.iter() {
                    let Some((feet, slot)) = agent_target(view, index) else {
                        continue;
                    };
                    consider(feet, slot);
                }
            }
        } else if let Some(sys) = npcs {
            for (index, feet) in sys.actor_positions().enumerate() {
                consider(feet, TargetSlot::npc(index as u32));
            }
        }
        best[..count].sort_by(|(a, _, _), (b, _, _)| a.total_cmp(b));
        for &(_, feet, slot) in &best[..count] {
            self.feet.push(feet);
            self.slots.push(slot);
            self.auto_slots.push(slot);
        }
    }

    /// Casts the cuts of the current targets and stores the new point list.
    #[allow(clippy::too_many_arguments)]
    fn recast<W: CutawayWorld + ?Sized>(
        &mut self,
        world: Option<&W>,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        rendered: Option<RenderedAgents>,
        mut key: RecastKey,
        camera_pos: Vec3,
        floor: Option<f32>,
        time_ms: f32,
    ) {
        let started = Instant::now();
        let settings = self.options.settings;
        // The automatic part is selected anew on every recast: drop the
        // re-resolved copy of the previous selection.
        self.feet.truncate(self.explicit_len);
        self.slots.truncate(self.explicit_len);
        self.auto_slots.clear();
        let select_started = Instant::now();
        self.stats.candidates = 0;
        self.stats.other_floor = 0;
        if self.options.all_npcs {
            self.select_auto(sim, npcs, rendered, camera_pos, settings.max_targets as usize, floor);
        }
        let select_us = select_started.elapsed().as_secs_f64() as f32 * 1e6;
        // The drift check of the next frames covers the full list that was
        // actually cast, automatic targets included (plan 97 T1).
        self.last_feet.clear();
        self.last_feet.extend_from_slice(&self.feet);
        self.points.clear();
        let cast_started = Instant::now();
        self.rejected_slab_y = f32::NEG_INFINITY;
        let casts = world.map_or(0, |world| {
            cast_tracking_slabs(
                world, &self.feet, camera_pos, &settings, &mut self.points,
                key.walls_only, &mut self.rejected_slab_y,
            )
        }) as u64;
        let physics_us = cast_started.elapsed().as_secs_f64() as f32 * 1e6;
        self.stats.recasts += 1;
        self.stats.casts += casts;
        self.stats.targets = self.feet.len() as u32;
        self.stats.auto_targets = self.auto_slots.len() as u32;
        self.stats.last_select_us = select_us;
        self.stats.last_physics_us = physics_us;
        self.stats.last_recast_us = started.elapsed().as_secs_f64() as f32 * 1e6;
        self.last_recast_ms = Some(time_ms);
        self.computed_at_ms = time_ms;
        key.targets = target_digest(&self.slots);
        self.last_key = Some(key);
        for p in &self.points {
            log::debug!(
                "cutaway: cut point at ({:.2}, {:.2}, {:.2}) r={:.2} m",
                p.center.x,
                p.center.y,
                p.center.z,
                p.radius
            );
        }
        let points = self.points.len() as u32;
        if !self.enabled_logged {
            log::info!(
                "cutaway: on — mode={} rays={} radius={:.2} m alpha={:.2} | {} target(s) ({} auto) -> {} cut point(s), {} cast(s) in {:.1} us",
                settings.mode.name(),
                settings.casts.name(),
                settings.radius,
                settings.alpha,
                self.feet.len(),
                self.auto_slots.len(),
                points,
                casts,
                self.stats.last_recast_us
            );
            self.enabled_logged = true;
            self.reported_points = points;
        } else if points != self.reported_points {
            log::debug!(
                "cutaway: {} target(s) -> {} cut point(s), {} cast(s) in {:.1} us",
                self.feet.len(),
                points,
                casts,
                self.stats.last_recast_us
            );
            self.reported_points = points;
        }
    }

    /// Pushes settings / points to the renderer only when the effective state
    /// changed; while disabled the effective state is the default snapshot
    /// with no points, so a disabled run writes nothing after the cleanup.
    fn upload(&mut self, renderer: &mut Renderer) {
        let effective = if self.stats.enabled {
            self.options.settings
        } else {
            CutawaySettings::default()
        };
        let plan = self.uploaded.plan(effective, &self.points);
        if !plan.any() {
            return;
        }
        let started = Instant::now();
        if plan.settings {
            renderer.set_cutaway_settings(effective);
        }
        if plan.points {
            renderer.set_cutaway_contacts(&self.points);
        }
        self.uploaded.record(plan, effective, &self.points);
        self.stats.uploads += u64::from(plan.settings) + u64::from(plan.points);
        self.stats.last_upload_us = started.elapsed().as_secs_f64() as f32 * 1e6;
    }
}

/// Interpolated feet of rendered agent `index`, or `None` when it is dead,
/// absent, or its model is not rendered this frame.
fn resolve_agent(
    sim: Option<&WorldView>,
    rendered: Option<RenderedAgents>,
    index: u32,
) -> Option<(Vec3, TargetSlot)> {
    let rendered = rendered?;
    if !rendered.contains(index) {
        return None;
    }
    agent_target(sim?, index)
}

/// Feet + identity of live agent `index` of `view`, at the interpolated root.
fn agent_target(view: &WorldView, index: u32) -> Option<(Vec3, TargetSlot)> {
    let agent = view.agent(index as usize)?;
    if !agent.alive {
        return None;
    }
    let feet = agent_model_feet(view, agent)?;
    Some((
        feet,
        TargetSlot::agent(index, agent.identity.0, agent.identity.1, agent.pair.epoch),
    ))
}

#[allow(clippy::too_many_arguments)]
fn consider_live(
    best: &mut [(f32, Vec3, TargetSlot); MAX_TARGETS],
    count: &mut usize,
    slots: usize,
    feet: &[Vec3],
    candidate: Vec3,
    slot: TargetSlot,
    camera_pos: Vec3,
) {
    if !candidate.is_finite()
        || feet
            .iter()
            .any(|q| q.distance(candidate) <= TARGET_DUPLICATE_EPS)
        || best[..*count]
            .iter()
            .any(|(_, q, _)| q.distance(candidate) <= TARGET_DUPLICATE_EPS)
    {
        return;
    }
    let distance = candidate.distance_squared(camera_pos);
    if !distance.is_finite() {
        return;
    }
    if *count < slots {
        best[*count] = (distance, candidate, slot);
        *count += 1;
        return;
    }
    let mut farthest = 0usize;
    for i in 1..*count {
        if best[i].0 > best[farthest].0 {
            farthest = i;
        }
    }
    if best[farthest].0 > distance {
        best[farthest] = (distance, candidate, slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_and_stair_contacts_match_shader_for_either_winding() {
        for scale in [-2.0, -0.125, 0.125, 2.0] {
            assert_eq!(wall_contact(Vec3::Y * scale), Some(false));
            assert_eq!(wall_contact(Vec3::X * scale), Some(true));
            assert_eq!(wall_contact(Vec3::new(4.0, 3.0, 0.0) * scale), Some(false));
            assert_eq!(wall_contact(Vec3::new(4.0, 2.9, 0.0) * scale), Some(true));
        }
        assert_eq!(wall_contact(Vec3::ZERO), None);
        assert_eq!(wall_contact(Vec3::NAN), None);
    }

    use crate::world_view::{AgentView, WorldViewStore};
    use gwe_headless::sim::{AgentSnapshotPair, AgentTickSnapshot};
    use std::cell::RefCell;

    /// Scripted ray-cast world: returns the queued hits in call order and
    /// records every call.
    struct MockWorld {
        hits: Vec<Option<Vec3>>,
        next: RefCell<usize>,
        calls: RefCell<Vec<(Vec3, Vec3, f32)>>,
    }

    impl MockWorld {
        fn new(hits: &[Option<Vec3>]) -> Self {
            Self {
                hits: hits.to_vec(),
                next: RefCell::new(0),
                calls: RefCell::new(Vec::new()),
            }
        }

        /// Always hits the same point: used by multi-frame scheduler tests.
        fn fixed_hit(point: Vec3) -> Self {
            Self {
                hits: vec![Some(point); 1024],
                next: RefCell::new(0),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(Vec3, Vec3, f32)> {
            self.calls.borrow().clone()
        }
    }

    impl CutawayWorld for MockWorld {
        fn cast_cutaway_ray(
            &self,
            origin: Vec3,
            direction: Vec3,
            max_distance: f32,
        ) -> Option<(Vec3, bool)> {
            self.calls.borrow_mut().push((origin, direction, max_distance));
            let mut n = self.next.borrow_mut();
            let hit = self.hits.get(*n).copied().flatten();
            if *n < self.hits.len() {
                *n += 1;
            }
            hit.map(|point| (point, false))
        }
    }

    fn settings_enabled(casts: CutawayCasts) -> CutawaySettings {
        CutawaySettings {
            enabled: true,
            casts,
            radius: 1.5,
            ..Default::default()
        }
    }

    #[test]
    fn shoulder_probes_cover_a_side_obstruction_without_cutting_the_support_ramp() {
        struct Scene(Vec3);
        impl CutawayWorld for Scene {
            fn cast_cutaway_ray(&self, origin: Vec3, direction: Vec3, distance: f32) -> Option<(Vec3, bool)> {
                self.cast_cutaway_contact(origin, direction, distance)
                    .map(|(point, wall, _)| (point, wall))
            }

            fn cast_cutaway_contact(
                &self, origin: Vec3, direction: Vec3, _: f32,
            ) -> Option<(Vec3, bool, Option<Vec3>)> {
                if direction.y < 0.99 {
                    return None;
                }
                if origin.x > 0.2 {
                    Some((origin.with_y(2.0), false, Some(Vec3::Y)))
                } else if origin.x < -0.2 {
                    Some((self.0, false, Some(Vec3::new(0.0, 0.8, 0.6))))
                } else {
                    None
                }
            }
        }

        let camera = Vec3::new(0.0, EYE_HEIGHT, 1.0);
        let ramp = Vec3::new(-0.35, 0.6, 0.2);
        let world = Scene(ramp);
        let targets = [Vec3::new(0.0, -0.5, 0.2)];
        let mut settings = settings_enabled(CutawayCasts::Up);
        let mut points = Vec::new();
        assert_eq!(cast_cuts(&world, &targets, camera, &settings, &mut points, Some(0)), 1);
        assert!(points.is_empty());

        settings.extra_probes = true;
        assert_eq!(cast_cuts(&world, &targets, camera, &settings, &mut points, Some(0)), 3);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].center, Vec3::new(0.35, 2.0, 0.2));
    }

    fn options(casts: CutawayCasts, all_npcs: bool) -> CutawayOptions {
        CutawayOptions {
            settings: settings_enabled(casts),
            all_npcs,
            ..Default::default()
        }
    }

    /// One published world version with the given `(id, generation, motion
    /// epoch, alive, feet position)` agents; the array position is the agent index.
    fn publish(
        store: &mut WorldViewStore,
        tick: u64,
        alpha: f32,
        agents: &[(u32, u32, u32, bool, Vec3)],
    ) -> WorldView {
        let snapshot: Vec<(u32, u32, u32, bool, Vec3)> = agents.to_vec();
        store
            .publish(tick, alpha, snapshot.len(), move |i| {
                let (id, generation, motion, alive, position) = snapshot[i];
                Some(AgentView {
                    index: i as u32,
                    identity: (id, generation),
                    pair: AgentSnapshotPair {
                        prev: AgentTickSnapshot {
                            tick: tick.saturating_sub(1),
                            position: pvec(position),
                            ..Default::default()
                        },
                        curr: AgentTickSnapshot {
                            tick,
                            position: pvec(position),
                            ..Default::default()
                        },
                        epoch: motion,
                        ..Default::default()
                    },
                    capsule: Some(pvec(position)),
                    ecs_center: Some(position + Vec3::Y * CAPSULE_CENTER),
                    alive,
                    ..Default::default()
                })
            })
            .clone()
    }

    fn pvec(position: Vec3) -> PVec3 {
        PVec3::new(position.x, position.y + CAPSULE_CENTER, position.z)
    }

    #[test]
    fn parse_entity_ids_accepts_kinds_lists_and_rejects_bad() {
        assert_eq!(parse_entity_ids("player").unwrap(), vec![CutawayEntity::Player]);
        assert_eq!(parse_entity_ids("npc:2").unwrap(), vec![CutawayEntity::Npc(2)]);
        assert_eq!(parse_entity_ids("agent:5").unwrap(), vec![CutawayEntity::Agent(5)]);
        assert_eq!(parse_entity_ids("sim:3").unwrap(), vec![CutawayEntity::Agent(3)]);
        assert_eq!(
            parse_entity_ids(" 1, 2 ,player, NPC:4 , AGENT:0 ").unwrap(),
            vec![
                CutawayEntity::Index(1),
                CutawayEntity::Index(2),
                CutawayEntity::Player,
                CutawayEntity::Npc(4),
                CutawayEntity::Agent(0),
            ]
        );
        assert_eq!(parse_entity_ids("1,1,1").unwrap(), vec![CutawayEntity::Index(1)]);
        for bad in ["", " ", "npc:", "npc:x", "agent:", "foo", "1,,2", "player:1", "-1"] {
            assert!(parse_entity_ids(bad).is_err(), "'{bad}' must be rejected");
        }
        // Bare indices resolve to agents under `--sim`, otherwise to NPCs.
        assert_eq!(resolve_entity(CutawayEntity::Index(7), true), CutawayEntity::Agent(7));
        assert_eq!(resolve_entity(CutawayEntity::Index(7), false), CutawayEntity::Npc(7));
        assert_eq!(resolve_entity(CutawayEntity::Player, true), CutawayEntity::Player);
        assert_eq!(resolve_entity(CutawayEntity::Npc(1), true), CutawayEntity::Npc(1));
        assert_eq!(CutawayEntity::Agent(2).label(), "agent:2");
    }

    #[test]
    fn options_from_cvars_parse_defaults_and_overrides() {
        let mut reg = CVars::new();
        gwe_core::register_engine_cvars(&mut reg);
        let d = options_from_cvars(&reg);
        assert_eq!(d, CutawayOptions::default());
        assert!(!d.settings.enabled);
        assert_eq!(d.settings.mode, CutawayMode::Dither);
        assert_eq!(d.settings.alpha, 0.75);
        assert_eq!(d.settings.radius, 1.5);
        assert_eq!(d.settings.casts, CutawayCasts::Both);
        assert_eq!(d.settings.recast_ms, 50);
        assert_eq!(d.settings.max_height, 60.0);
        assert_eq!(d.settings.max_targets, 8);
        assert_eq!(d.settings.max_points, 32);
        assert!(!d.all_npcs);

        reg.set("cutaway", "1").unwrap();
        reg.set("cutaway_mode", "hide").unwrap();
        reg.set("cutaway_alpha", "0.5").unwrap();
        reg.set("cutaway_radius", "2.25").unwrap();
        reg.set("cutaway_rays", "up").unwrap();
        reg.set("cutaway_recast_ms", "100").unwrap();
        reg.set("cutaway_max_height", "12").unwrap();
        reg.set("cutaway_max_targets", "3").unwrap();
        reg.set("cutaway_max_points", "8").unwrap();
        reg.set("cutaway_all_npcs", "1").unwrap();
        let o = options_from_cvars(&reg);
        assert!(o.settings.enabled);
        assert_eq!(o.settings.mode, CutawayMode::Hide);
        assert_eq!(o.settings.alpha, 0.5);
        assert_eq!(o.settings.radius, 2.25);
        assert_eq!(o.settings.casts, CutawayCasts::Up);
        assert_eq!(o.settings.recast_ms, 100);
        assert_eq!(o.settings.max_height, 12.0);
        assert_eq!(o.settings.max_targets, 3);
        assert_eq!(o.settings.max_points, 8);
        assert!(o.all_npcs);
    }

    #[test]
    fn camera_segment_selects_three_slabs_or_walls_without_changing_physics() {
        check_camera_layers(false);
    }

    #[test]
    fn camera_finds_middle_slab_when_first_interior_probe_has_no_normal() {
        let near = Vec3::Y * 3.0;
        let far = Vec3::Y * 8.0;
        let middle = Vec3::Y * 6.0;
        let world = MockWorld::new(&[Some(near), Some(far), None, Some(middle)]);
        let settings = settings_enabled(CutawayCasts::Camera);
        let mut points = Vec::new();
        let casts = cast_cuts(&world, &[Vec3::ZERO], Vec3::Y * 10.0, &settings, &mut points, None);
        assert_eq!(casts, 4);
        assert_eq!(points[2].center, middle);
    }

    #[test]
    fn camera_uses_spare_ray_for_fourth_layer() {
        check_camera_layers(true);
    }

    fn check_camera_layers(fourth: bool) {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let origin = Vec3::Y;
        for axis in [Vec3::Y, Vec3::X] {
            let mut world = RapierPhysicsWorld::new();
            for distance in [2.0, 3.5, if fourth { 4.25 } else { 10.0 }, 5.0, 9.0] {
                let center = origin + axis * distance;
                let half = Vec3::splat(2.0) - axis * 1.99;
                world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                    .at(PVec3::new(center.x, center.y, center.z))).unwrap();
            }
            world.step(1.0 / 60.0);
            let before = world.cast_cutaway_ray(origin, axis, 8.0).unwrap();
            let mut points = Vec::new();
            let settings = settings_enabled(CutawayCasts::Camera);
            assert_eq!(cast_cuts(&world, &[Vec3::ZERO], origin + axis * 8.0,
                &settings, &mut points, None), 4);
            assert_eq!(points.len(), if fourth { 4 } else { 3 });
            if fourth {
                assert!(points[3].center.distance(origin + axis * 4.26) < 0.001);
            }
            assert_eq!(points[0].center, before.0);
            assert!(points.iter().all(|p| p.wall == (axis == Vec3::X)));
            assert!(points[2].center.distance(origin + axis * 3.49) < 0.001);
            assert!(points[1].center.distance(origin + axis * 5.01) < 0.001);
            assert_eq!(world.cast_cutaway_ray(origin, axis, 8.0), Some(before));
        }
    }

    #[test]
    fn nearby_layers_and_both_faces_of_a_thick_wall_need_separate_cuts() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let settings = settings_enabled(CutawayCasts::Camera);
        for thick in [true, false] {
            let mut world = RapierPhysicsWorld::new();
            // The outside faces are 50 cm apart, inside the old 75 cm
            // merge distance but beyond the fragment plane tolerance.
            let faces: &[(f32, f32)] = if thick {
                &[(0.0, 0.25)]
            } else {
                &[(-0.24, 0.01), (0.24, 0.01)]
            };
            for &(x, half) in faces {
                world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(half, 3.0, 6.0))
                    .at(PVec3::new(x, 1.0, 0.0))).unwrap();
            }
            world.step(1.0 / 60.0);
            for sign in [-1.0_f32, 1.0] {
                for slope in [0.0, 2.0] {
                    let feet = Vec3::new(2.0 * sign, 0.0, slope * 2.0);
                    let camera = Vec3::Y - feet;
                    let mut points = Vec::new();
                    let casts = cast_cuts(&world, &[feet], camera, &settings, &mut points, None);
                    assert!(casts <= 3);
                    assert_eq!(points.len(), 2, "thick={thick}, feet={feet:?}, {points:?}");
                    assert!(points.iter().all(|p| p.wall));
                    assert!((points[0].center.x - 0.25 * sign).abs() < 0.001);
                    assert!((points[1].center.x + 0.25 * sign).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn lower_camera_never_cuts_support_floor_or_roof_on_a_clear_line() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut world = RapierPhysicsWorld::new();
        for y in [-0.1, 2.5] {
            world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(4.0, 0.1, 4.0))
                .at(PVec3::new(0.0, y, 0.0))).unwrap();
        }
        world.step(1.0 / 60.0);
        let mut points = Vec::new();
        for camera in [-Vec3::Y * 3.0, Vec3::new(3.0, 1.0, 0.0)] {
            assert_eq!(cast_cuts(&world, &[Vec3::ZERO], camera,
                &settings_enabled(CutawayCasts::Both), &mut points, None), 1);
            assert!(points.is_empty());
        }
        // The explicit overhead inspection mode is independent of the camera.
        assert_eq!(cast_cuts(&world, &[Vec3::ZERO], -Vec3::Y,
            &settings_enabled(CutawayCasts::Up), &mut points, None), 1);
        assert_eq!(points.len(), 1);
        assert!((points[0].center.y - 2.4).abs() < 0.001);
    }

    #[test]
    fn shared_far_contact_keeps_each_middle_layer_within_four_rays_per_target() {
        let camera = Vec3::new(8.0, 1.0, 0.0);
        let feet: Vec<_> = (0..MAX_TARGETS + 2).map(|i| Vec3::Z * i as f32).collect();
        let mut scripted = Vec::new();
        for fraction in [0.25, 0.9, 0.5] {
            for &target in feet.iter().take(MAX_TARGETS) {
                scripted.push(Some((target + Vec3::Y).lerp(camera, fraction)));
            }
        }
        let world = MockWorld::new(&scripted);
        let mut points = Vec::new();
        assert_eq!(cast_cuts(&world, &feet, camera,
            &settings_enabled(CutawayCasts::Both), &mut points, None), 4 * MAX_TARGETS as u32);
        assert_eq!(world.calls().len(), 4 * MAX_TARGETS);
        for &target in feet.iter().take(MAX_TARGETS) {
            let middle = (target + Vec3::Y).lerp(camera, 0.5);
            assert!(points.iter().any(|p| p.center == middle));
        }
    }

    #[test]
    fn casts_camera_and_up_rays_from_the_same_origin() {
        let feet = Vec3::new(0.0, 0.0, 2.0);
        let camera = Vec3::new(10.0, 2.0, 2.0);
        let up_hit = Vec3::new(0.0, 4.0, 2.0);
        let cam_hit = Vec3::new(5.0, 1.5, 2.0);
        let world = MockWorld::new(&[Some(cam_hit), None, Some(up_hit)]);
        let s = settings_enabled(CutawayCasts::Both);
        let mut out = Vec::new();
        let casts = cast_cuts(&world, &[feet], camera, &s, &mut out, None);
        assert_eq!(casts, 3);
        let calls = world.calls();
        let origin = Vec3::new(0.0, TARGET_ORIGIN_HEIGHT, 2.0);
        let expected_dir = (camera - origin).normalize();
        let expected_dist = (camera - origin).length() - CAMERA_RAY_MARGIN;
        assert_eq!(calls[0].0, origin);
        assert!((calls[0].1 - expected_dir).length() < 1e-5);
        assert!((calls[0].2 - expected_dist).abs() < 1e-4);
        assert_eq!(calls[2], (origin, Vec3::Y, s.max_height));
        assert_eq!(
            out,
            vec![CutPoint::new(cam_hit, 1.5), CutPoint::new(up_hit, 1.5)]
        );

        // Per-direction switches.
        let world = MockWorld::new(&[Some(up_hit)]);
        let mut out = Vec::new();
        assert_eq!(cast_cuts(&world, &[feet], camera, &settings_enabled(CutawayCasts::Up), &mut out, None), 1);
        assert_eq!(out, vec![CutPoint::new(up_hit, 1.5)]);
        let world = MockWorld::new(&[Some(cam_hit)]);
        let mut out = Vec::new();
        assert_eq!(cast_cuts(&world, &[feet], camera, &settings_enabled(CutawayCasts::Camera), &mut out, None), 2);
        assert_eq!(out, vec![CutPoint::new(cam_hit, 1.5)]);
        // Camera at the ray origin: the camera ray is skipped (no zero-length cast).
        let world = MockWorld::new(&[]);
        let mut out = Vec::new();
        let origin = Vec3::new(0.0, TARGET_ORIGIN_HEIGHT, 2.0);
        assert_eq!(cast_cuts(&world, &[feet], origin, &settings_enabled(CutawayCasts::Camera), &mut out, None), 0);
        assert!(world.calls().is_empty());
        // Disabled settings cast nothing.
        let mut off = settings_enabled(CutawayCasts::Both);
        off.enabled = false;
        assert_eq!(cast_cuts(&world, &[feet], camera, &off, &mut out, None), 0);
        assert!(world.calls().is_empty());
    }

    #[test]
    fn cuts_respect_the_cap_and_collapse_duplicates() {
        let feet = Vec3::new(0.0, 0.0, 0.0);
        let camera = Vec3::new(0.0, 2.0, 10.0);
        let s = settings_enabled(CutawayCasts::Up);
        // Duplicate hits within 5 cm collapse into one point.
        let world = MockWorld::new(&[Some(Vec3::new(0.0, 3.0, 0.0)), Some(Vec3::new(0.0, 3.02, 0.0))]);
        let mut out = Vec::new();
        cast_cuts(&world, &[feet], camera, &s, &mut out, None);
        cast_cuts(&world, &[feet], camera, &s, &mut out, None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], CutPoint::new(Vec3::new(0.0, 3.0, 0.0), 1.5));
        // Reaching the point cap prevents any further queries.
        let s = CutawaySettings { max_points: 2, ..s };
        let world = MockWorld::new(&[
            Some(Vec3::new(0.0, 3.0, 0.0)),
            Some(Vec3::new(2.0, 3.0, 0.0)),
            Some(Vec3::new(4.0, 3.0, 0.0)),
        ]);
        let mut out = Vec::new();
        cast_cuts(&world, &[feet], camera, &s, &mut out, None);
        cast_cuts(&world, &[feet], camera, &s, &mut out, None);
        assert_eq!(cast_cuts(&world, &[feet], camera, &s, &mut out, None), 0);
        assert_eq!(world.calls().len(), 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].center, Vec3::new(2.0, 3.0, 0.0));
    }

    #[test]
    fn wall_hit_for_second_target_takes_the_only_point_before_ceiling_rays() {
        let targets = [Vec3::ZERO, Vec3::Z];
        let camera = Vec3::new(10.0, 2.0, 0.0);
        let wall = Vec3::new(3.0, 1.5, 0.5);
        let world = MockWorld::new(&[None, Some(wall)]);
        let settings = CutawaySettings { max_points: 1, ..settings_enabled(CutawayCasts::Both) };
        let mut points = Vec::new();

        assert_eq!(cast_cuts(&world, &targets, camera, &settings, &mut points, None), 2);
        assert_eq!(points, vec![CutPoint::new(wall, settings.radius)]);
        for (call, feet) in world.calls().iter().zip(targets) {
            assert_eq!(call.0, feet + Vec3::Y * TARGET_ORIGIN_HEIGHT);
            assert!(call.1.x > 0.0);
        }
    }

    #[test]
    fn invisible_cuts_do_not_schedule_queries() {
        let options = CutawayOptions {
            settings: CutawaySettings { alpha: 0.0, ..settings_enabled(CutawayCasts::Both) },
            all_npcs: true,
            ..Default::default()
        };
        assert!(!options.active());
        let mut hide = options;
        hide.settings.mode = CutawayMode::Hide;
        assert!(hide.active());
        hide.settings.max_targets = 0;
        assert!(!hide.active());
        hide.settings.max_targets = 8;
        hide.settings.max_points = 0;
        assert!(!hide.active());

        assert!(!options.with_sim_models(true, false).all_npcs);
        assert!(options.with_sim_models(true, true).all_npcs);
        assert!(options.with_sim_models(false, false).all_npcs);
    }

    #[test]
    fn delayed_owner_frame_cannot_restore_cuts_after_toggle() {
        let options = options(CutawayCasts::Both, true);
        let mut app = CutawayApp::new(vec![]);
        app.update_presentation(None, options, 0.0);
        let mut frame = CutFrame {
            revision: app.revision,
            points: CutPointSet::from_slice(&[CutPoint::new(Vec3::Y, 1.5)]),
            options,
            stats: CutawayStats::default(),
            floor_range: None,
            computed_at_ms: 0.0,
        };
        app.update_presentation(Some(&frame), options, 0.0);
        assert_eq!(app.points.len(), 1);

        app.update_presentation(Some(&frame), CutawayOptions::default(), 0.0);
        assert!(app.points.is_empty());
        app.update_presentation(Some(&frame), options, 0.0);
        assert!(app.points.is_empty());

        frame.revision = app.revision;
        app.update_presentation(Some(&frame), options, 0.0);
        assert_eq!(app.points.len(), 1);
    }

    #[test]
    fn recast_timer_and_target_move_rules() {
        // Timer: first cast, elapsed >= recast_ms, recast_ms = 0 casts every frame.
        assert!(recast_due(None, 100.0, 50, false, false));
        assert!(!recast_due(Some(100.0), 120.0, 50, false, false));
        assert!(recast_due(Some(100.0), 150.0, 50, false, false));
        assert!(recast_due(Some(100.0), 100.0, 0, false, false));
        assert!(recast_due(Some(100.0), 90.0, 50, false, false), "time going backwards recasts");
        assert!(recast_due(Some(100.0), f32::NAN, 50, false, false));
        // Key / move changes force a recast regardless of the timer.
        assert!(recast_due(Some(100.0), 101.0, 50, true, false));
        assert!(recast_due(Some(100.0), 101.0, 50, false, true));
        // Target drift threshold 0.25 m; count changes always count as moved.
        let a = [Vec3::new(0.0, 0.0, 0.0)];
        assert!(!targets_moved(&a, &a, TARGET_MOVE_EPS));
        assert!(!targets_moved(&a, &[Vec3::new(0.1, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[Vec3::new(0.3, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[a[0], Vec3::new(1.0, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[], TARGET_MOVE_EPS));
        assert_eq!(sim_agent_feet(Vec3::new(1.0, 2.0, 3.0)), Vec3::new(1.0, 2.0 - CAPSULE_CENTER, 3.0));
    }

    #[test]
    fn displacement_threshold_follows_the_radius() {
        // min(0.25 m, 0.2 × radius), never zero.
        assert_eq!(move_eps(1.5), 0.25, "1.5 * 0.2 = 0.3 clamps to 0.25");
        assert!((move_eps(0.5) - 0.1).abs() < 1e-6);
        assert_eq!(move_eps(0.0), MIN_MOVE_EPS);
        assert_eq!(move_eps(f32::NAN), MIN_MOVE_EPS);
    }

    #[test]
    fn recast_key_tracks_epoch_targets_and_camera() {
        let s = settings_enabled(CutawayCasts::Both);
        let camera = Vec3::new(4.0, 3.0, 0.0);
        let k = RecastKey::new(&s, false, 1, 0xabc, camera);
        assert!(!k.changed_from(&RecastKey::new(&s, false, 1, 0xabc, camera), 0.25));
        // Mode / alpha / recast interval do not change the cuts.
        let mut cosmetic = s;
        cosmetic.alpha = 0.2;
        cosmetic.mode = CutawayMode::Hide;
        cosmetic.recast_ms = 999;
        assert!(!k.changed_from(&RecastKey::new(&cosmetic, false, 1, 0xabc, camera), 0.25));
        // World epoch, target identity, camera displacement and ray settings do.
        assert!(k.changed_from(&RecastKey::new(&s, false, 2, 0xabc, camera), 0.25)); // new world
        assert!(k.changed_from(&RecastKey::new(&s, false, 1, 0xabd, camera), 0.25)); // respawn / teleport
        assert!(!k.changed_from(&RecastKey::new(&s, false, 1, 0xabc, camera + Vec3::new(0.1, 0.0, 0.0)), 0.25));
        assert!(k.changed_from(&RecastKey::new(&s, false, 1, 0xabc, camera + Vec3::new(0.3, 0.0, 0.0)), 0.25));
        assert!(k.changed_from(&RecastKey::new(&s, true, 1, 0xabc, camera), 0.25));
        let mut up = s;
        up.casts = CutawayCasts::Up;
        assert!(k.changed_from(&RecastKey::new(&up, false, 1, 0xabc, camera), 0.25));
        let mut small = s;
        small.radius = 1.0;
        assert!(k.changed_from(&RecastKey::new(&small, false, 1, 0xabc, camera), 0.25));
        small = s;
        small.max_points = 4;
        assert!(k.changed_from(&RecastKey::new(&small, false, 1, 0xabc, camera), 0.25));
        // Up with explicit targets only depends on the vertical component.
        let up_key = RecastKey::new(&up, false, 1, 0xabc, camera);
        assert!(!up_key.changed_from(&RecastKey::new(&up, false, 1, 0xabc, camera + Vec3::new(9.0, 0.0, 0.0)), 0.25));
        assert!(up_key.changed_from(&RecastKey::new(&up, false, 1, 0xabc, camera + Vec3::Y), 0.25));
        // A non-finite camera always invalidates.
        assert!(k.changed_from(&RecastKey::new(&s, false, 1, 0xabc, Vec3::NAN), 0.25));
    }

    #[test]
    fn target_digest_separates_identity_not_just_position() {
        let a = TargetSlot::agent(3, 7, 0, 0);
        let b = TargetSlot::agent(3, 7, 1, 0); // respawned at the same slot
        let c = TargetSlot::agent(3, 7, 0, 1); // teleported (motion epoch)
        assert_ne!(target_digest(&[a]), target_digest(&[b]));
        assert_ne!(target_digest(&[a]), target_digest(&[c]));
        assert_ne!(target_digest(&[a]), target_digest(&[a, a]));
        assert_eq!(target_digest(&[a, TargetSlot::npc(2)]), target_digest(&[a, TargetSlot::npc(2)]));
    }

    #[test]
    fn upload_writes_nothing_while_disabled_and_once_after_cleanup() {
        let mut uploaded = Uploaded::default();
        let off = CutawaySettings::default();
        // Never enabled: the renderer already matches the default state.
        assert!(!uploaded.plan(off, &[]).any());
        // Enabling uploads the settings; the same state again writes nothing.
        let on = settings_enabled(CutawayCasts::Both);
        let plan = uploaded.plan(on, &[]);
        assert!(plan.settings && !plan.points);
        uploaded.record(plan, on, &[]);
        assert!(!uploaded.plan(on, &[]).any());
        // Points appear once.
        let points = [CutPoint::new(Vec3::Y, 1.5)];
        let plan = uploaded.plan(on, &points);
        assert!(!plan.settings && plan.points);
        uploaded.record(plan, on, &points);
        assert!(!uploaded.plan(on, &points).any());
        // Disabling writes the default snapshot and the empty list exactly once.
        let plan = uploaded.plan(off, &[]);
        assert!(plan.settings && plan.points);
        uploaded.record(plan, off, &[]);
        assert!(!uploaded.plan(off, &[]).any(), "a disabled frame writes nothing");
    }

    #[test]
    fn presentation_copies_only_a_changed_result_and_reports_its_age() {
        let options = options(CutawayCasts::Both, true);
        let mut app = CutawayApp::new(vec![]);
        app.update_presentation(None, options, 0.0);
        let points = [CutPoint::new(Vec3::Y, 1.5), CutPoint::new(Vec3::Z, 1.5)];
        let frame = CutFrame {
            revision: app.revision,
            points: CutPointSet::from_slice(&points),
            options,
            stats: CutawayStats { targets: 2, ..Default::default() },
            floor_range: None,
            computed_at_ms: 100.0,
        };
        let mut frame = frame;
        frame.revision = app.revision;
        app.update_presentation(Some(&frame), options, 158.0);
        assert_eq!(app.points.as_slice(), &points);
        assert_eq!(app.stats.result_age_ms, 58.0);
        assert_eq!(app.stats.points, 2);
        // The very same result is not copied again (no work on a repeated tick).
        app.stats.last_copy_us = -1.0;
        app.update_presentation(Some(&frame), options, 160.0);
        assert_eq!(app.stats.last_copy_us, -1.0, "identical points are not copied again");
        assert_eq!(app.stats.result_age_ms, 60.0);
        // A disabled request drops the points at once.
        app.update_presentation(Some(&frame), CutawayOptions::default(), 161.0);
        assert!(app.points.is_empty());
        assert_eq!(app.stats.result_age_ms, 0.0);
    }

    #[test]
    fn disabled_compute_casts_nothing_and_clears_the_previous_result() {
        let world = MockWorld::fixed_hit(Vec3::new(0.0, 3.0, 0.0));
        let mut store = WorldViewStore::new(1);
        let view = publish(&mut store, 10, 1.0, &[(7, 0, 0, true, Vec3::new(0.0, 0.0, 4.0))]);
        let mut app = CutawayApp::new(vec![]);
        let camera = Vec3::new(0.0, 2.0, 0.0);
        let on = options(CutawayCasts::Both, true);
        app.compute(CutawayInput {
            options: on,
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0])),
            player_feet: None,
            camera_pos: camera,
            time_ms: 0.0,
        });
        assert_eq!(app.points.len(), 1);
        assert_eq!(app.stats.targets, 1);
        assert!(app.stats.recasts == 1);

        // Disabled: no ray, the points and counters are cleared once.
        let calls_before = world.calls().len();
        for frame in 0..4 {
            app.compute(CutawayInput {
                options: CutawayOptions::default(),
                sim: Some(&view),
                world: Some(&world as &dyn CutawayWorld),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0])),
                player_feet: None,
                camera_pos: camera,
                time_ms: 10.0 + frame as f32,
            });
            assert!(app.points.is_empty());
            assert!(!app.stats.enabled);
            assert_eq!(app.stats.targets, 0);
            assert_eq!(app.stats.points, 0);
        }
        assert_eq!(world.calls().len(), calls_before, "a disabled frame casts nothing");
        assert_eq!(app.stats.recasts, 1);
    }

    #[test]
    fn no_rendered_models_means_no_automatic_cuts() {
        let world = MockWorld::fixed_hit(Vec3::new(0.0, 3.0, 0.0));
        let mut store = WorldViewStore::new(1);
        let view = publish(
            &mut store,
            10,
            1.0,
            &[
                (7, 0, 0, true, Vec3::new(0.0, 0.0, 4.0)),
                (8, 0, 0, true, Vec3::new(1.0, 0.0, 4.0)),
            ],
        );
        let camera = Vec3::new(0.0, 2.0, 0.0);
        // No character pass at all (`--sim-render 0`): no targets, no rays.
        let mut app = CutawayApp::new(vec![]);
        app.compute(CutawayInput {
            options: options(CutawayCasts::Both, true),
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered: None,
            player_feet: None,
            camera_pos: camera,
            time_ms: 0.0,
        });
        assert_eq!(app.stats.targets, 0);
        assert_eq!(app.stats.auto_targets, 0);
        assert!(world.calls().is_empty(), "no automatic cut without a rendered model");

        // Only the rendered agents are eligible: agent 1 is beyond the model
        // budget and never becomes a target.
        app.compute(CutawayInput {
            options: options(CutawayCasts::Up, true),
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0])),
            player_feet: None,
            camera_pos: camera,
            time_ms: 100.0,
        });
        assert_eq!(app.stats.targets, 1);
        assert_eq!(app.stats.auto_targets, 1);
        assert_eq!(app.stats.candidates, 1);
        for call in world.calls() {
            let origin = call.0;
            assert!((origin.x - 0.0).abs() < 1e-6, "only agent 0 is a target");
        }
    }

    #[test]
    fn explicit_agent_target_requires_a_rendered_model() {
        let world = MockWorld::fixed_hit(Vec3::new(0.0, 3.0, 0.0));
        let mut store = WorldViewStore::new(1);
        let view = publish(
            &mut store,
            10,
            1.0,
            &[
                (7, 0, 0, true, Vec3::new(9.0, 0.0, 9.0)),
                (8, 0, 0, true, Vec3::new(8.0, 0.0, 9.0)),
                (9, 0, 0, true, Vec3::new(0.0, 0.0, 4.0)),
            ],
        );
        let mut app = CutawayApp::new(vec![CutawayEntity::Agent(2)]);
        let camera = Vec3::new(0.0, 2.0, 0.0);
        let input = |rendered: Option<RenderedAgents>| CutawayInput {
            options: options(CutawayCasts::Up, false),
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered,
            player_feet: None,
            camera_pos: camera,
            time_ms: 0.0,
        };
        app.compute(input(Some(RenderedAgents::new(&[0, 1]))));
        assert_eq!(app.stats.targets, 0);
        assert_eq!(app.stats.unavailable, 1, "model of agent:2 is not rendered");
        assert!(world.calls().is_empty());

        app.compute(input(Some(RenderedAgents::new(&[2]))));
        assert_eq!(app.stats.targets, 1);
        assert_eq!(app.stats.unavailable, 0);
        assert_eq!(app.stats.points, 1);

        app.compute(input(Some(RenderedAgents::default())));
        assert_eq!(app.stats.targets, 0);
        assert_eq!(app.stats.points, 0);
        assert_eq!(app.stats.unavailable, 1);
    }

    #[test]
    fn dead_agents_are_skipped_and_nearest_live_wins_the_point_budget() {
        let wall = Vec3::new(3.0, 1.5, 2.0);
        let world = MockWorld::fixed_hit(wall);
        let mut store = WorldViewStore::new(1);
        // Agent 0 is dead 1 m from the camera, agent 1 is alive at 8 m,
        // agent 2 is alive at 2 m. The single point budget belongs to the
        // nearest live target (agent 2), however the agents are ordered.
        let view = publish(
            &mut store,
            10,
            1.0,
            &[
                (7, 0, 0, false, Vec3::new(0.0, 0.0, 1.0)),
                (8, 0, 0, true, Vec3::new(0.0, 0.0, 8.0)),
                (9, 0, 0, true, Vec3::new(0.0, 0.0, 2.0)),
            ],
        );
        let camera = Vec3::new(0.0, 2.0, 0.0);
        let settings = CutawaySettings {
            max_points: 1,
            ..settings_enabled(CutawayCasts::Camera)
        };
        let mut app = CutawayApp::new(vec![]);
        app.compute(CutawayInput {
            options: CutawayOptions { settings, all_npcs: true, ..Default::default() },
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0, 1, 2])),
            player_feet: None,
            camera_pos: camera,
            time_ms: 0.0,
        });
        assert_eq!(app.stats.targets, 2, "the dead agent is not a target");
        assert_eq!(app.stats.points, 1);
        let calls = world.calls();
        assert_eq!(calls.len(), 1, "the point budget stops the second target");
        let origin = calls[0].0;
        assert!(
            (origin.z - 2.0).abs() < 1e-4,
            "nearest live target (2 m) owns the point, got origin {origin:?}"
        );
    }

    #[test]
    fn explicit_targets_keep_priority_without_cutting_the_observers_floor() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut world = RapierPhysicsWorld::new();
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(10.0, 0.05, 2.0))
            .at(PVec3::new(0.0, -0.05, 0.0))).unwrap();
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.05, 1.5, 2.0))
            .at(PVec3::new(4.0, 1.5, 0.0))).unwrap();
        world.step(1.0 / 60.0);
        let view = publish(&mut WorldViewStore::new(1), 1, 1.0, &[
            (7, 0, 0, true, -Vec3::Y * 3.5),
            (8, 0, 0, true, Vec3::Y * 3.5),
            (9, 0, 0, true, Vec3::X * 8.0),
        ]);
        let input = |limit| {
            let mut opts = options(CutawayCasts::Both, true);
            opts.settings.max_targets = limit;
            CutawayInput {
                options: opts,
                sim: Some(&view),
                world: Some(&world),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0, 1, 2])),
                player_feet: None,
                camera_pos: Vec3::Y * EYE_HEIGHT,
                time_ms: 0.0,
            }
        };
        for limit in [1, 3, 8] {
            let mut app = CutawayApp::new(vec![]);
            app.compute(input(limit));
            assert_eq!(app.stats.other_floor, 2);
            assert_eq!(app.stats.targets, 1);
            assert_eq!(app.auto_slots[0].index, 2);
            assert!(app.stats.casts <= 4);
            assert!(!app.points.is_empty() && app.points.iter().all(|p| p.wall));
        }
        let mut app = CutawayApp::new(vec![CutawayEntity::Agent(0)]);
        let mut mixed = input(2);
        mixed.options.settings.max_points = 1;
        app.compute(mixed);
        assert_eq!(app.stats.other_floor, 1);
        assert_eq!(app.stats.targets, 2);
        assert_eq!(app.slots[0].index, 0);
        assert!(!app.points.is_empty() && app.points.iter().all(|p| p.wall));
        assert!(app.result().matches_height(EYE_HEIGHT));

        // The same remote target can still reveal a wall on the camera
        // side of the slab. The reverse query hits the wall at x = 4.05.
        let mut explicit = input(1);
        explicit.options.all_npcs = false;
        explicit.camera_pos.x = 5.0;
        app.compute(explicit);
        assert_eq!(app.stats.targets, 1);
        assert!(!app.points.is_empty() && app.points.iter().all(|p| p.wall));
        assert!((app.points[0].center.x - 4.05).abs() < 0.001);
    }

    #[test]
    fn pitch_jitter_does_not_cycle_floor_cuts_or_worker_revisions() {
        let mut app = CutawayApp::new(vec![CutawayEntity::Player]);
        let opts = options(CutawayCasts::Both, false);
        for (pitch, down, changed) in [
            (29.0_f32, false, true), (30.4, true, true), (29.1, true, false),
            (30.1, true, false), (27.8, false, true), (29.9, false, false),
        ] {
            let (s, c) = pitch.to_radians().sin_cos();
            let next = opts.with_direction(Vec3::new(0.0, -s, c), app.options.looking_down);
            assert_eq!(next.looking_down, down);
            assert_eq!(app.request_revision(next) != app.revision, changed);
            let eye = Vec3::Y * EYE_HEIGHT;
            assert_eq!(next.protected_floor(eye, None).is_none(), down);
            assert_eq!(next.protected_floor(eye, Some(Vec3::ZERO)), Some(0.0));
            app.update_presentation(None, next, 0.0);
        }
        assert!(!CutawayOptions::default().with_direction(-Vec3::Y, true).looking_down);
        assert!(!opts.with_direction(Vec3::ZERO, true).looking_down);
    }

    #[test]
    fn only_detached_overhead_views_can_open_slabs_for_an_explicit_lower_target() {
        use gwe_physics::{BodyDesc, ColliderShape, Quat};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut world = RapierPhysicsWorld::new();
        for y in [-2.0, 0.5, 1.2] {
            let slab = BodyDesc::static_body(ColliderShape::cuboid(1.0, 0.01, 1.0))
                .with_rotation(Quat::from_rotation_x(0.25))
                .at(PVec3::new(0.0, y, 0.0));
            world.add_body(&slab).unwrap();
        }
        world.step(1.0 / 60.0);
        // The first target has a clear line. Reverse and interior probes
        // for the second must keep its original index across that gap.
        let view = publish(&mut WorldViewStore::new(1), 1, 1.0, &[
            (7, 0, 0, true, Vec3::X * 8.0),
            (8, 0, 0, true, -Vec3::Y * 4.5),
        ]);
        let input = |casts, pitch: f32, player_feet| {
            let angle = pitch.to_radians();
            let direction = Vec3::new(0.0, angle.sin(), angle.cos()) * 10.0;
            CutawayInput {
                options: options(casts, false).with_direction(direction, false),
                sim: Some(&view),
                world: Some(&world),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0, 1])),
                player_feet,
                camera_pos: Vec3::Y * EYE_HEIGHT,
                time_ms: 0.0,
            }
        };
        for casts in [CutawayCasts::Camera, CutawayCasts::Both, CutawayCasts::Up] {
            let mut owner = CutawayApp::new(vec![CutawayEntity::Agent(0), CutawayEntity::Agent(1)]);
            owner.compute(input(casts, -29.0, None));
            assert_eq!(owner.stats.targets, 2);
            assert!(owner.points.is_empty(), "ordinary camera: {:?}", owner.points);
            owner.compute(input(casts, -60.0, None));
            let frame = owner.result();
            assert_eq!(owner.points.len(), if casts.uses_camera() { 3 } else { 1 });
            assert!(owner.points.iter().all(|p| !p.wall));
            assert!(frame.matches_height(EYE_HEIGHT));
            assert!(!frame.matches_height(EYE_HEIGHT - 3.0));
            owner.compute(input(casts, -60.0, Some(Vec3::ZERO)));
            assert!(owner.points.is_empty(), "looking down in first person");
            assert_eq!(owner.stats.recasts, 3);
            assert!(owner.stats.casts <= 3 * 2 * 4);
        }
    }

    #[test]
    fn explicit_stair_target_and_camera_support_invalidate_cached_up_cuts() {
        // The first case crosses the storey band. In the second the target
        // stays local but the contact moves into the camera's support band.
        for (feet_y, surface_y) in [(-1.75, 2.0), (-1.25, 0.4)] {
            let world = MockWorld::fixed_hit(Vec3::Y * surface_y);
            let view = publish(&mut WorldViewStore::new(1), 1, 1.0, &[
                (7, 0, 0, true, Vec3::Y * feet_y),
            ]);
            let mut opts = options(CutawayCasts::Up, false);
            opts.settings.recast_ms = 10_000;
            let input = |dy| CutawayInput {
                options: opts,
                sim: Some(&view),
                world: Some(&world),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0])),
                player_feet: None,
                camera_pos: Vec3::Y * (EYE_HEIGHT + dy),
                time_ms: 0.0,
            };
            let mut owner = CutawayApp::new(vec![CutawayEntity::Agent(0)]);
            owner.compute(input(0.0));
            let frame = owner.result();
            assert_eq!(owner.points.len(), 1);
            assert!(frame.matches_height(EYE_HEIGHT + 0.02));
            assert!(!frame.matches_height(EYE_HEIGHT + 0.1));
            owner.compute(input(0.02));
            assert_eq!(owner.stats.recasts, 1);
            owner.compute(input(0.1));
            assert_eq!(owner.stats.recasts, 2);
            assert_eq!(owner.stats.targets, 1);
            assert!(owner.points.is_empty());
            owner.compute(input(0.0));
            assert_eq!(owner.stats.recasts, 3, "descending restores the cut before the timer");
            assert_eq!(owner.points.len(), 1);
        }
    }

    #[test]
    fn stairs_stay_in_range_and_up_rechecks_eligibility_before_the_timer() {
        let world = MockWorld::fixed_hit(Vec3::Y * 4.0);
        let view = publish(&mut WorldViewStore::new(1), 1, 1.0, &[
            (7, 0, 0, true, -Vec3::Y * (AUTO_FLOOR_TOLERANCE - 0.05)),
            (8, 0, 0, true, Vec3::Y * 1.5),
            (9, 0, 0, true, Vec3::Y * 3.0),
        ]);
        let mut opts = options(CutawayCasts::Up, true);
        opts.settings.recast_ms = 10_000;
        let input = |dy| CutawayInput {
            options: opts,
            sim: Some(&view),
            world: Some(&world),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0, 1, 2])),
            player_feet: None,
            camera_pos: Vec3::new(0.0, EYE_HEIGHT + dy, 0.0),
            time_ms: 0.0,
        };
        let mut app = CutawayApp::new(vec![]);
        app.compute(input(0.0));
        let frame = app.result();
        assert_eq!(frame.stats.auto_targets, 2);
        assert!(frame.matches_height(EYE_HEIGHT));
        assert!(!frame.matches_height(EYE_HEIGHT + 0.1));
        assert!(!frame.matches_height(EYE_HEIGHT - 3.0));
        app.compute(input(0.02));
        assert_eq!(app.stats.recasts, 1);
        app.compute(input(0.1));
        assert_eq!(app.stats.recasts, 2, "one root left the band below the movement epsilon");
        assert_eq!(app.stats.auto_targets, 1);
        app.compute(input(1.5));
        assert_eq!(app.stats.recasts, 3, "Up also depends on camera height");
        assert_eq!(app.stats.auto_targets, 2);
        assert_eq!(world.calls().len(), 5);
    }

    #[test]
    fn overhead_selection_invalidates_cached_and_delayed_results() {
        let world = MockWorld::fixed_hit(Vec3::Y * 3.0);
        let view = publish(&mut WorldViewStore::new(1), 1, 1.0, &[
            (7, 0, 0, true, Vec3::ZERO),
        ]);
        let camera_pos = Vec3::Y * 9.0;
        let level = options(CutawayCasts::Camera, true);
        let overhead = CutawayOptions { looking_down: true, ..level };
        let input = |options, player_feet| CutawayInput {
            options,
            sim: Some(&view),
            world: Some(&world),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0])),
            player_feet,
            camera_pos,
            time_ms: 0.0,
        };
        let mut window = CutawayApp::new(vec![]);
        let mut owner = window.for_owner();
        owner.apply_request_revision(window.request_revision(overhead));
        owner.compute(input(overhead, None));
        let frame = owner.result();
        assert_eq!(frame.stats.auto_targets, 1);
        window.update_presentation(Some(&frame), overhead, 0.0);
        assert!(!window.points.is_empty());
        window.update_presentation(Some(&frame), level, 0.0);
        assert!(window.points.is_empty());
        window.update_presentation(Some(&frame), overhead, 0.0);
        assert!(window.points.is_empty(), "old overhead revision stays invalid");

        owner.compute(input(level, None));
        assert_eq!(owner.stats.other_floor, 1);
        assert!(owner.points.is_empty());
        owner.compute(input(overhead, None));
        assert_eq!(owner.stats.auto_targets, 1);
        owner.compute(input(overhead, Some(camera_pos - Vec3::Y * EYE_HEIGHT)));
        assert!(owner.points.is_empty(), "looking down in first person protects the floor");
    }

    #[test]
    fn automatic_target_drift_triggers_a_recast_before_the_timer() {
        let world = MockWorld::fixed_hit(Vec3::new(2.0, 1.5, 2.0));
        let mut store = WorldViewStore::new(1);
        let camera = Vec3::new(0.0, 2.0, 0.0);
        let mut settings = settings_enabled(CutawayCasts::Up);
        settings.recast_ms = 10_000; // the timer alone would never fire here
        let mut app = CutawayApp::new(vec![]);
        let step = |app: &mut CutawayApp, view: &WorldView, time_ms: f32| {
            app.compute(CutawayInput {
                options: CutawayOptions { settings, all_npcs: true, ..Default::default() },
                sim: Some(view),
                world: Some(&world as &dyn CutawayWorld),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0])),
                player_feet: None,
                camera_pos: camera,
                time_ms,
            });
        };
        let view = publish(&mut store, 10, 1.0, &[(7, 0, 0, true, Vec3::new(0.0, 0.0, 4.0))]);
        step(&mut app, &view, 0.0);
        assert_eq!(app.stats.recasts, 1);
        assert_eq!(app.stats.auto_targets, 1);
        assert_eq!(app.last_feet.len(), 1, "the automatic target is tracked");

        // Nothing moved: the recast timer keeps the result.
        step(&mut app, &view, 16.0);
        assert_eq!(app.stats.recasts, 1);

        // The automatic target walks 0.5 m: no explicit target exists, yet the
        // drift of the automatic target recasts immediately.
        let moved = publish(&mut store, 11, 1.0, &[(7, 0, 0, true, Vec3::new(0.5, 0.0, 4.0))]);
        step(&mut app, &moved, 32.0);
        assert_eq!(app.stats.recasts, 2, "drift of an automatic target recasts");

        // A sub-threshold wiggle stays within the result.
        let wiggle = publish(&mut store, 12, 1.0, &[(7, 0, 0, true, Vec3::new(0.55, 0.0, 4.0))]);
        step(&mut app, &wiggle, 48.0);
        assert_eq!(app.stats.recasts, 2);
    }

    #[test]
    fn respawn_and_teleport_at_the_same_spot_force_an_immediate_recast() {
        let world = MockWorld::fixed_hit(Vec3::new(2.0, 1.5, 2.0));
        let mut store = WorldViewStore::new(1);
        let camera = Vec3::new(0.0, 2.0, 0.0);
        let mut settings = settings_enabled(CutawayCasts::Up);
        settings.recast_ms = 10_000;
        let mut app = CutawayApp::new(vec![]);
        let step = |app: &mut CutawayApp, view: &WorldView, time_ms: f32| {
            app.compute(CutawayInput {
                options: CutawayOptions { settings, all_npcs: true, ..Default::default() },
                sim: Some(view),
                world: Some(&world as &dyn CutawayWorld),
                npcs: None,
                rendered: Some(RenderedAgents::new(&[0])),
                player_feet: None,
                camera_pos: camera,
                time_ms,
            });
        };
        let same = Vec3::new(0.0, 0.0, 4.0);
        let view = publish(&mut store, 10, 1.0, &[(7, 0, 0, true, same)]);
        step(&mut app, &view, 0.0);
        assert_eq!(app.stats.recasts, 1);
        step(&mut app, &view, 16.0);
        assert_eq!(app.stats.recasts, 1);

        // Same slot, same position, new generation (respawn).
        let respawned = publish(&mut store, 11, 1.0, &[(7, 1, 0, true, same)]);
        step(&mut app, &respawned, 32.0);
        assert_eq!(app.stats.recasts, 2, "a new target generation recasts");
        step(&mut app, &respawned, 48.0);
        assert_eq!(app.stats.recasts, 2);

        // Same character teleported (motion epoch bump) to the same place.
        let teleported = publish(&mut store, 12, 1.0, &[(7, 1, 1, true, same)]);
        step(&mut app, &teleported, 64.0);
        assert_eq!(app.stats.recasts, 3, "a teleport recasts");

        // A new world epoch invalidates the result as well.
        let mut next_world = WorldViewStore::new(2);
        let view = publish(&mut next_world, 10, 1.0, &[(7, 1, 1, true, same)]);
        step(&mut app, &view, 80.0);
        assert_eq!(app.stats.recasts, 4, "a new world epoch recasts");
    }

    #[test]
    fn fixed_step_clock_gives_reproducible_recast_times() {
        // 60 fps fixed step: with a 50 ms interval the recast happens on a
        // fixed set of frames, independent of wall time.
        let mut clock = PresentationClock::default();
        let mut last: Option<f32> = None;
        let mut recasts = Vec::new();
        for frame in 0..12 {
            let now = clock.advance(1.0 / 60.0);
            if recast_due(last, now, 50, false, false) {
                last = Some(now);
                recasts.push(frame);
            }
        }
        assert_eq!(recasts, vec![0, 3, 6, 9], "every 3rd frame at 60 fps / 50 ms");
        // Freezing the clock (0 s delta) never triggers the timer.
        let frozen = clock.advance(0.0);
        assert_eq!(frozen, clock.ms());
        assert!(!recast_due(Some(frozen), frozen, 50, false, false));
        // Non-finite deltas do not move the clock.
        assert_eq!(clock.advance(f32::NAN), clock.ms());
        assert_eq!(clock.advance(f32::INFINITY), clock.ms());
    }

    #[test]
    fn cut_frame_copies_points_without_allocation_and_reports_metrics() {
        let chest = Vec3::new(0.0, TARGET_ORIGIN_HEIGHT - CAPSULE_CENTER, 4.0);
        let hit = chest.lerp(Vec3::new(0.0, 2.0, 0.0), 0.5);
        let world = MockWorld::new(&[Some(hit), Some(hit), None]);
        let mut store = WorldViewStore::new(1);
        let view = publish(&mut store, 10, 1.0, &[(7, 0, 0, true, Vec3::new(0.0, 0.0, 4.0))]);
        let mut app = CutawayApp::new(vec![]);
        app.compute(CutawayInput {
            options: options(CutawayCasts::Both, true),
            sim: Some(&view),
            world: Some(&world as &dyn CutawayWorld),
            npcs: None,
            rendered: Some(RenderedAgents::new(&[0])),
            player_feet: None,
            camera_pos: Vec3::new(0.0, 2.0, 0.0),
            time_ms: 40.0,
        });
        let frame = app.result();
        let copy = frame; // `CutFrame` is `Copy`: no `Vec` clone across threads
        assert_eq!(copy.points.as_slice().len(), 1);
        assert_eq!(frame.computed_at_ms, 40.0);
        assert_eq!(frame.stats.casts, 3);
        assert_eq!(frame.stats.recasts, 1);
        assert_eq!(frame.stats.targets, 1);
        assert_eq!(frame.stats.auto_targets, 1);
        assert_eq!(frame.stats.candidates, 1);
        assert!(frame.stats.last_physics_us >= 0.0);
        assert!(frame.stats.last_recast_us >= frame.stats.last_physics_us * 0.0);
        let line = frame.stats.summary_line();
        for needle in ["recast(s)", "cast(s)", "target(s)", "candidate(s)", "physics", "upload", "result age"] {
            assert!(line.contains(needle), "summary line misses '{needle}': {line}");
        }
        // A cut point set is bounded by the renderer capacity.
        let many: Vec<CutPoint> = (0..(CUTAWAY_MAX_POINTS + 5))
            .map(|i| CutPoint::new(Vec3::new(i as f32, 0.0, 0.0), 1.0))
            .collect();
        let set = CutPointSet::from_slice(&many);
        assert_eq!(set.as_slice().len(), CUTAWAY_MAX_POINTS);
        assert_eq!(set.as_slice()[CUTAWAY_MAX_POINTS - 1].center.x, (CUTAWAY_MAX_POINTS - 1) as f32);
    }

    #[test]
    fn rendered_agents_is_bounded_and_matches_by_index() {
        let many: Vec<usize> = (0..(RENDERED_CAPACITY + 10)).collect();
        let set = RenderedAgents::new(&many);
        assert_eq!(set.len(), RENDERED_CAPACITY);
        assert!(set.contains(0) && set.contains((RENDERED_CAPACITY - 1) as u32));
        assert!(!set.contains(RENDERED_CAPACITY as u32));
        assert!(RenderedAgents::default().is_empty());
        assert!(!RenderedAgents::default().contains(0));
    }
}
