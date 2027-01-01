//! Rapier 3D backend for the [`gwe_physics`] contract (spike S4).
//!
//! Implements [`PhysicsWorld`] on top of `rapier3d` 0.36 (glam-based math, BVH broad-phase):
//!
//! * rigid bodies (`RigidBodySet`) with capsule / box / sphere / triangle-mesh colliders;
//! * character controllers for NPCs and the player in two flavours (see
//!   [`ControllerMode`]): [`ControllerMode::Full`] maps the contract 1:1 onto Rapier's
//!   `KinematicCharacterController`, [`ControllerMode::Fast`] is a ray-based controller that
//!   resolves one move with a handful of rays instead of dozens of shape casts;
//! * batched character movement (`move_characters_batch`) that resolves independent moves
//!   against the read-only query structures in parallel;
//! * scene queries through `BroadPhaseBvh::as_query_pipeline` (ray casts, sphere overlaps);
//! * joints ([`JointDesc`]) for ragdolls — an extension on top of the contract, since the
//!   contract does not (yet) expose constraints;
//! * profiling zones through `gwe-profiler` (a single branch per zone when the profiler is
//!   off): `phys/step`, `phys/build_trimesh` (trimesh collider construction in `add_body`),
//!   `phys/character_move`, `phys/characters_batch` (the whole batch, not per character),
//!   `phys/raycast` (one per ray cast), `phys/overlap` and `phys/capsule_sweep`
//!   (the additive player-capsule clearance query of the step assist).
//!
//! Coordinates: every [`PhysicsWorld`] method takes/returns [`gwe_physics`] value types;
//! the adapter converts to/from rapier's glam-based `Vector`/`Rotation`/`Pose`.
//!
//! Threading: enable the default `parallel` feature to let Rapier use rayon for its
//! island solver and broad-phase. Independently of that feature, `parallel` also enables
//! rayon for [`PhysicsWorld::move_characters_batch`] — a batch resolves the same way with
//! any number of threads (each character only reads the world and mutates its own state).

#[cfg(all(windows, feature = "parallel"))]
mod worker_dispatch;
mod character_scene;
mod liquid_props;
pub use character_scene::CharacterScene;

use std::collections::HashMap;
use std::sync::Arc;

use gwe_physics::{
    BodyDesc, BodyId, BodyKind, Capabilities, CharacterControllerDesc, CharacterId,
    CharacterMoveOutcome, CharacterMoveRequest, CharacterResumeState, CharacterState, ColliderShape,
    ControllerMode, MoveCollision, MoveResult, PhysicsError, PhysicsWorld, Quat, RaycastResult,
    Transform, Vec3, Velocity, WorldStats, BATCH_MAX_COLLISIONS,
};
use rapier3d::dynamics::{RigidBody, RigidBodyType};
use rapier3d::control::{CharacterAutostep, CharacterLength, KinematicCharacterController};
use rapier3d::parry::query::{QueryDispatcher, Ray, RayIntersection, ShapeCastOptions};
use rapier3d::prelude::{
    Ball, BroadPhaseBvh, CCDSolver, Capsule, Collider, ColliderBuilder, ColliderHandle,
    ColliderSet, FixedJointBuilder, Group, ImpulseJointSet, IntegrationParameters, InteractionGroups,
    InteractionTestMode, IslandManager,
    MultibodyJointSet, NarrowPhase, PhysicsPipeline, Pose, QueryFilter, QueryPipeline,
    RevoluteJointBuilder, RigidBodyBuilder, RigidBodyHandle, RigidBodySet, Rotation, SoftBodySet,
    SharedShape, SphericalJointBuilder, Vector,
};

// Static level colliders retain Rapier's all-groups default so that both
// gameplay and cosmetic dynamics contact the level.
const GAMEPLAY_GROUPS: InteractionGroups =
    InteractionGroups::new(Group::GROUP_1, Group::GROUP_1, InteractionTestMode::And);
const COSMETIC_GROUPS: InteractionGroups =
    InteractionGroups::new(Group::GROUP_32, Group::GROUP_32, InteractionTestMode::And);

// ---------------------------------------------------------------------------
// Math conversions between the contract types and Rapier (glam) types.
// ---------------------------------------------------------------------------

#[inline]
fn to_vec(v: Vec3) -> Vector {
    Vector::new(v.x, v.y, v.z)
}

#[inline]
fn from_vec(v: Vector) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
fn from_rot(q: Rotation) -> Quat {
    Quat::new(q.x, q.y, q.z, q.w)
}

/// Smallest squared length accepted for a rotation quaternion or a direction axis.
///
/// Rejects zero and subnormal/underflowing inputs (`len_sq` of `1e-30` components is `0`);
/// computing the square in `f32` also rejects finite components large enough to overflow
/// (`1e30`). Valid scaled values (e.g. a quaternion of length 2) stay well above this bound.
const MIN_NORM_LEN_SQ: f32 = f32::MIN_POSITIVE;

/// Validates and normalizes an input rotation quaternion (plan 55 R1).
///
/// A zero, tiny or overflowing quaternion (or one with non-finite components) is rejected
/// with a diagnostic instead of reaching Rapier and normalizing to NaN. The normalized
/// result is checked to be finite and unit-length. Does not touch any world state.
fn checked_rotation(q: Quat) -> Result<Rotation, PhysicsError> {
    if !q.is_finite() {
        return Err(PhysicsError::InvalidArgument("rotation must be finite"));
    }
    let len_sq = q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w;
    if !len_sq.is_finite() {
        return Err(PhysicsError::InvalidArgument("rotation length overflows"));
    }
    if len_sq < MIN_NORM_LEN_SQ {
        return Err(PhysicsError::InvalidArgument(
            "rotation length is zero or too small",
        ));
    }
    let inv = 1.0 / len_sq.sqrt();
    let rot = Rotation::from_xyzw(q.x * inv, q.y * inv, q.z * inv, q.w * inv);
    if !rot.is_finite() || (rot.length_squared() - 1.0).abs() > 1.0e-3 {
        return Err(PhysicsError::InvalidArgument(
            "rotation could not be normalized",
        ));
    }
    Ok(rot)
}

/// Validates a transform and converts it into a Rapier pose before any mutation (plan 55 R1).
#[inline]
fn checked_pose(t: Transform) -> Result<Pose, PhysicsError> {
    if !t.position.is_finite() {
        return Err(PhysicsError::InvalidArgument(
            "transform position must be finite",
        ));
    }
    Ok(Pose::from_parts(to_vec(t.position), checked_rotation(t.rotation)?))
}

/// Validates and normalizes a revolute joint axis (plan 55 R1).
fn checked_axis(axis: Vec3) -> Result<Vector, PhysicsError> {
    if !axis.is_finite() {
        return Err(PhysicsError::InvalidArgument("revolute axis must be finite"));
    }
    let len_sq = axis.length_squared();
    if !len_sq.is_finite() {
        return Err(PhysicsError::InvalidArgument(
            "revolute axis length overflows",
        ));
    }
    if len_sq < MIN_NORM_LEN_SQ {
        return Err(PhysicsError::InvalidArgument("revolute axis must be non-zero"));
    }
    let inv = 1.0 / len_sq.sqrt();
    let unit = to_vec(axis) * inv;
    if !unit.is_finite() || (unit.length_squared() - 1.0).abs() > 1.0e-3 {
        return Err(PhysicsError::InvalidArgument(
            "revolute axis could not be normalized",
        ));
    }
    Ok(unit)
}

/// Validates a joint anchor (local frame point) before it reaches the solver (plan 55 R1).
#[inline]
fn checked_anchor(anchor: Vec3) -> Result<Vector, PhysicsError> {
    if !anchor.is_finite() {
        return Err(PhysicsError::InvalidArgument("joint anchors must be finite"));
    }
    Ok(to_vec(anchor))
}

/// Builds a Rapier collider builder from a contract shape and material.
fn build_collider(desc: &BodyDesc) -> Result<ColliderBuilder, PhysicsError> {
    let mut builder = match &desc.shape {
        ColliderShape::Capsule { half_height, radius } => {
            ColliderBuilder::capsule_y(*half_height, *radius)
        }
        ColliderShape::Box { half_extents } => {
            ColliderBuilder::cuboid(half_extents.x, half_extents.y, half_extents.z)
        }
        ColliderShape::Sphere { radius } => ColliderBuilder::ball(*radius),
        ColliderShape::Trimesh { vertices, indices } => {
            let _zone = gwe_profiler::zone!("phys/build_trimesh");
            let verts: Vec<Vector> = vertices.iter().map(|v| to_vec(*v)).collect();
            ColliderBuilder::trimesh(verts, indices.clone()).map_err(|_| {
                PhysicsError::InvalidShape("trimesh rejected by backend (degenerate mesh)")
            })?
        }
    };
    builder = builder
        .friction(desc.friction)
        .restitution(desc.restitution)
        .sensor(desc.sensor);
    if let Some(mass) = desc.mass {
        builder = builder.mass(mass);
    }
    Ok(builder)
}

/// Identifier of a joint created by [`RapierPhysicsWorld::add_joint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JointId(pub u32);

/// Constraint kind for [`JointDesc`]. Anchors are local to the respective body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JointKind {
    /// Ball joint (3 rotational DOF), e.g. neck, shoulders, spine.
    Spherical {
        anchor1: Vec3,
        anchor2: Vec3,
    },
    /// Hinge joint around a local `axis` (same axis in both bodies), optional angle limits (rad).
    Revolute {
        axis: Vec3,
        anchor1: Vec3,
        anchor2: Vec3,
        limits: Option<[f32; 2]>,
    },
    /// Rigid weld.
    Fixed {
        anchor1: Vec3,
        anchor2: Vec3,
    },
}

/// Descriptor of a constraint between two bodies (ragdolls, hinges, ...).
///
/// This is a backend extension (`gwe-physics-rapier`), not part of the `gwe-physics`
/// contract yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JointDesc {
    pub body1: BodyId,
    pub body2: BodyId,
    pub kind: JointKind,
}

/// Returns the id of a joint created by [`RapierPhysicsWorld::add_joint`].
impl JointId {
    pub const fn raw(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy)]
struct BodyEntry {
    handle: RigidBodyHandle,
    collider: ColliderHandle,
    kind: BodyKind,
}

struct CharacterEntry {
    desc: CharacterControllerDesc,
    controller: KinematicCharacterController,
    shape: Capsule,
    up: Vector,
    position: Vector,
    velocity: Vector,
    vertical_velocity: f32,
    grounded: bool,
    sliding: bool,
    body: RigidBodyHandle,
    collider: ColliderHandle,
    // Deduplicate single moves and corrections until the next successful step.
    edited_step: u64,
    /// Height along `up` of the support surface the capsule last stood on (only while
    /// grounded; `None` when airborne, freshly created or restored from a snapshot).
    support_y: Option<f32>,
}

impl CharacterEntry {
    /// Read-only view of the character needed to resolve one move.
    fn setup(&self) -> CharSetup<'_> {
        CharSetup {
            desc: &self.desc,
            kcc: &self.controller,
            shape: &self.shape,
            up: self.up,
            body: self.body,
        }
    }

    /// Snapshot of the mutable movement state.
    fn state(&self) -> CharMoveState {
        CharMoveState {
            position: self.position,
            vertical_velocity: self.vertical_velocity,
            grounded: self.grounded,
            support_y: self.support_y,
        }
    }

    /// Writes the resolved move back into the entry.
    fn apply(&mut self, computed: &BatchMove) {
        self.position = computed.position;
        self.velocity = computed.velocity;
        self.vertical_velocity = computed.vertical_velocity;
        self.grounded = computed.grounded;
        self.sliding = computed.sliding_down_slope;
        self.support_y = computed.support_y;
    }
}

/// Per-character mutable movement state (everything a move reads and writes).
#[derive(Debug, Clone, Copy)]
struct CharMoveState {
    position: Vector,
    vertical_velocity: f32,
    grounded: bool,
    /// Support height from the previous tick (see [`CharacterEntry::support_y`]).
    support_y: Option<f32>,
}

/// Read-only per-character data needed to resolve a move.
struct CharSetup<'a> {
    desc: &'a CharacterControllerDesc,
    kcc: &'a KinematicCharacterController,
    shape: &'a Capsule,
    up: Vector,
    body: RigidBodyHandle,
}

/// Collision collector: either unbounded (single `move_character` call, returns the full
/// list) or bounded to [`BATCH_MAX_COLLISIONS`] inline slots plus a total counter (batch).
struct CollisionLog {
    full: Option<Vec<MoveCollision>>,
    inline: [MoveCollision; BATCH_MAX_COLLISIONS],
    count: u32,
}

impl CollisionLog {
    fn bounded() -> Self {
        Self {
            full: None,
            inline: [MoveCollision::NONE; BATCH_MAX_COLLISIONS],
            count: 0,
        }
    }

    fn unbounded() -> Self {
        Self {
            full: Some(Vec::new()),
            inline: [MoveCollision::NONE; BATCH_MAX_COLLISIONS],
            count: 0,
        }
    }

    #[inline]
    fn push(&mut self, collision: MoveCollision) {
        if let Some(list) = self.full.as_mut() {
            list.push(collision);
        } else if (self.count as usize) < BATCH_MAX_COLLISIONS {
            self.inline[self.count as usize] = collision;
        }
        self.count = self.count.saturating_add(1);
    }
}

/// Result of resolving one character move, independent of the world state.
struct MoveComputation {
    position: Vector,
    /// Requested velocity (horizontal + integrated vertical), stored on the character.
    velocity: Vector,
    translation: Vector,
    vertical_velocity: f32,
    grounded: bool,
    sliding_down_slope: bool,
    /// Support height reached this tick (see [`CharacterEntry::support_y`]).
    support_y: Option<f32>,
    log: CollisionLog,
}

// The owner only needs controller state and a possible body write. The
// large inline collision array goes straight to the caller's row.
struct BatchMove {
    position: Vector,
    velocity: Vector,
    vertical_velocity: f32,
    support_y: Option<f32>,
    grounded: bool,
    sliding_down_slope: bool,
    target: Option<RigidBodyHandle>,
    cached: Option<CachedMove>,
    reused: bool,
    walk_reused: bool,
}

// Fast queries ignore characters on immutable indexed terrain.
// A contact correction can bring the capsule back to the exact start of
// the previous move. Reuse that query only for identical input bits.
struct CachedMove {
    spawned: bool,
    rest_dy: Option<f32>,
    start: Vector,
    desired: Vector,
    id: CharacterId,
    dt: f32,
    translation: Vector,
}

fn same_pose(entry: &CharacterEntry, position: Vector, support: Option<f32>) -> bool {
    entry.position.to_array().map(f32::to_bits) == position.to_array().map(f32::to_bits)
        && entry.support_y.map(f32::to_bits) == support.map(f32::to_bits)
}

impl BatchMove {
    #[inline]
    fn new(result: &MoveComputation, target: Option<RigidBodyHandle>) -> Self {
        Self {
            position: result.position,
            velocity: result.velocity,
            vertical_velocity: result.vertical_velocity,
            support_y: result.support_y,
            grounded: result.grounded,
            sliding_down_slope: result.sliding_down_slope,
            target,
            cached: None,
            reused: false,
            walk_reused: false,
        }
    }

    fn cached_result(
        &self,
        id: CharacterId,
        dt: f32,
        entry: &CharacterEntry,
        desired: Vector,
    ) -> Option<CharacterMoveOutcome> {
        let previous = self.cached.as_ref()?;
        if previous.id != id || previous.dt != dt || previous.spawned == entry.grounded
            || !same_pose(entry, previous.start, if previous.spawned { None } else { self.support_y })
            || previous.desired.to_array().map(f32::to_bits) != desired.to_array().map(f32::to_bits)
        {
            return None;
        }
        // Cached moves have no collisions. Write the caller's result
        // directly, without rebuilding a collision log or cache entry.
        Some(CharacterMoveOutcome {
            character: id,
            position: from_vec(self.position),
            translation: from_vec(previous.translation),
            velocity: from_vec(previous.translation) / dt,
            grounded: self.grounded,
            sliding_down_slope: self.sliding_down_slope,
            collision_count: 0,
            collisions: [MoveCollision::NONE; BATCH_MAX_COLLISIONS],
            error: None,
        })
    }
}

// Rapier 0.36.1 marks a body as modified even on get_mut. Only elide
// set_next_kinematic_translation when it cannot wake the body and cannot
// overwrite a pending target, including a change in the sign of zero.
#[cfg(feature = "parallel")]
fn unchanged_translation(bodies: &RigidBodySet, handle: RigidBodyHandle, pos: Vector) -> bool {
    let Some(body) = bodies.get(handle) else {
        return false;
    };
    body.translation() == pos
        && body.next_position().translation.to_array().map(f32::to_bits)
            == pos.to_array().map(f32::to_bits)
}

#[cfg(feature = "parallel")]
#[inline]
fn unchanged_batch_target(
    bodies: &RigidBodySet,
    entry: &CharacterEntry,
    pos: Vector,
    committed_step: Option<u64>,
) -> bool {
    // The last dense query step synchronized both body poses with every
    // live entry in this range. A single move since then may have queued
    // another next pose. Also fall back for equal positions containing
    // zero: set_translation may have preserved a different sign of zero.
    if committed_step.is_some_and(|step| entry.edited_step != step) {
        let same = entry.position == pos;
        if !same || (pos.x != 0.0 && pos.y != 0.0 && pos.z != 0.0) {
            debug_assert_eq!(same, unchanged_translation(bodies, entry.body, pos));
            return same;
        }
    }
    unchanged_translation(bodies, entry.body, pos)
}

/// Limiting result of the horizontal ray fan of [`ControllerMode::Fast`].
#[derive(Debug, Clone, Copy)]
struct FanHit {
    /// Largest safe travel distance along the movement direction.
    travel: f32,
    /// World-space obstacle normal of the limiting hit (zero when nothing constrained).
    normal: Vector,
    /// Collider that limited the movement.
    handle: Option<ColliderHandle>,
    /// Whether any ray constrained the movement.
    blocked: bool,
}

// Use the same posed mesh ray cast and strict TOI cutoff as the Rapier
// pipeline, without redoing the handle and filter lookups.
#[derive(Clone, Copy)]
struct WalkMesh<'a> {
    handle: ColliderHandle,
    pose: &'a Pose,
    shape: &'a rapier3d::parry::shape::TriMesh,
}

impl<'a> WalkMesh<'a> {
    fn get(colliders: &'a ColliderSet, handle: Option<ColliderHandle>) -> Option<Self> {
        let handle = handle?;
        let co = &colliders[handle];
        Some(Self { handle, pose: co.position(), shape: co.shape().as_trimesh()? })
    }

    #[inline]
    fn cast(self, ray: &Ray, limit: f32) -> Option<(ColliderHandle, RayIntersection)> {
        use rapier3d::parry::query::RayCast;
        let hit = self.shape.cast_ray_and_get_normal(self.pose, ray, limit, true)?;
        (hit.time_of_impact < limit).then_some((self.handle, hit))
    }
}

#[derive(Clone, Copy)]
struct WalkMeshes<'a> {
    floor: WalkMesh<'a>,
    liquid: Option<WalkMesh<'a>>,
}

#[inline]
fn walk_ray(
    mesh: Option<WalkMeshes<'_>>,
    queries: &QueryPipeline<'_>,
    ray: &Ray,
    limit: f32,
) -> Option<(ColliderHandle, RayIntersection)> {
    if let Some(mesh) = mesh {
        let floor = mesh.floor.cast(ray, limit);
        let Some(liquid) = mesh.liquid else { return floor };
        let Some(water) = liquid.cast(ray, limit) else { return floor };
        match floor {
            Some(hit) if hit.1.time_of_impact < water.1.time_of_impact => return Some(hit),
            Some(hit) if hit.1.time_of_impact == water.1.time_of_impact => {}
            _ => return Some(water),
        }
    }
    queries.cast_ray_and_get_normal(ray, limit, true)
}

/// Read-only view of the world used to resolve character moves. All members are shared
/// references into `Sync` data, so a `MoveCtx` can be sent to rayon workers; every worker
/// builds its own [`QueryPipeline`] (four references, no allocation) per character.
struct MoveCtx<'a> {
    broad_phase: &'a BroadPhaseBvh,
    guard_walk: bool,
    probes: Option<&'a TerrainProbes>,
    terrain: Option<&'a BroadPhaseBvh>,
    ignored_liquid: Option<ColliderHandle>,
    mesh: Option<WalkMeshes<'a>>,
    dispatcher: &'a dyn QueryDispatcher,
    bodies: &'a RigidBodySet,
    colliders: &'a ColliderSet,
    collider_body: &'a HashMap<ColliderHandle, BodyId>,
    collider_character: &'a HashMap<ColliderHandle, CharacterId>,
    gravity: Vector,
    bodies_by_id: &'a HashMap<BodyId, BodyEntry>,
}

/// Height offset of the extra ground-probe rays used when the centre ray misses (keeps the
/// ground detection from flickering on triangle edges / mesh seams).
const GROUND_FALLBACK_OFFSET: f32 = 0.2;

/// How far beyond the requested movement distance the horizontal ray fan reaches, as a
/// multiple of `radius + offset` (see `MoveCtx::horizontal_limit`).
const FAN_REACH_FACTOR: f32 = 4.0;

/// Lateral offset of the side fan rays, as a fraction of the capsule radius (0.245 m for a
/// human capsule): a thin post between the centre line and the capsule edge is caught.
const FAN_SIDE_FACTOR: f32 = 0.7;

/// Vertical offset of the side fan rays, as a fraction of the capsule half height: they
/// sample the gaps between the three centre rays (beams and posts between ray heights).
const FAN_SIDE_HEIGHT_FACTOR: f32 = 0.5;

/// How many rejected hits a single fan ray may skip before it is abandoned: bounds the cost
/// of one ray to `1 + FAN_RAY_SKIP_LIMIT` ray casts.
const FAN_RAY_SKIP_LIMIT: u32 = 4;

/// Advance (m) past a rejected hit before the same ray is cast again.
const FAN_RAY_SKIP_STEP: f32 = 1.0e-3;

/// A downward-facing normal at least this steep (`n · up`) on a hit that comes *after* a
/// skipped walkable surface is the underside (backface) of that same floor — the ray passed
/// under it and is leaving it again — and not an obstacle in the capsule's path.
const FAN_BACKFACE_MAX_UP: f32 = -0.25;

/// Clearance between the low fan ray and `max_step_height`: a ledge whose top lies above
/// the low ray is taller than the controller may step over.
const LOW_RAY_STEP_MARGIN: f32 = 0.005;

/// Lowest height of the low fan ray above the support surface (keeps it off flat floors).
const LOW_RAY_MIN_ABOVE_GROUND: f32 = 0.04;

/// Tolerance (m) of the per-tick support rise check (plan 55 N4).
const RISE_EPS: f32 = 1.0e-3;

impl MoveCtx<'_> {
    /// Builds a query pipeline that ignores the character's own kinematic body.
    fn pipeline(&self, exclude: RigidBodyHandle) -> QueryPipeline<'_> {
        let mut filter = QueryFilter::default().groups(GAMEPLAY_GROUPS).exclude_rigid_body(exclude);
        if let Some(liquid) = self.ignored_liquid {
            filter = filter.exclude_collider(liquid);
        }
        self.broad_phase.as_query_pipeline(self.dispatcher, self.bodies, self.colliders, filter)
    }

    /// Like [`Self::pipeline`], with an extra collider predicate (used by the ground
    /// probe to skip every character capsule so a neighbouring NPC never hides the floor).
    fn filtered_pipeline<'b, F>(
        &'b self,
        exclude: RigidBodyHandle,
        predicate: &'b F,
    ) -> QueryPipeline<'b>
    where
        F: Fn(ColliderHandle, &Collider) -> bool + 'b,
    {
        let mut filter = QueryFilter::default().groups(GAMEPLAY_GROUPS);
        if let Some(liquid) = self.ignored_liquid {
            filter = filter.exclude_collider(liquid);
        }
        // Indexed terrain contains only fixed colliders, which both Fast
        // predicates accept without any handle lookups.
        if let Some(terrain) = self.terrain {
            return terrain.as_query_pipeline(
                self.dispatcher,
                self.bodies,
                self.colliders,
                filter,
            );
        }
        self.broad_phase.as_query_pipeline(
            self.dispatcher,
            self.bodies,
            self.colliders,
            filter.exclude_rigid_body(exclude).predicate(predicate),
        )
    }

    /// Maps a hit collider to the contract ids it belongs to.
    #[inline]
    fn collider_ids(&self, handle: ColliderHandle) -> (Option<BodyId>, Option<CharacterId>) {
        (
            self.collider_body.get(&handle).copied(),
            self.collider_character.get(&handle).copied(),
        )
    }

    /// True when the collider belongs to a dynamic rigid body (used to honour
    /// `step_on_dynamic` in the Fast step-up queries).
    #[inline]
    fn is_dynamic_collider(&self, handle: ColliderHandle) -> bool {
        self.collider_body
            .get(&handle)
            .and_then(|id| self.bodies_by_id.get(id))
            .is_some_and(|entry| entry.kind == BodyKind::Dynamic)
    }

    /// Resolves one character move against the read-only world state.
    ///
    /// `keep_all_collisions` makes the returned log collect every collision (single
    /// `move_character` call); otherwise only the first [`BATCH_MAX_COLLISIONS`] are kept.
    fn compute_move(
        &self,
        setup: &CharSetup<'_>,
        state: CharMoveState,
        desired_velocity: Vector,
        dt: f32,
        keep_all_collisions: bool,
    ) -> MoveComputation {
        let desc = setup.desc;
        let up = setup.up;
        let g_up = self.gravity.dot(up) * desc.gravity_scale;
        let v_up_req = desired_velocity.dot(up);
        let v_horiz = desired_velocity - up * v_up_req;

        // Vertical velocity state machine (identical for both controller modes):
        // * grounded and not requesting upward speed -> reset accumulated fall speed;
        // * caller-provided upward speed (jump pad, launch) raises vertical velocity;
        // * gravity is always integrated along `up`.
        let mut grounded = state.grounded;
        let mut vertical_velocity = state.vertical_velocity;
        if grounded && vertical_velocity <= 0.0 && v_up_req <= 0.0 {
            vertical_velocity = 0.0;
        }
        if v_up_req > 0.0 {
            if vertical_velocity < v_up_req {
                vertical_velocity = v_up_req;
            }
            grounded = false;
        }
        // Small downward probe when standing so snapping/slopes keep ground contact.
        let stick = if grounded && vertical_velocity <= 0.0 {
            (g_up * dt).min(0.0).max(-0.25)
        } else {
            0.0
        };
        let mut v_vert = vertical_velocity + g_up * dt;
        // Walking horizontally on the ground: keep the movement purely horizontal and
        // let `snap_to_ground` follow slopes/steps. A downward probe here makes the
        // forward shape cast touch the floor the capsule already rests on (its clearance
        // equals the controller `offset` right after a snap), and the cast loop can burn
        // all its iterations on sub-millimetre floor contacts and report the character
        // as blocked while it walks on flat ground.
        let walking_horizontally = v_horiz.length_squared() > 1.0e-8 && v_up_req <= 0.0;
        if grounded && walking_horizontally && vertical_velocity <= 0.0 {
            v_vert = 0.0;
        } else if grounded && v_vert < stick {
            // Standing: do not accumulate fall speed, apply a small downward probe instead.
            v_vert = stick;
        }
        vertical_velocity = v_vert;

        let velocity = v_horiz + up * v_vert;
        let desired_translation = velocity * dt;
        let mut log = if keep_all_collisions {
            CollisionLog::unbounded()
        } else {
            CollisionLog::bounded()
        };

        match desc.mode {
            ControllerMode::Full => {
                let queries = self.pipeline(setup.body);
                let character_pose = Pose::from_translation(state.position);
                let movement = setup.kcc.move_shape(
                    dt,
                    &queries,
                    setup.shape,
                    &character_pose,
                    desired_translation,
                    |collision| {
                        // `normal1` comes out of Rapier's composite shape cast in world space and
                        // points from the obstacle back toward the character — which is exactly the
                        // contract's obstacle surface normal.
                        let obstacle_normal = character_pose.rotation * collision.hit.normal1;
                        let (body, character) = self.collider_ids(collision.handle);
                        log.push(MoveCollision {
                            body,
                            character,
                            toi: collision.hit.time_of_impact,
                            normal: from_vec(obstacle_normal).normalize_or_zero(),
                            translation_remaining: from_vec(collision.translation_remaining),
                        });
                    },
                );
                let position = state.position + movement.translation;
                if movement.grounded && vertical_velocity < 0.0 {
                    vertical_velocity = 0.0;
                }
                // Head bump: rising was cut short by a ceiling/overhang, so drop the
                // accumulated rise speed instead of pushing into it for the rest of the
                // jump (the capsule would otherwise stick under low ceilings).
                let applied_up = movement.translation.dot(up);
                if v_vert > 0.0 && applied_up < v_vert * dt * 0.5 {
                    vertical_velocity = 0.0;
                }
                MoveComputation {
                    position,
                    velocity,
                    translation: movement.translation,
                    vertical_velocity,
                    grounded: movement.grounded,
                    sliding_down_slope: movement.is_sliding_down_slope,
                    support_y: None,
                    log,
                }
            }
            ControllerMode::Fast => {
                // Every Fast query ignores the character capsules: a neighbouring NPC must
                // never hide the floor, a wall or a low step from the controller (a
                // coincident neighbour used to return a zero-distance hit with a zero normal
                // and swallow the whole ray). Inter-character resolution is a separate
                // problem (plan 55 N3) and is not part of the static obstruction search.
                let no_characters = |handle: ColliderHandle, _: &Collider| {
                    !self.collider_character.contains_key(&handle)
                };
                let queries = self.filtered_pipeline(setup.body, &no_characters);
                // The step probe honours `step_on_dynamic`: dynamic bodies are only stepped
                // on when the controller opted in (the horizontal fan always sees them as
                // obstacles).
                let step_on_dynamic = desc.step_on_dynamic;
                let step_filter = |handle: ColliderHandle, _: &Collider| {
                    !self.collider_character.contains_key(&handle)
                        && (step_on_dynamic || !self.is_dynamic_collider(handle))
                };
                let step_queries = self.filtered_pipeline(setup.body, &step_filter);
                let solved = self.fast_move(
                    setup,
                    &queries,
                    &step_queries,
                    state,
                    velocity,
                    dt,
                    &mut log,
                );
                if solved.grounded && vertical_velocity < 0.0 {
                    vertical_velocity = 0.0;
                }
                MoveComputation {
                    position: solved.position,
                    velocity,
                    translation: solved.translation,
                    vertical_velocity,
                    grounded: solved.grounded,
                    sliding_down_slope: solved.sliding_down_slope,
                    support_y: solved.support_y,
                    log,
                }
            }
        }
    }

    /// Ray-based [`ControllerMode::Fast`] move.
    ///
    /// Costs at most `max_slide_iterations * 8` horizontal rays plus one ground probe ray
    /// per character (and one head-room, one forward and one landing ray when a step-up is
    /// attempted), against dozens of capsule shape casts for [`ControllerMode::Full`]. Each
    /// horizontal ray is cast at most `1 + FAN_RAY_SKIP_LIMIT` times (it continues past hits
    /// that cannot constrain the move), so the cost per character stays bounded.
    ///
    /// `queries` ignores every character capsule: the floor, walls and low steps are the
    /// static obstruction, a neighbouring NPC must never hide them. `step_queries`
    /// additionally ignores dynamic bodies when the controller does not step on them.
    fn fast_move(
        &self,
        setup: &CharSetup<'_>,
        queries: &QueryPipeline<'_>,
        step_queries: &QueryPipeline<'_>,
        state: CharMoveState,
        velocity: Vector,
        dt: f32,
        log: &mut CollisionLog,
    ) -> FastMove {
        let desc = setup.desc;
        let up = setup.up;
        let hh = desc.half_height;
        let r = desc.radius;
        let o = desc.offset;
        let snap = desc.snap_to_ground;
        let step_h = desc.max_step_height;
        let cos_climb = desc.max_slope_climb_angle.cos();

        let mut pos = state.position;
        let mut translation = Vector::ZERO;
        // Support height the capsule stood on at the start of this tick (plan 55 N4): the
        // vertical pass may not raise the support by more than `max_step_height` per tick,
        // no matter whether the rise comes from the step probe, from the ground snap or from
        // both. Only a grounded character has a real support; for a fresh or restored one the
        // resting height implied by its position is used.
        let flat_target = hh + r + o;
        let base_support = match (state.grounded, state.support_y) {
            (true, Some(s)) => s,
            _ => state.position.y - flat_target,
        };

        // ---- horizontal: ray fan with a bounded slide loop --------------------------------
        let v_up = velocity.dot(up);
        let mut remaining = (velocity - up * v_up) * dt;
        let max_iters = desc.max_slide_iterations.clamp(1, 16);
        for _ in 0..max_iters {
            let dist = remaining.length();
            if dist < 1.0e-5 {
                break;
            }
            let dir = remaining / dist;
            let query = || self.horizontal_limit(
                queries, pos, up, dir, dist, hh, r, o, cos_climb, step_h,
            );
            let fan = if let Some(probes) = self.probes {
                // A slide retry may repeat even when the requested velocity
                // changes. Include the full fan geometry and slope policy.
                terrain_query(
                    &probes.fans,
                    [
                        pos.x, pos.y, pos.z, up.x, up.y, up.z, dir.x, dir.y, dir.z,
                        dist, hh, r, o, cos_climb, step_h,
                    ],
                    query,
                )
            } else {
                query()
            };
            if fan.travel > 0.0 {
                let step = dir * fan.travel;
                pos += step;
                translation += step;
            }
            if !fan.blocked || fan.travel >= dist - 1.0e-6 {
                break;
            }
            if let Some(handle) = fan.handle {
                let (body, character) = self.collider_ids(handle);
                log.push(MoveCollision {
                    body,
                    character,
                    toi: (fan.travel / dist).clamp(0.0, 1.0),
                    normal: from_vec(fan.normal).normalize_or_zero(),
                    translation_remaining: from_vec(dir * (dist - fan.travel)),
                });
            }
            // Blocked: try to walk up a low ledge instead of sliding along it. Only a grounded
            // character steps up (an airborne capsule lands through the ground probe), and the
            // step may not raise the support above `max_step_height`.
            if step_h > 0.0 && desc.slide && state.grounded {
                let need = dist - fan.travel;
                let step = || self.try_step_up(
                    step_queries,
                    pos,
                    up,
                    dir,
                    need,
                    hh,
                    r,
                    o,
                    step_h,
                    desc.min_step_width,
                    cos_climb,
                    base_support,
                );
                // A blocked fan can recur across ticks, including a rejected
                // step. Both filters see the same fixed terrain, including
                // an indexed liquid sheet. Passthrough disables the probes.
                let stepped = if let Some(probes) = self.probes {
                    terrain_query(
                        &probes.steps,
                        [
                            pos.x, pos.y, pos.z, up.x, up.y, up.z, dir.x, dir.y, dir.z,
                            need, hh, r, o, step_h, desc.min_step_width, cos_climb, base_support,
                        ],
                        step,
                    )
                } else {
                    step()
                };
                if let Some(stepped) = stepped {
                    translation += stepped - pos;
                    pos = stepped;
                    break;
                }
            }
            if !desc.slide {
                break;
            }
            // Slide: drop the part of the remaining movement that goes into the obstacle.
            remaining -= dir * fan.travel;
            let into_wall = fan.normal.dot(remaining);
            if into_wall < 0.0 {
                remaining -= fan.normal * into_wall;
            }
            // Never slide *upwards* along a wall or a too-steep face: re-directing the blocked
            // movement along the plane would otherwise let the character climb steep surfaces.
            if fan.normal.dot(up) < cos_climb {
                let upward = remaining.dot(up);
                if upward > 0.0 {
                    remaining -= up * upward;
                }
            }
        }

        // ---- vertical: ground probe, snapping and free fall -------------------------------
        let dy = v_up * dt;
        let foot = hh + r;
        // The probe must see a resting surface on any standable slope: the vertical distance
        // to a face at `cos_g` is `(radius + offset) / cos_g` instead of `radius + offset`.
        let look = foot + snap + (r + o) * FAN_REACH_FACTOR + (-dy).max(0.0) + 0.05;
        // Horizontal distance covered this tick (including the step probe's reach): following
        // a walkable slope may raise the support by `moved_h * tan(slope)` without spending
        // the step budget.
        let moved_h = (translation - up * translation.dot(up)).length();
        let mut vertical = self.fast_vertical(
            queries, pos, up, dy, moved_h, look, hh, r, o, snap, step_h, cos_climb,
            base_support, state.grounded,
        );
        // The fan can miss a grazing side wall, a low ceiling or a thin edge.
        // Test the final pose before committing either axis. Keep the low
        // stair nose below the probe while checking the torso and head.
        let unsafe_walk = self.guard_walk && moved_h > 1e-5 && v_up <= 0.
            && (state.grounded || state.vertical_velocity == 0.)
            && (vertical.sliding || !vertical.grounded || {
                let center = pos + vertical.shift;
                let half = hh.min(0.46);
                if let (Some(mesh), Some(probes)) = (self.mesh, self.probes) {
                    terrain_capsule(mesh, Some(&probes.walk), center, half, r)
                } else {
                    let pose = Pose::from_translation(center);
                    let shape = Capsule::new_y(half, r);
                    let blocked = queries.intersect_shape(pose, &shape).next().is_some();
                    blocked
                }
            });
        // At a grazing obstruction keep the admissible part of a diagonal
        // request. Each retry has exactly one horizontal axis, so it cannot
        // retry again. Never commit contact reports from a rejected trial.
        if unsafe_walk && velocity.x.abs() > 1e-4 && velocity.z.abs() > 1e-4 {
            let x = Vector::new(velocity.x, velocity.y, 0.);
            let z = Vector::new(0., velocity.y, velocity.z);
            let axes = if x.x.abs() >= z.z.abs() { [x, z] } else { [z, x] };
            for axis in axes {
                let mut trial = if log.full.is_some() {
                    CollisionLog::unbounded()
                } else {
                    CollisionLog::bounded()
                };
                let slide = self.fast_move(setup, queries, step_queries, state, axis, dt, &mut trial);
                if slide.translation.dot(axis - up * axis.dot(up)) > 1e-6 {
                    *log = trial;
                    return slide;
                }
            }
        }
        if vertical.refused || unsafe_walk {
            // The upward correction was refused (the support would rise by more than
            // `max_step_height`, or there is no head room): cancel the horizontal advance of
            // this tick and resolve the vertical pass at the starting position, so the capsule
            // stops in front of the step instead of ending up inside it.
            pos = state.position;
            translation = Vector::ZERO;
            vertical = self.fast_vertical(
                queries, pos, up, dy, 0.0, look, hh, r, o, snap, step_h, cos_climb,
                base_support, state.grounded,
            );
        }
        pos += vertical.shift;
        translation += vertical.shift;

        FastMove {
            position: pos,
            translation,
            grounded: vertical.grounded,
            sliding_down_slope: vertical.sliding,
            support_y: vertical.support_y,
        }
    }

    /// Vertical pass of [`ControllerMode::Fast`]: ground probe, snapping, the support rise
    /// limit (plan 55 N4), head room and free fall.
    ///
    /// `was_grounded` is the grounded flag of the previous tick and `base_support` the height
    /// of the support the capsule stood on: a grounded walk may not raise the support by more
    /// than `step_h` in one tick (plus the slope height covered by `moved_h`), and an upward
    /// correction may not push the capsule into a ceiling. When either check fails the pass
    /// reports `refused` and applies no vertical shift; the caller then drops the horizontal
    /// advance of the tick and repeats the pass at the starting position.
    #[allow(clippy::too_many_arguments)]
    fn fast_vertical(
        &self,
        queries: &QueryPipeline<'_>,
        pos: Vector,
        up: Vector,
        dy: f32,
        moved_h: f32,
        look: f32,
        hh: f32,
        r: f32,
        o: f32,
        snap: f32,
        step_h: f32,
        cos_climb: f32,
        base_support: f32,
        was_grounded: bool,
    ) -> FastVertical {
        // Vertical room left before the surface below is touched (None: nothing in range).
        let mut floor_limit: Option<f32> = None;
        let mut refused = false;
        let mut grounded = false;
        let mut sliding = false;
        let mut support_y: Option<f32> = None;
        let mut lift = 0.0_f32;
        if let Some((h, normal, _handle, from_fallback)) =
            self.ground_probe(queries, pos, up, look)
        {
            let cos_g = normal.dot(up);
            // Upward-facing surfaces can carry the character; slopes steeper than
            // `max_slope_climb_angle` count as sliding, near-vertical/ceiling faces do not
            // hold the character at all.
            let walkable = cos_g >= cos_climb;
            let standable = cos_g > 0.1;
            if standable {
                // Resting height of the capsule centre: on a walkable slope the bottom sphere
                // touches the plane, so the perpendicular distance `radius + offset` becomes
                // `(radius + offset) / cos(slope)` along `up`. On steeper faces the sphere
                // rests on the facet edge, not on its plane, so the flat height is used.
                let target = if walkable {
                    hh + (r + o) / cos_g.max(0.2)
                } else {
                    hh + r + o
                };
                let delta = h - target;
                // World height of the surface under the capsule (before any correction).
                let surface_y = pos.y - h;
                let max_drop = snap + (-dy).max(0.0) + 1.0e-3;
                // Upward corrections come from walking up a slope or from being slightly
                // embedded after a fall; they are capped so that a distant surface can never
                // teleport the character upwards. Hits from a fallback ray only allow a tiny
                // correction, otherwise standing next to a step would pop the capsule up.
                let max_push = if from_fallback { 0.05 } else { 0.2 + hh * 0.5 };
                if delta >= -max_push {
                    floor_limit = Some(delta.max(0.0));
                    // Only stick to the ground while not moving up: a jump (or a launch pad)
                    // must not be cancelled by the ground snap.
                    if dy <= 0.0 && delta <= max_drop {
                        let shift = -delta;
                        // N4: the support may not rise by more than `max_step_height` in one
                        // tick. Only a grounded walk is limited — a capsule that is airborne
                        // (jump, fall onto a higher floor, recovery from an old penetration)
                        // is corrected as before. A walkable slope may additionally raise the
                        // support by the slope height covered by this tick's horizontal move.
                        let rise = surface_y - base_support;
                        let slope_allow = if walkable {
                            moved_h * (1.0 - cos_g * cos_g).max(0.0).sqrt() / cos_g.max(0.2)
                        } else {
                            0.0
                        };
                        let rise_ok =
                            shift <= 0.0 || !was_grounded || rise <= step_h + slope_allow + RISE_EPS;
                        // An upward correction must also fit under the ceiling above.
                        let room = if rise_ok && shift > 0.0 {
                            let ray = Ray::new(pos + up * hh, up);
                            match walk_ray(self.mesh, queries, &ray, shift + r + o) {
                                Some((_, inter)) => (inter.time_of_impact - r - o).max(0.0),
                                None => shift,
                            }
                        } else {
                            shift
                        };
                        if !rise_ok || room < shift - RISE_EPS {
                            refused = true;
                        } else {
                            lift = shift.min(room);
                            grounded = true;
                            sliding = !walkable;
                            support_y = Some(surface_y);
                        }
                    }
                }
            }
        }
        if grounded {
            return FastVertical {
                shift: up * lift,
                grounded: true,
                support_y,
                sliding,
                refused: false,
            };
        }
        // Free fall or rise with the requested vertical velocity: never fall through the
        // surface found by the ground probe, never rise into a ceiling.
        let mut dy_apply = dy;
        if dy_apply < 0.0 {
            if let Some(limit) = floor_limit {
                dy_apply = dy_apply.max(-limit);
            }
        } else if dy_apply > 0.0 {
            // Ceiling check when moving up: the ray starts at the top sphere centre.
            let ray = Ray::new(pos + up * hh, up);
            if let Some((_, inter)) = walk_ray(self.mesh, queries, &ray, dy_apply + r + o)
            {
                dy_apply = dy_apply.min((inter.time_of_impact - r - o).max(0.0));
            }
        }
        FastVertical {
            shift: up * dy_apply,
            grounded: false,
            support_y: None,
            sliding: false,
            refused,
        }
    }

    /// Casts the horizontal ray fan along `dir` and returns the largest travel distance
    /// that keeps the capsule clear of the geometry.
    ///
    /// The fan samples the capsule with up to eight rays: the core segment (bottom sphere
    /// centre, middle, top sphere centre), two side columns at `±FAN_SIDE_FACTOR * radius`
    /// and `±FAN_SIDE_HEIGHT_FACTOR * half_height` (thin posts beside the path, beams between
    /// the centre ray heights) and a low ray just below `max_step_height` above the sole (a
    /// curb taller than the controller may step over lies below the bottom sphere centre and
    /// would otherwise be invisible to the fan). A ray that hits something which cannot
    /// constrain the movement — a walkable floor, a receding or degenerate surface — keeps
    /// going past it (bounded by [`FAN_RAY_SKIP_LIMIT`]) instead of being abandoned, so a
    /// floor strip, a grazing contact or a neighbour can no longer hide a wall behind it.
    ///
    /// Every hit is interpreted as a supporting plane: the capsule axis may travel until the
    /// ray is `radius + offset` away from that plane, with the ray's lateral offset folded
    /// into the plane distance, which keeps the limit exact for planar walls at any incidence
    /// angle. An obstacle thinner than the spacing between the rays (about 0.245 m laterally
    /// and 0.275 m vertically for a human capsule) can still pass between them.
    #[allow(clippy::too_many_arguments)]
    fn horizontal_limit(
        &self,
        queries: &QueryPipeline<'_>,
        pos: Vector,
        up: Vector,
        dir: Vector,
        dist: f32,
        hh: f32,
        r: f32,
        o: f32,
        cos_climb: f32,
        step_h: f32,
    ) -> FanHit {
        let mut fan = FanHit {
            travel: dist,
            normal: Vector::ZERO,
            handle: None,
            blocked: false,
        };
        // The ray must reach the plane that would stop the capsule, which for a surface hit
        // at an angle is up to `(radius + offset) / |n · dir|` further away than `dist`. The
        // factor below covers incidence angles up to ~75 degrees; steeper (nearly parallel)
        // surfaces are handled by the slide projection instead.
        let max_toi = dist + (r + o) * FAN_REACH_FACTOR + 0.01;
        // Lateral axis of the fan: perpendicular to the travel direction and to `up`.
        let lateral = dir
            .cross(up)
            .try_normalize()
            .unwrap_or_else(|| lateral_axis(up));
        let side = FAN_SIDE_FACTOR * r;
        let side_y = FAN_SIDE_HEIGHT_FACTOR * hh;
        // Low ray: just below `max_step_height` above the support surface. A ledge taller
        // than the controller may step over is then seen as a wall even when its top lies
        // below the bottom sphere centre (the three centre rays pass over such a curb). When
        // the step height already reaches the bottom sphere centre the centre ray covers it.
        let low_above_ground = (step_h - LOW_RAY_STEP_MARGIN).max(LOW_RAY_MIN_ABOVE_GROUND);
        let low = (low_above_ground < r + o - 1.0e-3)
            .then_some(low_above_ground - (hh + r + o));
        // A single conservative box encloses the whole fan, including the
        // low step ray. Reject only empty space. A BVH overlap still requires
        // the original per-ray walkable/backface and slide handling.
        if let Some(mesh) = self.mesh {
            let end = pos + dir * max_toi;
            let scale = pos.abs().max(end.abs()).max_element().max(max_toi).max(hh + r + o);
            let pad = Vector::splat(1.0e-3 + 16.0 * f32::EPSILON * scale);
            let extent = lateral.abs() * side + up.abs() * hh.max(-low.unwrap_or(0.0)) + pad;
            let bounds = rapier3d::parry::bounding_volume::Aabb::new(
                pos.min(end) - extent,
                pos.max(end) + extent,
            );
            let overlaps = |shape: &rapier3d::parry::shape::TriMesh| {
                shape.bvh().intersect_aabb(&bounds).next().is_some()
            };
            if !overlaps(mesh.floor.shape) && !mesh.liquid.is_some_and(|water| overlaps(water.shape)) {
                return fan;
            }
        }
        let core = [
            (0.0, -hh),
            (0.0, 0.0),
            (0.0, hh),
            (-side, -side_y),
            (-side, side_y),
            (side, -side_y),
            (side, side_y),
        ];
        for (lat_off, y) in core.into_iter().chain(low.map(|y| (0.0, y))) {
            let lat = lateral * lat_off;
            let origin = pos + up * y + lat;
            let mut passed_walkable = false;
            let Some((handle, inter)) =
                cast_ray_skipping(self.mesh, queries, origin, dir, max_toi, |_, inter| {
                    let n = inter.normal;
                    // Walkable floors are climbed by the vertical pass, not blocked
                    // horizontally: keep looking behind them.
                    if n.dot(up) >= cos_climb {
                        passed_walkable = true;
                        return false;
                    }
                    // After passing under a walkable surface, a strongly downward-facing hit
                    // is the underside (backface) of that same floor, not an obstacle.
                    if passed_walkable && n.dot(up) < FAN_BACKFACE_MAX_UP {
                        return false;
                    }
                    // Parallel, receding or degenerate (zero) normal: no constraint.
                    n.dot(dir) < -1.0e-3
                })
            else {
                continue;
            };
            let n = inter.normal;
            let n_dot_dir = n.dot(dir);
            // Travel limit: the ray must stay `radius + offset` away from the hit plane, so
            // the capsule axis limit shifts by `lat · n / (n · dir)` for an offset ray.
            let travel = inter.time_of_impact + (r + o + lat.dot(n)) / n_dot_dir;
            if travel < fan.travel {
                fan.travel = travel;
                fan.normal = n;
                fan.handle = Some(handle);
                fan.blocked = true;
            }
        }
        fan.travel = fan.travel.clamp(0.0, dist);
        fan
    }

    /// Ground probe: vertical ray from `pos` along `-up`. When the centre ray misses, four
    /// rays offset by [`GROUND_FALLBACK_OFFSET`] are cast (the capsule still stands on a
    /// ledge the centre ray slipped past, and a triangle seam can swallow a single ray).
    /// Only upward-facing surfaces can hold the capsule: a steep face or a ceiling hit is
    /// skipped and the ray continues to the floor below it. The query pipeline already
    /// excludes every character capsule, so a neighbour can never be mistaken for ground.
    /// The returned flag tells the caller whether the hit came from a fallback ray (such a
    /// hit may only lift the capsule by a fraction of a step).
    fn ground_probe(
        &self,
        queries: &QueryPipeline<'_>,
        pos: Vector,
        up: Vector,
        look: f32,
    ) -> Option<(f32, Vector, ColliderHandle, bool)> {
        let accept = move |_: ColliderHandle, inter: &RayIntersection| {
            inter.normal.dot(up) > 0.1
        };
        if self.guard_walk {
            // A steep first face cannot be ignored in favour of a lower floor.
            let query = || {
                let ray = Ray::new(pos, -up);
                walk_ray(self.mesh, queries, &ray, look)
                    .map(|(h, hit)| (hit.time_of_impact, hit.normal, h, false))
            };
            return if let Some(probes) = self.probes {
                terrain_query(
                    &probes.ground,
                    [pos.x, pos.y, pos.z, up.x, up.y, up.z, look],
                    query,
                )
            } else {
                query()
            };
        }
        if let Some((handle, inter)) = cast_ray_skipping(self.mesh, queries, pos, -up, look, accept) {
            return Some((inter.time_of_impact, inter.normal, handle, false));
        }
        let side = lateral_axis(up) * GROUND_FALLBACK_OFFSET;
        let side2 = up.cross(side);
        let mut best: Option<(f32, Vector, ColliderHandle, bool)> = None;
        for origin in [pos + side, pos - side, pos + side2, pos - side2] {
            let Some((handle, inter)) = cast_ray_skipping(self.mesh, queries, origin, -up, look, accept)
            else {
                continue;
            };
            let candidate = (inter.time_of_impact, inter.normal, handle, true);
            best = Some(match best {
                Some(current) if current.0 <= candidate.0 => current,
                _ => candidate,
            });
        }
        best
    }

    /// Tries to step over a low obstacle: raises the capsule by up to `step_h`, moves it
    /// forward by `reach` and lands it on walkable ground. Returns `None` when there is no
    /// room, the way is still blocked at the raised height, or the ground in front is not a
    /// genuine step within `step_h` above the previous support.
    ///
    /// `reach` is `need` (the movement left over after the blocked fan) plus at least
    /// `min_step_width` (or the capsule radius): the landing probe has to get past the edge
    /// of the ledge, otherwise it would look at the ground in front of the obstacle. Like
    /// Rapier's own autostep, a successful step therefore advances the character by `reach`.
    ///
    /// `base_support` is the support height the character stood on at the start of the tick:
    /// the landing surface must lie above it (otherwise `reach` overshot the ledge and the
    /// probe only found the old ground) and at most `step_h` above it (N4: the step probe may
    /// not raise the support by more than `max_step_height`, no matter how much the ground
    /// snap would add afterwards).
    #[allow(clippy::too_many_arguments)]
    fn try_step_up(
        &self,
        queries: &QueryPipeline<'_>,
        pos: Vector,
        up: Vector,
        dir: Vector,
        need: f32,
        hh: f32,
        r: f32,
        o: f32,
        step_h: f32,
        min_step_width: f32,
        cos_climb: f32,
        base_support: f32,
    ) -> Option<Vector> {
        if need <= 1.0e-4 {
            return None;
        }
        let reach = need + min_step_width.max(r);
        // 1) Head room: the top sphere centre must be able to rise by `step_h`.
        let head_ray = Ray::new(pos + up * hh, up);
        if walk_ray(self.mesh, queries, &head_ray, step_h + r + 0.01).is_some()
        {
            return None;
        }
        // 2) Forward clearance at the raised height (sampled at the foot sphere centre).
        let raised = pos + up * step_h;
        let foot = raised - up * hh;
        let mut passed_walkable = false;
        if let Some((_, inter)) = cast_ray_skipping(
            self.mesh,
            queries,
            foot,
            dir,
            reach + (r + o) * FAN_REACH_FACTOR + 0.01,
            |_, inter| {
                let n = inter.normal;
                // Walkable floors do not block the raised move either.
                if n.dot(up) >= cos_climb {
                    passed_walkable = true;
                    return false;
                }
                if passed_walkable && n.dot(up) < FAN_BACKFACE_MAX_UP {
                    return false;
                }
                n.dot(dir) < -1.0e-3
            },
        ) {
            let n = inter.normal;
            let n_dot_dir = n.dot(dir);
            let travel = inter.time_of_impact + (r + o) / n_dot_dir;
            if travel < reach - 1.0e-4 {
                return None;
            }
        }
        // 3) Landing surface below the raised destination: it must be walkable.
        let (drop, normal) = cast_ray_skipping(
            self.mesh,
            queries,
            foot + dir * reach,
            -up,
            step_h + r + o + 0.02,
            |_, inter| inter.normal.dot(up) >= cos_climb,
        )
        .map(|(_, inter)| (inter.time_of_impact, inter.normal))?;
        let cos_g = normal.dot(up);
        // `rest` is the resting height of the raised capsule above the landing surface.
        // A smaller drop means the surface is higher than `base_support + step_h` (too high
        // to step on); a drop at the top of the range means the probe landed on the ground
        // in front of the ledge, where `reach` overshot and there is no step at all.
        let rest = (r + o) / cos_g.max(0.2);
        if drop < rest - RISE_EPS || drop > step_h + rest - RISE_EPS {
            return None;
        }
        let surface_y = foot.y - drop;
        if surface_y > base_support + step_h + RISE_EPS {
            return None;
        }
        let lift = drop - rest;
        Some(raised + dir * reach - up * lift)
    }
}

/// Resolved [`ControllerMode::Fast`] move.
struct FastMove {
    position: Vector,
    translation: Vector,
    grounded: bool,
    sliding_down_slope: bool,
    /// Support height reached this tick (only while grounded).
    support_y: Option<f32>,
}

/// Outcome of the vertical pass of [`ControllerMode::Fast`].
struct FastVertical {
    /// Vertical shift to apply to the capsule (along `up` only).
    shift: Vector,
    grounded: bool,
    /// Support height reached (only while grounded).
    support_y: Option<f32>,
    sliding: bool,
    /// True when an upward correction was refused (support rise above `max_step_height` or
    /// no head room): the caller drops the horizontal advance and repeats the pass in place.
    refused: bool,
}

/// Horizontal unit vector perpendicular to `up` (deterministic, any direction is fine).
fn lateral_axis(up: Vector) -> Vector {
    let helper = if up.x.abs() < 0.9 { Vector::X } else { Vector::Y };
    let side = up.cross(helper);
    side.try_normalize().unwrap_or(Vector::X)
}

/// Casts a ray along `dir` and returns the first hit accepted by `accept`, continuing past
/// the hits it rejects (bounded by [`FAN_RAY_SKIP_LIMIT`], so at most
/// `1 + FAN_RAY_SKIP_LIMIT` casts per call).
///
/// Abandoning a ray on its first hit loses whatever stands behind that hit: a walkable
/// floor strip in front of a wall, a grazing contact or a degenerate zero-normal hit (a ray
/// that starts inside a solid reports a zero distance and a zero normal with `solid = true`)
/// used to hide everything further along the ray. The cast keeps `solid = true`, so a ray
/// that starts inside a solid stays unconstrained instead of reporting the exit surface of
/// the shape it is embedded in.
fn cast_ray_skipping(
    mesh: Option<WalkMeshes<'_>>,
    queries: &QueryPipeline<'_>,
    origin: Vector,
    dir: Vector,
    max_toi: f32,
    mut accept: impl FnMut(ColliderHandle, &RayIntersection) -> bool,
) -> Option<(ColliderHandle, RayIntersection)> {
    let mut ray = Ray::new(origin, dir);
    let mut advanced = 0.0;
    let mut remaining = max_toi;
    for _ in 0..=FAN_RAY_SKIP_LIMIT {
        if remaining <= 1.0e-4 {
            break;
        }
        let Some((handle, mut inter)) = walk_ray(mesh, queries, &ray, remaining) else {
            return None;
        };
        // Filters and callers use the original ray's parameter space.
        inter.time_of_impact += advanced;
        if accept(handle, &inter) {
            return Some((handle, inter));
        }
        advanced = inter.time_of_impact + FAN_RAY_SKIP_STEP;
        remaining = max_toi - advanced;
        ray.origin = origin + dir * advanced;
    }
    None
}

/// Collider touched by [`RapierPhysicsWorld::capsule_sweep`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsuleContact {
    /// Fraction (`0..=1`) of the swept motion at which the capsule touches the
    /// collider (`0` for an overlap at the start pose).
    pub toi: f32,
    /// Rigid body the hit collider belongs to (`None` for a character capsule).
    pub body: Option<BodyId>,
    /// Character whose capsule was hit, `None` for world geometry.
    pub character: Option<CharacterId>,
}

// Preserve the original material for step sounds. Impact effects only need
// a coarse class. The independent character scene shares both by reference.
struct TriangleMaterials {
    ids: Vec<u16>,
    classes: Vec<Option<gwe_physics::ImpactSurface>>,
}

/// Rigid-body physics world backed by Rapier 3D.
pub struct RapierPhysicsWorld {
    gravity: Vector,
    integration_parameters: IntegrationParameters,
    pipeline: PhysicsPipeline,
    crowd: CrowdStep,
    islands: IslandManager,
    broad_phase: BroadPhaseBvh,
    // Keep a static terrain index into the same ColliderSet. Full controllers,
    // shots and player snapshots use the full BVH.
    guard_walk: bool,
    terrain: Option<Box<TerrainIndex>>,
    split_liquid_fast: bool,
    liquid: Option<ColliderHandle>,
    ignore_liquid: bool,
    local_ice_ready: bool,
    terrain_probes: TerrainProbes,
    narrow_phase: NarrowPhase,
    bodies: RigidBodySet,
    colliders: ColliderSet,
    impulse_joints: ImpulseJointSet,
    multibody_joints: MultibodyJointSet,
    soft_bodies: SoftBodySet,
    ccd_solver: CCDSolver,

    bodies_by_id: HashMap<BodyId, BodyEntry>,
    // Query-only MT6 snapshots have colliders but no simulated rigid bodies.
    query_platforms: HashMap<BodyId, (BodyKind, ColliderHandle)>,
    body_id_by_handle: HashMap<RigidBodyHandle, BodyId>,
    triangle_surfaces: HashMap<ColliderHandle, Arc<TriangleMaterials>>,
    collider_body: HashMap<ColliderHandle, BodyId>,
    joints: HashMap<JointId, rapier3d::prelude::ImpulseJointHandle>,

    /// Dense character slots indexed by `CharacterId::0` (`next_character_id` is
    /// monotonic, so the table only grows; removed characters leave `None`).
    characters: Vec<Option<CharacterEntry>>,
    collider_character: HashMap<ColliderHandle, CharacterId>,
    network_character_proxies: Vec<(u32, CharacterId)>,
    /// Reusable batch scratch: per-request resolved move, rewritten for `[..n]` on every call.
    batch_computed: Vec<Option<BatchMove>>,
    #[cfg(feature = "parallel")]
    filter_body_writes: bool,
    /// Per-character epoch stamps for the O(1) duplicate check of a batch.
    batch_seen: Vec<u32>,
    batch_epoch: u32,
    /// Request index per slot stamped in `batch_seen` (maps a slot to its request in the
    /// parallel apply of a batch).
    #[cfg(feature = "parallel")]
    batch_pos: Vec<u32>,

    next_body_id: u32,
    next_character_id: u32,
    next_joint_id: u32,
    steps: u64,
}

// These durations are only available once Rapier returns. Report samples
// and Tracy plots in ms, never pretend they are live zones on this thread.
// The broad phase includes pair traversal. The final pass updates the AABBs.
#[cfg(feature = "rapier-profiler")]
fn record_rapier_step(c: &rapier3d::counters::Counters) {
    let mode = gwe_profiler::mode();
    let stages = &c.stages;
    for (name, timer) in [
        ("phys/rapier/user_changes", &stages.user_changes),
        ("phys/rapier/broad_phase", &c.cd.broad_phase_time),
        ("phys/rapier/narrow_phase", &c.cd.narrow_phase_time),
        ("phys/rapier/kinematic_velocity", &c.custom),
        ("phys/rapier/islands", &stages.island_construction_time),
        ("phys/rapier/constraints", &stages.island_constraints_collection_time),
        ("phys/rapier/solver", &stages.solver_time),
        ("phys/rapier/body_update", &stages.update_time),
        ("phys/rapier/final_aabbs", &c.cd.final_broad_phase_time),
    ] {
        if mode.collects_metrics() {
            gwe_profiler::record_ns(name, timer.time().as_nanos() as u64);
        }
        if mode.emits_tracy() {
            gwe_profiler::plot(name, timer.time_ms());
        }
    }
    gwe_profiler::plot("phys/contact_graph_pairs", c.cd.ncontact_pairs as f64);
}

const CROWD_STEP_MIN: usize = 8192;
#[cfg(any(feature = "parallel", all(target_arch = "x86_64", target_feature = "sse", not(miri))))]
const LARGE_CROWD_BODIES: usize = 32_768;

#[cfg(feature = "parallel")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColliderCounts {
    moved: usize,
    escapes: usize,
    valid: bool,
}

#[cfg(feature = "parallel")]
impl ColliderCounts {
    const EMPTY: Self = Self { moved: 0, escapes: 0, valid: true };
}

#[cfg(feature = "parallel")]
struct ColliderUpdate {
    handle: ColliderHandle,
    position: Vector,
}

// Each filter job owns a compact run. Reuse its capacity across ticks,
// including empty runs left by direct edits superseding their targets.
#[cfg(feature = "parallel")]
const COLLIDER_BLOCK: usize = 256;

#[cfg(feature = "parallel")]
struct ColliderBlock {
    valid: bool,
    rows: Vec<ColliderUpdate>,
    escapes: Vec<ColliderHandle>,
}

#[cfg(feature = "parallel")]
#[derive(Default)]
struct ColliderStaging {
    blocks: Vec<ColliderBlock>,
    used: usize,
}

#[cfg(feature = "parallel")]
impl ColliderStaging {
    fn prepare(&mut self, count: usize) -> &mut [ColliderBlock] {
        self.used = count;
        if self.blocks.len() < count {
            self.blocks.resize_with(count, || ColliderBlock {
                valid: true,
                rows: Vec::with_capacity(COLLIDER_BLOCK),
                escapes: Vec::new(),
            });
        }
        &mut self.blocks[..count]
    }

    fn active(&self) -> &[ColliderBlock] {
        &self.blocks[..self.used]
    }

    fn updates(&self) -> impl Iterator<Item = &ColliderUpdate> {
        self.active().iter().flat_map(|b| &b.rows)
    }
}

// Position-controlled characters use controllers and the deterministic
// crowd solver for movement. With just one fixed level, Rapier has no
// dynamic pair to solve. Keep the same bodies, colliders and query BVH,
// but propagate the final capsule poses in one pass. No topology changes.
#[derive(Default)]
struct CrowdStep {
    // Single moves and direct edits may affect characters outside the batch.
    edits: Vec<CharacterId>,
    // Only the prefix can be superseded by a later batch move. Direct
    // corrections after the batch have already synchronized both body poses.
    edits_before_batch: usize,
    modified: Vec<ColliderHandle>,
    #[cfg(feature = "parallel")]
    staged: ColliderStaging,
    events: Vec<rapier3d::geometry::BroadPhasePairEvent>,
    // IDs with a pending next pose. The last correction wins.
    targets: Vec<CharacterId>,
    // Dense workers emit only the bits needed by the ordered write pass.
    #[cfg(feature = "parallel")]
    decisions: Vec<u8>,
    #[cfg(feature = "parallel")]
    motion_times: Vec<(u64, u64)>,
    #[cfg(all(windows, feature = "parallel"))]
    worker_dispatch: worker_dispatch::History,
    // Valid for reuse only if the previous batch reached step_crowd.
    #[cfg(feature = "parallel")]
    dense_range: Option<(CharacterId, usize)>,
    // Only the first spawn wave after indexing an empty level can use
    // collision-only registration. Later topology edits use the full pipeline.
    spawning: bool,
    // Keep pre-spawn query visibility until the real step publishes the tree.
    prepared: Option<Box<BroadPhaseBvh>>,
    // The first Full controller often closes the initial NPC wave.
    // Zero means no early tail registration, any later insert invalidates it.
    registered_tail: usize,
    // At most one batch may be deferred between two steps.
    pending: bool,
    // A scheduled player uses Rapier's kinematic friction on the next tick.
    single_move: bool,
    // Nonzero linvel at the last player step, indexed by CharacterId.
    // Empty after a full step, which can change any body's velocity.
    velocity_masks: Vec<u64>,
    // Reused for dense post-batch corrections. Separate from previous
    // movers, whose velocities still need clearing after a correction.
    pending_masks: Vec<u64>,
    // Motion after a batch, an invalid pose or a topology edit forces
    // normal kinematic interpolation for this step.
    blocked: bool,
    // The full pipeline must resume activation bookkeeping on transition.
    was_query_only: bool,
    // Departures between ticks. Rapier retains its own removal journal for
    // rejoin. BVH removal is idempotent and precedes any slot reuse.
    departed: Vec<ColliderHandle>,
}

impl CrowdStep {
    // Characters only translate. Expand Rapier 0.36's pose_errors for
    // identity rotations, keeping both shifts about the centre of mass.
    // Reassociating these operations changes the velocity seen by Full.
    #[inline]
    fn translation_velocity(from: Vector, to: Vector, local_com: Vector, inv_dt: f32) -> Vector {
        let com = from + local_com;
        (((to - com) - from) + com) * inv_dt
    }

    // Character IDs are compact, but the corresponding Rapier bodies
    // are scattered across a much larger arena. Warm only the next
    // non-overlapping set of body fields while processing a mask word.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse", not(miri)))]
    #[inline]
    fn prefetch_velocities(
        mut bits: u64,
        slots: &[Option<CharacterEntry>],
        bodies: &RigidBodySet,
    ) {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};

        while bits != 0 {
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            // The first step also seeds unused bits in the last word.
            let Some(Some(ch)) = slots.get(i) else { continue };
            let body = &bodies[ch.body];
            // SAFETY: SSE is enabled at compile time. Every address comes
            // from a live shared reference. These hints do not write data.
            unsafe {
                _mm_prefetch(std::ptr::from_ref(body.position()).cast(), _MM_HINT_T0);
                _mm_prefetch(std::ptr::from_ref(body.vels()).cast(), _MM_HINT_T0);
                _mm_prefetch(std::ptr::from_ref(body.mass_properties()).cast(), _MM_HINT_T0);
                // On large arenas the two poses and mass data may span
                // additional cache lines. Keep the sparse mask lookahead.
                if bodies.len() >= LARGE_CROWD_BODIES {
                    _mm_prefetch(std::ptr::from_ref(body.next_position()).cast(), _MM_HINT_T0);
                    _mm_prefetch(std::ptr::from_ref(body.activation()).cast(), _MM_HINT_T0);
                    let com = &body.mass_properties().local_mprops.local_com;
                    _mm_prefetch(std::ptr::from_ref(com).cast(), _MM_HINT_T0);
                }
            }
        }
    }

    // Only the first query step can have a complete, newly registered
    // crowd. Later steps use the sparse velocity masks to avoid touching
    // every body (Rapier marks even an unchanged iter_mut entry modified).
    #[cfg(feature = "parallel")]
    fn publish_spawn(
        masks: &mut Vec<u64>,
        chars: &[Option<CharacterEntry>],
        bodies: &mut RigidBodySet,
        inv_dt: f32,
    ) -> bool {
        use rayon::prelude::*;

        let Some(vacancies) = (chars.len() + 1).checked_sub(bodies.len()) else { return false };
        if !masks.is_empty() || vacancies > 128 {
            return false;
        }
        let _zone = gwe_profiler::zone!("phys/rapier/query_velocity");
        // iter_mut rebuilds Rapier's modified list. Consume it completely
        // including the terrain. Check every generation before writing a
        // single pose, since interpolation must still see the old translation.
        let mut rows: Vec<_> = {
            let _z = gwe_profiler::zone!("phys/rapier/spawn_stage");
            bodies.iter_mut().skip(1).collect()
        };
        // Travel reserves vacant NPC slots at the end. The player and
        // arrivals can reuse their body indices in a different order.
        // Match that bounded tail by full handle before writing any pose.
        let dense = if vacancies == 0 { chars.len() } else {
            chars.len().saturating_sub(192) / 64 * 64
        };
        let (rows, tail) = rows.split_at_mut(dense);
        let suffix = &chars[dense..];
        if suffix.iter().flatten().count() != tail.len() { return false; }
        let mut indices = Vec::with_capacity(tail.len());
        for (handle, _) in tail.iter() {
            let Some(i) = suffix.iter().position(|c| c.as_ref().is_some_and(|c| c.body == *handle))
                else { return false };
            indices.push(dense + i);
        }
        if !rows.par_iter().zip(chars).with_min_len(512).all(|((handle, _), slot)| {
            slot.as_ref().is_some_and(|ch| ch.body == *handle)
        }) {
            return false;
        }

        masks.resize(chars.len().div_ceil(64), 0);
        rows.par_chunks_mut(64)
            .zip(chars.par_chunks(64))
            .zip(masks.par_iter_mut())
            .with_min_len(4)
            .for_each(|((bodies, slots), mask)| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/spawn_velocity");
                let mut moving = 0;
                for (i, ((_, body), slot)) in bodies.iter_mut().zip(slots).enumerate() {
                    let pos = slot.as_ref().unwrap().position;
                    let vel = Self::query_velocity(body, pos, inv_dt);
                    if vel != Vector::ZERO {
                        moving |= 1u64 << i;
                    }
                    Self::write_pose(body, pos, vel);
                }
                *mask = moving;
            });
        for ((_, body), i) in tail.iter_mut().zip(indices) {
            let pos = chars[i].as_ref().unwrap().position;
            let vel = Self::query_velocity(body, pos, inv_dt);
            if vel != Vector::ZERO {
                masks[i / 64] |= 1u64 << (i % 64);
            }
            Self::write_pose(body, pos, vel);
        }
        true
    }

    #[inline]
    fn query_velocity(body: &RigidBody, pos: Vector, inv_dt: f32) -> Vector {
        debug_assert_eq!(*body.rotation(), Rotation::IDENTITY);
        if body.translation() == pos {
            Vector::ZERO
        } else {
            Self::translation_velocity(body.translation(), pos, body.local_center_of_mass(), inv_dt)
        }
    }

    #[inline]
    fn write_pose(body: &mut RigidBody, pos: Vector, velocity: Vector) {
        body.set_translation(pos, false);
        if velocity != body.linvel() {
            // Rapier 0.36 ignores set_linvel for position-based bodies.
            // Keep velocity control across query-only ticks. Switching
            // twice per update recomputes mass properties twice. Both modes
            // are kinematic to friction queries. Rejoin restores position
            // control before running the integrator.
            debug_assert!(body.is_kinematic());
            body.set_body_type(RigidBodyType::KinematicVelocityBased, false);
            body.set_linvel(velocity, false);
        }
    }

    fn mark_velocity_updates(
        active: &mut [u64],
        pending: &mut Vec<u64>,
        targets: &[CharacterId],
        edits: &[CharacterId],
        before_batch: usize,
    ) {
        let mark = |words: &mut [u64], ids: &[CharacterId]| {
            for id in ids {
                let i = id.0 as usize;
                words[i / 64] |= 1 << (i % 64);
            }
        };
        let (prefix, corrections) = edits.split_at(before_batch);
        if corrections.len() >= 512 && corrections.len() >= targets.len() / 8 {
            // A correction has already synchronized both poses. Subtract
            // those IDs from this batch only, without looking up the
            // scattered CharacterEntry of every target. Prefix edits remain
            // eligible even when a batch move overwrote the edited pose.
            pending.clear();
            pending.resize(active.len(), 0);
            mark(pending, targets);
            for id in corrections {
                let i = id.0 as usize;
                pending[i / 64] &= !(1 << (i % 64));
            }
            for (dst, &src) in active.iter_mut().zip(pending.iter()) {
                *dst |= src;
            }
        } else {
            mark(active, targets);
        }
        mark(active, prefix);
    }

    // The Full controller samples velocity_at_point on nearby capsules.
    // Visit the union of pending moves and previous movers, in slot order.
    // Post-batch corrections set both poses, so only a previous mover can
    // need a write there. Steps without a player leave velocities intact.
    fn interpolate(
        masks: &mut Vec<u64>,
        chars: &[Option<CharacterEntry>],
        bodies: &mut RigidBodySet,
        inv_dt: f32,
        mark_pending: impl FnOnce(&mut [u64]),
    ) {
        let _z = gwe_profiler::zone!("phys/rapier/query_velocity");
        if masks.is_empty() {
            // The solver last owned these velocities. Seed once, including
            // any character now stationary or outside the current batch.
            masks.resize(chars.len().div_ceil(64), u64::MAX);
        } else {
            mark_pending(masks);
        }
        for word in 0..masks.len() {
            #[cfg(all(target_arch = "x86_64", target_feature = "sse", not(miri)))]
            if let Some(&next) = masks.get(word + 1) {
                Self::prefetch_velocities(next, &chars[(word + 1) * 64..], bodies);
            }
            let mask = &mut masks[word];
            let slots = &chars[word * 64..];
            let mut active = std::mem::take(mask);
            while active != 0 {
                let index = active.trailing_zeros() as usize;
                let bit = 1u64 << index;
                active &= active - 1;
                let Some(Some(ch)) = slots.get(index) else { continue };
                let body = &bodies[ch.body];
                let velocity = Self::query_velocity(body, ch.position, inv_dt);
                if velocity != Vector::ZERO {
                    *mask |= bit;
                }
                if velocity != body.linvel() || body.translation() != ch.position
                    || body.next_position().translation != ch.position
                {
                    Self::write_pose(&mut bodies[ch.body], ch.position, velocity);
                }
            }
        }
    }

    // A queued pose can still be consumed by the full solver, even
    // mid-batch (e.g. another move or a topology change before step).
    #[inline]
    fn queue_translation(body: &mut RigidBody, target: Vector) {
        debug_assert!(body.is_kinematic());
        body.set_body_type(RigidBodyType::KinematicPositionBased, false);
        body.set_next_kinematic_translation(target);
    }

    // The prefix before a batch is published to both bodies and colliders.
    // Repeated edits, even a later batch move of the same character, must
    // publish the final pose exactly once.
    fn record_edit(&mut self, id: CharacterId, ch: &mut CharacterEntry, step: u64) {
        if ch.edited_step != step {
            self.edits.push(id);
            ch.edited_step = step;
        }
    }
}

#[cfg(feature = "parallel")]
impl CrowdStep {
    // One byte per request. Keep the writes in request order and combine
    // the other two flags eight at a time, even on big-endian targets.
    const WRITE: u8 = 1;
    const INVALID: u8 = 2;
    const REUSED: u8 = 4;
    const WALK_REUSED: u8 = 8;
    const MOTION_BLOCK: usize = 128;

    // Keep publication bounded even on very wide hosts. At 50k this
    // covers both 391 blocks on 12 workers and 625 on 21 workers.
    fn publish_motion_blocks(count: usize, workers: usize) -> bool {
        workers >= 8 && count <= workers.saturating_mul(48).min(1024)
    }

    // An early block can also be the last one to finish after a context
    // switch. Bound every claim, with 16-row granularity to avoid large
    // jumps as the pool width changes. Keep tiny pools on coarse blocks.
    fn motion_block(n: usize, width: usize) -> usize {
        if n < CROWD_STEP_MIN || width < 8 {
            return Self::MOTION_BLOCK;
        }
        let rows = n / width / 28;
        // Keep at least one full cache line of decision bytes per claim.
        // Smaller claims amplify queue traffic on medium crowds.
        (rows / 16 * 16).clamp(64, Self::MOTION_BLOCK)
    }

    // All timestamps are relative to the same batch. A long block and
    // the block that finishes last need not be the same one.
    fn motion_tail(samples: &[(u64, u64)], joined: u64) -> [u64; 6] {
        let (mut last, mut second, mut start) = (0, 0, 0);
        let (mut latest, mut longest) = (0, 0);
        for &(begin, end) in samples {
            latest = latest.max(begin);
            longest = longest.max(end.saturating_sub(begin));
            if end > last {
                second = last;
                last = end;
                start = begin;
            } else {
                second = second.max(end);
                if end == last {
                    start = start.min(begin);
                }
            }
        }
        [
            longest,
            joined.saturating_sub(last),
            latest,
            start,
            last.saturating_sub(start),
            last.saturating_sub(second.max(start)),
        ]
    }

    fn decision(row: &BatchMove) -> u8 {
        let write = row.target.is_some();
        let invalid = write && !row.position.is_finite();
        (u8::from(write) * Self::WRITE)
            | (u8::from(invalid) * Self::INVALID)
            | (u8::from(row.reused) * Self::REUSED)
            | (u8::from(row.walk_reused) * Self::WALK_REUSED)
    }

    fn defer_dense(&mut self, first: CharacterId) {
        self.defer_decisions(|offset| CharacterId(first.0 + offset));
    }

    fn defer_decisions(&mut self, character: impl Fn(u32) -> CharacterId) {
        let _bodies = gwe_profiler::zone!("phys/batch/apply_bodies");
        let mut reused = 0usize;
        let mut walks = 0usize;
        let (words, tail) = self.decisions.as_chunks::<8>();
        let mut last = [0; 8];
        last[..tail.len()].copy_from_slice(tail);
        for (i, &bytes) in words.iter().chain([&last]).enumerate() {
            let flags = u64::from_le_bytes(bytes);
            reused += (flags & u64::from_le_bytes([Self::REUSED; 8])).count_ones() as usize;
            walks += (flags & u64::from_le_bytes([Self::WALK_REUSED; 8])).count_ones() as usize;
            self.blocked |= flags & u64::from_le_bytes([Self::INVALID; 8]) != 0;
            let mut writes = flags & u64::from_le_bytes([Self::WRITE; 8]);
            while writes != 0 {
                let offset = i as u32 * 8 + writes.trailing_zeros() / 8;
                self.targets.push(character(offset));
                writes &= writes - 1;
            }
        }
        gwe_profiler::plot("phys/batch/body_writes", self.targets.len() as f64);
        gwe_profiler::plot("phys/batch/rest_reused", (reused - walks) as f64);
        gwe_profiler::plot("phys/batch/walk_reused", walks as f64);
    }

    // Each character owns a centred, unrotated Y capsule. Its controller
    // stores the exact same shape as the Rapier collider. Test the final
    // pose against the immutable BVH before any collider is published.
    // Translate the ordered endpoints first, then apply radius and margin
    // in separate operations to match Parry at floating-point boundaries.
    #[inline]
    fn capsule_bounds(
        shape: &Capsule,
        position: Vector,
        margin: f32,
    ) -> rapier3d::parry::bounding_volume::Aabb {
        use rapier3d::parry::bounding_volume::{Aabb, BoundingVolume};

        debug_assert!(shape.segment.a.y <= shape.segment.b.y);
        let radius = Vector::splat(shape.radius);
        Aabb::new(
            (position + shape.segment.a) - radius,
            (position + shape.segment.b) + radius,
        )
        .loosened(margin)
    }

    fn stage_colliders(
        staged: &mut ColliderStaging,
        edits: &[CharacterId],
        targets: &[CharacterId],
        chars: &[Option<CharacterEntry>],
        steps: u64,
        tree: &rapier3d::parry::partitioning::Bvh,
        colliders: &ColliderSet,
        prediction: f32,
    ) -> ColliderCounts {
        use rayon::prelude::*;

        let _filter = gwe_profiler::zone!("phys/rapier/query_filter");
        // Each worker owns a contiguous range in input order. Count
        // escapes there while the staged rows are still hot, so the
        // publisher only has to walk the update list once.
        let edit_blocks = edits.len().div_ceil(COLLIDER_BLOCK);
        let target_blocks = targets.len().div_ceil(COLLIDER_BLOCK);
        let change = |id: CharacterId, target: bool| {
            let ch = chars[id.0 as usize].as_ref().unwrap();
            if target && ch.edited_step == steps {
                return None;
            }
            let co = &colliders[ch.collider];
            if co.translation() == ch.position {
                return None;
            }
            debug_assert_eq!(co.parent(), Some(ch.body));
            debug_assert_eq!(co.position_wrt_parent(), Some(&Pose::IDENTITY));
            debug_assert_eq!(co.position().rotation, Rotation::IDENTITY);
            let bounds = Self::capsule_bounds(
                &ch.shape, ch.position, co.contact_skin() + prediction,
            );
            let escaped = (bounds.mins.is_finite() && bounds.maxs.is_finite()).then(|| {
                !tree.leaf_node(ch.collider.into_raw_parts().0)
                    .is_some_and(|node| node.contains_aabb(&bounds))
            });
            Some((ColliderUpdate { handle: ch.collider, position: ch.position }, escaped))
        };
        // Keep the edit/target boundary outside the hot loop. Each job
        // owns disjoint output slots, including the final partial block.
        // Bound its size so another worker can steal the remaining blocks.
        let (direct, pending) = staged.prepare(edit_blocks + target_blocks).split_at_mut(edit_blocks);
        let fill = |target, ids: &[CharacterId], block: &mut ColliderBlock| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/stage_colliders");
            block.rows.clear();
            block.escapes.clear();
            block.valid = true;
            for &id in ids {
                if let Some((update, escaped)) = change(id, target) {
                    if escaped == Some(true) {
                        block.escapes.push(update.handle);
                    }
                    // Invalid bounds require the original, unfiltered Rapier batch.
                    block.valid &= escaped.is_some();
                    block.rows.push(update);
                }
            }
        };
        let count = edit_blocks + target_blocks;
        let width = rayon::current_num_threads();
        if count >= 64 && width >= 4 {
            // Do not wait on intermediate reductions while competing with
            // body velocities. A single barrier publishes all output blocks.
            let grain = count.div_ceil(width * 4);
            rayon::in_place_scope(|scope| {
                let fill = &fill;
                for (target, ids, blocks) in [(false, edits, direct), (true, targets, pending)] {
                    for (ids, out) in ids.chunks(COLLIDER_BLOCK * grain).zip(blocks.chunks_mut(grain)) {
                        scope.spawn(move |_| {
                            for (chunk, block) in ids.chunks(COLLIDER_BLOCK).zip(out) {
                                fill(target, chunk, block);
                            }
                        });
                    }
                }
            });
        } else {
            edits.par_chunks(COLLIDER_BLOCK).zip(direct.par_iter_mut())
                .map(|pair| (false, pair))
                .chain(targets.par_chunks(COLLIDER_BLOCK).zip(pending.par_iter_mut())
                    .map(|pair| (true, pair)))
                .with_max_len(1)
                .for_each(|(target, (ids, block))| fill(target, ids, block));
        }
        let mut counts = ColliderCounts::EMPTY;
        for block in staged.active() {
            counts.moved += block.rows.len();
            counts.escapes += block.escapes.len();
            counts.valid &= block.valid;
        }
        counts
    }

    // On large player steps the BVH branch has its own parallel preparation
    // and refit. Feed those jobs from the current worker and let another
    // worker steal the independent body writes. Both must finish before rejoin.
    fn publish_parallel(
        colliders_first: bool,
        bodies: impl FnOnce() + Send,
        colliders: impl FnOnce() -> usize + Send,
    ) -> usize {
        let start = gwe_profiler::enabled().then(std::time::Instant::now);
        let elapsed = || start.map_or(0, |t| t.elapsed().as_nanos() as u64);
        let publish = || {
            bodies();
            elapsed()
        };
        let update = || (colliders(), elapsed());
        let (body_end, (moved, collider_end)) = if colliders_first {
            let (collision, body_end) = rayon::join(update, publish);
            (body_end, collision)
        } else {
            rayon::join(publish, update)
        };
        if start.is_some() {
            // End offsets include scheduling. The gaps measure exposed
            // branch work and the final handoff, not CPU idle time.
            let joined = elapsed();
            for (name, value) in [
                ("mt/rapier/bodies_end_ms", body_end),
                ("mt/rapier/colliders_end_ms", collider_end),
                ("mt/rapier/after_bodies_ms", collider_end.saturating_sub(body_end)),
                ("mt/rapier/after_colliders_ms", body_end.saturating_sub(collider_end)),
                ("mt/rapier/join_tail_ms", joined.saturating_sub(body_end.max(collider_end))),
            ] {
                gwe_profiler::record_ns(name, value);
                gwe_profiler::plot(name, value as f64 * 1e-6);
            }
        }
        moved
    }

    fn publish_staged(
        staged: &ColliderStaging,
        colliders: &mut ColliderSet,
        modified: &mut Vec<ColliderHandle>,
        required_prefix: usize,
        stable_leaves: Option<usize>,
        counts: ColliderCounts,
    ) -> usize {
        let ColliderCounts { moved: count, escapes, valid } = counts;
        // Keep Rapier 0.36's insertion regime and encounter order. Pad
        // bulk updates with the earliest contained leaves. A sparse
        // batch already below the reinsertion threshold cannot cross it
        // by dropping contained leaves. Use the actual, unchanged tree
        // size for that decision. If no leaf escapes, both paths would
        // leave every leaf untouched, even above the threshold.
        let minimum = stable_leaves.unwrap_or_else(|| colliders.len()).div_ceil(16);
        gwe_profiler::plot("phys/rapier/query_escapes", escapes as f64);
        if count == 0 {
            return 0;
        }
        if valid && escapes == 0 && stable_leaves.is_some() {
            // The complete batch fits its existing leaves. Only the required
            // direct edits belong in the list. Avoid an extra Rayon join and
            // a second scan through all the empty or contained rows.
            modified.extend(staged.updates().take(required_prefix).map(|row| row.handle));
            Self::write_staged(staged, colliders);
            return count;
        }
        let sparse = stable_leaves.is_some() && count < minimum;
        let mut padding = if valid && sparse {
            required_prefix
        } else if valid && (stable_leaves.is_some() || count >= minimum + 512) {
            // With a known tree size even a partial batch just above
            // the threshold can omit every excess contained leaf.
            // Always forward the initial direct edits (e.g. the player),
            // even if the crowd alone already fills the bulk update.
            minimum.saturating_sub(escapes).max(required_prefix)
        } else {
            count
        };
        // The two counts bound the output exactly, even if a required
        // prefix is longer than the number of contained rows.
        modified.reserve(count.min(escapes + padding));
        // Once the required bulk padding is complete, whole blocks can
        // supply their compact escape lists directly, in original order.
        let mut build_list = || {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/query_bvh_list");
            for block in staged.active() {
                if padding == 0 {
                    modified.extend_from_slice(&block.escapes);
                    continue;
                }
                // Only one block can straddle the padding boundary. Keep
                // the other pose rows compact and copy whole runs of handles.
                let contained = block.rows.len() - block.escapes.len();
                if padding >= contained {
                    modified.extend(block.rows.iter().map(|row| row.handle));
                    padding -= contained;
                    continue;
                }
                // The escape list is an ordered subsequence of unique rows.
                // Emit the required prefix, then just the remaining escapes.
                let mut escapes = block.escapes.as_slice();
                for row in &block.rows {
                    modified.push(row.handle);
                    if escapes.first() == Some(&row.handle) {
                        escapes = &escapes[1..];
                    } else {
                        padding -= 1;
                        if padding == 0 {
                            break;
                        }
                    }
                }
                modified.extend_from_slice(escapes);
            }
        };
        if colliders.len() >= LARGE_CROWD_BODIES && count >= 4096 {
            rayon::join(|| Self::write_staged(staged, colliders), build_list);
        } else {
            build_list();
            Self::write_staged(staged, colliders);
        }
        count
    }

    fn write_staged(staged: &ColliderStaging, colliders: &mut ColliderSet) {
        // Writes must stay ordered, but the next block's scattered collider
        // poses can be fetched while publishing the current block. Use
        // shared indexing for hints: IndexMut itself records a modification.
        #[cfg(all(target_arch = "x86_64", target_feature = "sse", not(miri)))]
        {
            use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
            const BLOCK: usize = 32;
            // Carry lookahead over partial and empty staging blocks.
            // Sparse edits often leave fewer than BLOCK rows per input block.
            let mut chunks = staged.active().iter().flat_map(|b| b.rows.chunks(BLOCK)).peekable();
            while let Some(rows) = chunks.next() {
                if let Some(&next) = chunks.peek() {
                    for change in next {
                        let co = &colliders[change.handle];
                        // SAFETY: SSE is enabled. Both addresses point into
                        // a live collider, and prefetch does not write to it.
                        unsafe {
                            _mm_prefetch(std::ptr::from_ref(co).cast(), _MM_HINT_T0);
                            _mm_prefetch(std::ptr::from_ref(co.position()).cast(), _MM_HINT_T0);
                        }
                    }
                }
                for change in rows.iter() {
                    colliders[change.handle].set_translation(change.position);
                }
            }
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "sse", not(miri))))]
        for change in staged.updates() {
            colliders[change.handle].set_translation(change.position);
        }
    }
}

impl RapierPhysicsWorld {
    /// Attach cosmetic material names in accepted triangle order.
    pub fn set_triangle_materials<'a>(
        &mut self,
        body: BodyId,
        ids: impl Iterator<Item = u16>,
        names: impl Iterator<Item = (u32, &'a str)>,
    ) {
        use gwe_physics::ImpactSurface::*;
        let Some(entry) = self.bodies_by_id.get(&body) else { return };
        let handle = entry.collider;
        let Some(mesh) = self.colliders[handle].shape().as_trimesh() else { return };
        self.terrain_probes.rays.take();
        self.triangle_surfaces.remove(&handle);
        let mut classes = Vec::new();
        for (id, name) in names {
            let Ok(id) = u16::try_from(id) else { continue };
            let index = usize::from(id);
            let lower = name.to_ascii_lowercase();
            let leaf = lower.rsplit(['/', '\\']).next().unwrap_or("");
            let class = match leaf {
                "metal" | "metal_pipe" | "metal_plate" | "tin" | "setka_rabica" => Metal,
                "wood" | "wooden_board" | "tree_trunk" => Wood,
                "concrete" | "bricks" | "asphalt" | "flooring_tile" | "stucco" | "shifer" => Masonry,
                "earth" | "earth_death" | "earth_slide" | "sand" | "grass" | "gravel" | "dirt" => Soil,
                "glass" => Glass,
                _ => continue,
            };
            if classes.len() <= index {
                classes.resize(index + 1, None);
            }
            classes[index] = Some(class);
        }
        let ids: Vec<_> = ids.collect();
        if ids.len() == mesh.indices().len() {
            self.triangle_surfaces.insert(handle, Arc::new(TriangleMaterials { ids, classes }));
        }
    }

    /// Probe the support under a confirmed player contact. A closer unlabelled
    /// solid (e.g. a moving platform) must mask the level underneath it.
    pub fn footstep_material(&self, feet: Vec3) -> Option<u16> {
        if self.triangle_surfaces.is_empty() || !feet.is_finite() {
            return None;
        }
        let _zone = gwe_profiler::zone!("phys/footstep");
        let solid = |handle: ColliderHandle, co: &Collider| {
            !co.is_sensor() && !self.collider_character.contains_key(&handle)
        };
        let queries = self.query_pipeline(QueryFilter::default().groups(GAMEPLAY_GROUPS).predicate(&solid));
        let ray = Ray::new(to_vec(feet + Vec3::Y * 0.15), -Vector::Y);
        let (handle, hit) = queries.cast_ray_and_get_normal(&ray, 0.45, true)?;
        self.triangle_surfaces.get(&handle)?.ids.get(hit.subshape as usize).copied()
    }

    /// Publish an authoritative player capsule to movement queries immediately.
    /// The server player world does not run the general physics pipeline.
    pub fn publish_character_collision(&mut self, id: CharacterId, active: bool) {
        let Some(ch) = self.character(id) else { return };
        let (body, collider, position) = (ch.body, ch.collider, ch.position);
        let groups = if active { GAMEPLAY_GROUPS } else { InteractionGroups::none() };
        if self.colliders[collider].collision_groups() != groups {
            self.colliders[collider].set_collision_groups(groups);
        }
        if !active {
            return;
        }
        let pose = Pose::from_translation(position);
        if *self.bodies[body].position() != pose || *self.bodies[body].next_position() != pose {
            self.bodies[body].set_position(pose, true);
        }
        if *self.colliders[collider].position() != pose {
            self.colliders[collider].set_position(pose);
        }
        self.broad_phase.set_aabb(
            &self.integration_parameters,
            collider,
            self.colliders[collider].compute_aabb(),
        );
    }

    /// Identify the shooter's mirror capsule in the simulation world.
    pub fn network_character_for_owner(&self, owner: u32) -> Option<CharacterId> {
        self.network_character_proxies.iter()
            .find_map(|&(key, id)| (key == owner).then_some(id))
    }

    /// Replace the remote player capsules in this level's local physics world.
    /// These colliders participate in controller casts without exerting forces
    /// on locally simulated props.
    pub fn sync_network_character_proxies(
        &mut self,
        poses: &[(u32, Vec3)],
        half_height: f32,
        radius: f32,
    ) -> Result<(), PhysicsError> {
        let mut i = 0;
        while i < self.network_character_proxies.len() {
            let (peer, id) = self.network_character_proxies[i];
            if poses.iter().any(|&(key, _)| key == peer) {
                i += 1;
            } else {
                self.remove_character(id)?;
                self.network_character_proxies.swap_remove(i);
            }
        }
        for &(peer, center) in poses {
            let id = match self.network_character_proxies.iter().find(|&&(key, _)| key == peer) {
                Some(&(_, id)) => id,
                None => {
                    let desc = CharacterControllerDesc::human(center).with_capsule(half_height, radius);
                    let id = self.create_character(&desc)?;
                    let collider = self.character(id).expect("new character exists").collider;
                    self.colliders[collider].set_solver_groups(InteractionGroups::none());
                    self.network_character_proxies.push((peer, id));
                    id
                }
            };
            let ch = self.characters[id.0 as usize].as_mut().expect("registered proxy exists");
            ch.position = to_vec(center);
            self.publish_character_collision(id, true);
        }
        Ok(())
    }

    /// Network owner key of a remote capsule, if this character is a proxy.
    pub fn network_character_owner(&self, character: CharacterId) -> Option<u32> {
        self.network_character_proxies.iter()
            .find_map(|&(owner, id)| (id == character).then_some(owner))
    }

    /// Release every remote capsule when the local world leaves a session.
    pub fn clear_network_character_proxies(&mut self) -> Result<(), PhysicsError> {
        while let Some(&(_, id)) = self.network_character_proxies.last() {
            self.remove_character(id)?;
            self.network_character_proxies.pop();
        }
        Ok(())
    }

    // Restores, teleports and contact corrections set both poses immediately.
    fn sync_character_pose(&mut self, id: CharacterId) {
        let ch = self.characters[id.0 as usize].as_mut().unwrap();
        if self.terrain.is_some() {
            self.crowd.record_edit(id, ch, self.steps);
        }
        // Character bodies never rotate. Rapier updates both the current
        // and queued translation, including an override of a pending move.
        let body = &mut self.bodies[ch.body];
        debug_assert_eq!(*body.rotation(), Rotation::IDENTITY);
        debug_assert_eq!(body.next_position().rotation, Rotation::IDENTITY);
        body.set_translation(ch.position, true);
    }

    fn flush_crowd_targets(&mut self) {
        if !self.crowd.pending {
            return;
        }
        // A full step still needs the old pose for kinematic velocity.
        for id in self.crowd.targets.drain(..) {
            if let Some(ch) = &self.characters[id.0 as usize] {
                CrowdStep::queue_translation(&mut self.bodies[ch.body], ch.position);
            }
        }
        self.crowd.pending = false;
        self.crowd.blocked = true;
    }

    // In a fresh static level the only new colliders are kinematic
    // capsules. Build their query index without integrating any body.
    fn register_crowd(&mut self, tree: &mut BroadPhaseBvh) {
        let _z = gwe_profiler::zone!("phys/rapier/register_crowd");
        // Parry 0.31 inserts new leaves without its usual motion margin.
        // Allow 5 cm per side for the first grounding pass. This pipeline
        // only indexes the initial kinematic crowd against static terrain.
        // Actual shapes, casts and every regular step keep their own settings.
        const SPAWN_PADDING: f32 = 0.05;
        rapier3d::pipeline::CollisionPipeline::new().step(
            self.integration_parameters.prediction_distance().max(2.0 * SPAWN_PADDING),
            &mut self.islands,
            tree,
            &mut self.narrow_phase,
            &mut self.bodies,
            &mut self.colliders,
            &(),
            &(),
        );
    }

    fn step_crowd(&mut self, single_move: bool, spawning: bool) {
        #[cfg(feature = "parallel")]
        let single_terrain = self.terrain.as_ref().is_some_and(|terrain| terrain.liquid.is_none());
        let single_move = single_move || spawning;
        // A wider change-detection margin lets a walking capsule stay in
        // its BVH leaf across more query steps. Only the index is padded:
        // the collider, prediction distance and controller stay unchanged.
        let previous_margin = self.broad_phase.adaptive_change_detection_margin;
        self.broad_phase.adaptive_change_detection_margin = true;
        let _z = gwe_profiler::zone!("phys/rapier/query_step");
        let crowd = &mut self.crowd;
        gwe_profiler::plot("phys/rapier/query_targets", crowd.targets.len() as f64);
        let params = IntegrationParameters {
            normalized_prediction_distance: self.integration_parameters.prediction_distance(),
            dt: 0.0,
            ..Default::default()
        };
        let inv_dt = self.integration_parameters.inv_dt();
        let poses = gwe_profiler::zone!("phys/rapier/query_publish");
        let chars = &self.characters;
        let steps = self.steps;
        // Insertions after initial registration require a full step. Edits
        // precede batch targets, and each modified slot occurs exactly once.
        let entry = |id: &CharacterId| chars[id.0 as usize].as_ref().unwrap();
        let targets = crowd
            .targets
            .iter()
            .map(entry)
            .filter(|ch| ch.edited_step != steps);
        let ordered = crowd.edits.iter().map(entry).chain(targets.clone());
        let modified = &mut crowd.modified;
        modified.clear();
        // One centred capsule per position-controlled body. The two sets
        // have independent change lists. Both read final controller
        // positions. Only the collider worker may write to the BVH.
        let colliders = &mut self.colliders;
        let publish = |colliders: &mut ColliderSet,
                       modified: &mut Vec<ColliderHandle>,
                       ch: &CharacterEntry,
                       position: Vector| {
            if colliders[ch.collider].translation() != position {
                let co = &mut colliders[ch.collider];
                debug_assert_eq!(co.parent(), Some(ch.body));
                debug_assert_eq!(co.position_wrt_parent(), Some(&Pose::IDENTITY));
                co.set_translation(position);
                modified.push(ch.collider);
            }
        };
        let masks = &mut crowd.velocity_masks;
        let prefix = &crowd.edits[..crowd.edits_before_batch];
        let mut publish_bodies = |bodies: &mut RigidBodySet| {
            if single_move {
                #[cfg(feature = "parallel")]
                if spawning && single_terrain && crowd.targets.len() >= CROWD_STEP_MIN
                    && rayon::current_num_threads() > 1
                    && CrowdStep::publish_spawn(masks, chars, bodies, inv_dt)
                {
                    return;
                }
                CrowdStep::interpolate(masks, chars, bodies, inv_dt, |active| {
                    CrowdStep::mark_velocity_updates(
                        active,
                        &mut crowd.pending_masks,
                        &crowd.targets,
                        &crowd.edits,
                        crowd.edits_before_batch,
                    );
                });
            } else {
                // sync_character_pose already wrote the post-batch edits.
                for ch in prefix.iter().map(entry).chain(targets.clone()) {
                    bodies[ch.body].set_translation(ch.position, false);
                }
            }
        };
        let bodies = &mut self.bodies;
        #[cfg(feature = "parallel")]
        let split = crowd.edits.len() + crowd.targets.len() >= 2048
            && rayon::current_num_threads() > 1;
        #[cfg(not(feature = "parallel"))]
        let split = false;
        // Interpolation typically outlasts collider publication. In this world
        // the only bodies are fixed level geometry and position-controlled characters
        // (index_terrain). With default collision types every possible pair is
        // rejected, even when Rapier treats a missing parent as fixed. There is
        // no soft CCD or motion margin on the capsules. Thus Rapier 0.36's BVH
        // can update with an empty body set, without racing the velocity writes.
        // Never apply this to mixed worlds, sensors or custom collision types.
        let overlap = split && single_move;
        crowd.events.clear();
        #[cfg(feature = "parallel")]
        let parallel_moved = if split {
            let moved = CrowdStep::publish_parallel(
                overlap && !spawning && bodies.len() >= LARGE_CROWD_BODIES,
                || {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/query_bodies");
                    publish_bodies(bodies);
                },
                || {
                    let empty = RigidBodySet::new();
                    let view = self.broad_phase.as_query_pipeline(
                        self.narrow_phase.query_dispatcher(),
                        &empty,
                        colliders,
                        QueryFilter::default().groups(GAMEPLAY_GROUPS),
                    );
                    let counts = CrowdStep::stage_colliders(
                        &mut crowd.staged,
                        &crowd.edits,
                        &crowd.targets,
                        chars,
                        steps,
                        view.bvh,
                        colliders,
                        params.prediction_distance() * 0.5,
                    );
                    let stable_leaves = (!spawning && crowd.departed.is_empty())
                        .then(|| view.bvh.leaf_count() as usize);
                    let moved = {
                        let _writes = gwe_profiler::zone!("phys/rapier/query_writes");
                        let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/query_colliders");
                        CrowdStep::publish_staged(
                            &crowd.staged,
                            colliders,
                            modified,
                            if spawning { prefix.len() } else { 0 },
                            stable_leaves,
                            counts,
                        )
                    };
                    if overlap {
                        let _bvh = gwe_profiler::zone!("phys/rapier/query_bvh");
                        let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/query_collision");
                        // Classify the actual input, not Rapier's internal choice
                        // of refit or reinsertion (which also depends on history).
                        let _input = match stable_leaves {
                            None => gwe_profiler::zone!("phys/rapier/bvh/topology"),
                            Some(_) if modified.is_empty() => gwe_profiler::zone!("phys/rapier/bvh/empty"),
                            Some(n) if modified.len() < n.div_ceil(16) =>
                                gwe_profiler::zone!("phys/rapier/bvh/sparse"),
                            Some(_) => gwe_profiler::zone!("phys/rapier/bvh/bulk"),
                        };
                        self.broad_phase.update(
                            &params, colliders, &empty, modified, &crowd.departed, &mut crowd.events,
                        );
                    }
                    moved
                },
            );
            Some(moved)
        } else {
            None
        };
        #[cfg(not(feature = "parallel"))]
        let parallel_moved: Option<usize> = None;
        let moved = parallel_moved.unwrap_or_else(|| {
            publish_bodies(bodies);
            for ch in ordered {
                publish(colliders, modified, ch, ch.position);
            }
            modified.len()
        });
        gwe_profiler::plot("phys/rapier/query_moved", moved as f64);
        crowd.edits.clear();
        crowd.targets.clear();
        crowd.pending = false;
        crowd.was_query_only = true;
        drop(poses);

        // Same prediction distance and zero sweep as CollisionPipeline. Rapier
        // tracks writes to both sets until the next full step. Only pass THIS
        // tick's changes to the BVH, once each, including teleports.
        gwe_profiler::plot("phys/rapier/query_colliders", crowd.modified.len() as f64);
        if !overlap {
            let _z = gwe_profiler::zone!("phys/rapier/query_collision");
            self.broad_phase.update(
                &params,
                &self.colliders,
                &self.bodies,
                &crowd.modified,
                &crowd.departed,
                &mut crowd.events,
            );
        }
        self.broad_phase.adaptive_change_detection_margin = previous_margin;
        // Default collision types exclude kinematic/kinematic and kinematic/fixed.
        crowd.departed.clear();
        debug_assert!(crowd.events.is_empty());
    }
}

const TERRAIN_PROBE_THRESHOLD: usize = 8192;

struct TerrainIndex {
    query_bvh: BroadPhaseBvh,
    floor: ColliderHandle,
    liquid: Option<ColliderHandle>,
}

// A world-only query against indexed terrain sees immutable static
// geometry. Reuse its exact results across sweeps, workers and ticks, only
// until invalidate_terrain. A busy slot is a miss, never a worker barrier.
type ProbeSlots<T, const N: usize, const WAYS: usize = 1> =
    std::sync::OnceLock<Box<[std::sync::Mutex<[Option<([u32; N], T)>; WAYS]>]>>;

#[derive(Default)]
struct TerrainProbes {
    // Repeated shifts in dense groups collide in the same slot. Retain
    // two exact results for contact capsules and their support rays.
    capsules: ProbeSlots<bool, 5, 2>,
    // Keep a second exact key for repeated slides, fan casts and ground
    // probes. Movement and contact checks evict only their own rows.
    walk: ProbeSlots<bool, 5, 2>,
    fans: ProbeSlots<FanHit, 15, 2>,
    steps: ProbeSlots<Option<Vector>, 17>,
    rays: ProbeSlots<RaycastResult, 7, 2>,
    ground: ProbeSlots<Option<(f32, Vector, ColliderHandle, bool)>, 7, 2>,
}

// Fast movement tests sensors as well. Callers that need only solid
// geometry must reject sensors before consulting this unfiltered cache.
fn terrain_capsule<const WAYS: usize>(
    meshes: WalkMeshes<'_>,
    slots: Option<&ProbeSlots<bool, 5, WAYS>>,
    center: Vector,
    half_height: f32,
    radius: f32,
) -> bool {
    use rapier3d::parry::query::details::intersection_test_support_map_support_map;
    use rapier3d::parry::shape::Shape;
    // Same triangle-first GJK as Parry's composite dispatcher. The
    // identity meshes let us traverse their BVHs directly.
    let query = || {
        let shape = Capsule::new_y(half_height, radius);
        let pose = Pose::from_translation(center);
        let bounds = shape.compute_aabb(&pose);
        let intersects = |mesh: WalkMesh<'_>| {
            mesh.shape.bvh().intersect_aabb(&bounds).any(|id| {
                intersection_test_support_map_support_map(&pose, &mesh.shape.triangle(id), &shape)
            })
        };
        intersects(meshes.floor) || meshes.liquid.is_some_and(intersects)
    };
    if let Some(slots) = slots {
        terrain_query(
            slots,
            [center.x, center.y, center.z, half_height, radius],
            query,
        )
    } else {
        query()
    }
}

const PROBE_BITS: u32 = 15;

fn prepare_probes<T: Copy, const N: usize, const WAYS: usize>(
    slots: &ProbeSlots<T, N, WAYS>,
) -> &[std::sync::Mutex<[Option<([u32; N], T)>; WAYS]>] {
    slots.get_or_init(|| {
        (0..1 << PROBE_BITS)
            .map(|_| std::sync::Mutex::new([None; WAYS]))
            .collect()
    })
}

impl TerrainProbes {
    // Keep allocation and OnceLock contention out of the first parallel
    // batch. No synthetic queries, no results inserted before movement.
    fn prepare_walk(&self) {
        prepare_probes(&self.ground);
        prepare_probes(&self.fans);
        prepare_probes(&self.steps);
        prepare_probes(&self.walk);
    }
}

fn terrain_query<T: Copy, const N: usize, const WAYS: usize>(
    slots: &ProbeSlots<T, N, WAYS>,
    input: [f32; N],
    query: impl FnOnce() -> T,
) -> T {
    let key = input.map(f32::to_bits);
    let hash = key.iter().fold(0u32, |h, v| h.rotate_left(9) ^ v);
    let slots = prepare_probes(slots);
    let index = (hash.wrapping_mul(0x9e37_79b9) >> (32 - PROBE_BITS)) as usize;
    let Ok(mut entry) = slots[index].try_lock() else {
        return query();
    };
    for i in 0..WAYS {
        if let Some((old, result)) = entry[i] {
            if old == key {
                entry.swap(0, i);
                return result;
            }
        }
    }
    let result = query();
    entry.rotate_right(1);
    entry[0] = Some((key, result));
    result
}

impl Default for RapierPhysicsWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl RapierPhysicsWorld {
    /// Creates an empty world with Earth gravity (`(0, -9.81, 0)`).
    pub fn new() -> Self {
        Self::with_gravity(Vec3::new(0.0, -9.81, 0.0))
    }

    /// Creates an empty world with custom gravity (m/s^2).
    pub fn with_gravity(gravity: Vec3) -> Self {
        Self {
            gravity: to_vec(gravity),
            integration_parameters: IntegrationParameters::default(),
            pipeline: PhysicsPipeline::new(),
            crowd: CrowdStep::default(),
            islands: IslandManager::new(),
            broad_phase: BroadPhaseBvh::new(),
            guard_walk: false,
            terrain: None,
            split_liquid_fast: false,
            liquid: None,
            ignore_liquid: false,
            local_ice_ready: false,
            terrain_probes: TerrainProbes::default(),
            narrow_phase: NarrowPhase::new(),
            bodies: RigidBodySet::new(),
            colliders: ColliderSet::new(),
            impulse_joints: ImpulseJointSet::new(),
            multibody_joints: MultibodyJointSet::new(),
            soft_bodies: SoftBodySet::new(),
            ccd_solver: CCDSolver::new(),
            bodies_by_id: HashMap::new(),
            query_platforms: HashMap::new(),
            body_id_by_handle: HashMap::new(),
            triangle_surfaces: HashMap::new(),
            collider_body: HashMap::new(),
            joints: HashMap::new(),
            characters: Vec::new(),
            collider_character: HashMap::new(),
            network_character_proxies: Vec::new(),
            batch_computed: Vec::new(),
            #[cfg(feature = "parallel")]
            filter_body_writes: match std::env::var("GWE_MT_BODY_WRITES").as_deref() {
                Ok("changed") | Err(std::env::VarError::NotPresent) => true,
                Ok("all") => false,
                _ => {
                    eprintln!("Invalid GWE_MT_BODY_WRITES (changed, all), using all");
                    false
                }
            },
            batch_seen: Vec::new(),
            batch_epoch: 0,
            #[cfg(feature = "parallel")]
            batch_pos: Vec::new(),
            next_body_id: 0,
            next_character_id: 0,
            next_joint_id: 0,
            steps: 0,
        }
    }

    /// Adds a constraint between two bodies (ragdoll / hinge). Backend extension.
    ///
    /// The whole descriptor (non-finite anchors/axis, degenerate axis, limits, self-joint) is
    /// validated before the joint sets are touched: a rejected call creates no constraint.
    pub fn add_joint(&mut self, desc: &JointDesc) -> Result<JointId, PhysicsError> {
        if desc.body1 == desc.body2 {
            return Err(PhysicsError::InvalidArgument(
                "joint cannot connect a body to itself",
            ));
        }
        // Validate kind arguments up front (local frames, axis, limits) before any insertion.
        match desc.kind {
            JointKind::Spherical { anchor1, anchor2 } => {
                checked_anchor(anchor1)?;
                checked_anchor(anchor2)?;
            }
            JointKind::Revolute {
                axis,
                anchor1,
                anchor2,
                limits,
            } => {
                checked_axis(axis)?;
                checked_anchor(anchor1)?;
                checked_anchor(anchor2)?;
                if let Some([lo, hi]) = limits {
                    if !lo.is_finite() || !hi.is_finite() || lo > hi {
                        return Err(PhysicsError::InvalidArgument(
                            "revolute limits must be finite and lo <= hi",
                        ));
                    }
                }
            }
            JointKind::Fixed { anchor1, anchor2 } => {
                checked_anchor(anchor1)?;
                checked_anchor(anchor2)?;
            }
        }
        let b1 = self
            .bodies_by_id
            .get(&desc.body1)
            .ok_or(PhysicsError::InvalidBody(desc.body1))?
            .handle;
        let b2 = self
            .bodies_by_id
            .get(&desc.body2)
            .ok_or(PhysicsError::InvalidBody(desc.body2))?
            .handle;
        let next = self.next_joint_id.checked_add(1)
            .ok_or(PhysicsError::InvalidArgument("joint id space exhausted"))?;
        let handle = match desc.kind {
            JointKind::Spherical { anchor1, anchor2 } => {
                let joint = SphericalJointBuilder::new()
                    .local_anchor1(to_vec(anchor1))
                    .local_anchor2(to_vec(anchor2))
                    .contacts_enabled(false)
                    .build();
                self.impulse_joints.insert(b1, b2, joint, true)
            }
            JointKind::Revolute {
                axis,
                anchor1,
                anchor2,
                limits,
            } => {
                let axis = checked_axis(axis)?;
                let mut builder = RevoluteJointBuilder::new(axis)
                    .local_anchor1(to_vec(anchor1))
                    .local_anchor2(to_vec(anchor2))
                    .contacts_enabled(false);
                if let Some([lo, hi]) = limits {
                    builder = builder.limits([lo, hi]);
                }
                self.impulse_joints.insert(b1, b2, builder.build(), true)
            }
            JointKind::Fixed { anchor1, anchor2 } => {
                let joint = FixedJointBuilder::new()
                    .local_anchor1(to_vec(anchor1))
                    .local_anchor2(to_vec(anchor2))
                    .contacts_enabled(false)
                    .build();
                self.impulse_joints.insert(b1, b2, joint, true)
            }
        };
        let id = JointId(self.next_joint_id);
        self.next_joint_id = next;
        // Keep the reverse key on the constraint itself for O(degree) removal.
        self.impulse_joints.get_mut(handle, false).expect("just inserted").data.user_data =
            u128::from(id.0);
        self.joints.insert(id, handle);
        Ok(id)
    }

    /// Removes a constraint created by [`Self::add_joint`].
    pub fn remove_joint(&mut self, id: JointId) -> Result<(), PhysicsError> {
        let handle = self
            .joints
            .remove(&id)
            .ok_or(PhysicsError::InvalidArgument("unknown joint id"))?;
        self.impulse_joints.remove(handle, true);
        Ok(())
    }

    /// Inserts a dynamic visual body that contacts fixed geometry and other
    /// cosmetic bodies. Gameplay casts and moving bodies ignore it.
    pub fn add_cosmetic_body(&mut self, desc: &BodyDesc) -> Result<BodyId, PhysicsError> {
        if desc.kind != BodyKind::Dynamic {
            return Err(PhysicsError::InvalidArgument("cosmetic bodies must be dynamic"));
        }
        self.insert_body(desc, true)
    }

    /// Teleport a position-based kinematic body and make its collider visible to
    /// scene queries before the next physics step. The regular step still
    /// processes body changes and broad-phase pairs.
    pub fn publish_kinematic_pose(
        &mut self,
        id: BodyId,
        transform: Transform,
    ) -> Result<(), PhysicsError> {
        let pose = checked_pose(transform)?;
        let entry = *self.bodies_by_id.get(&id).ok_or(PhysicsError::InvalidBody(id))?;
        if entry.kind != BodyKind::Kinematic {
            return Err(PhysicsError::InvalidArgument("published body must be kinematic"));
        }
        if *self.bodies[entry.handle].position() != pose
            || *self.bodies[entry.handle].next_position() != pose
        {
            self.bodies[entry.handle].set_position(pose, true);
        }
        if *self.colliders[entry.collider].position() != pose {
            self.colliders[entry.collider].set_position(pose);
        }
        self.broad_phase.set_aabb(
            &self.integration_parameters,
            entry.collider,
            self.colliders[entry.collider].compute_aabb(),
        );
        Ok(())
    }

    /// Whether a live body has gone to sleep in the last physics step.
    pub fn body_sleeping(&self, id: BodyId) -> bool {
        self.bodies_by_id
            .get(&id)
            .is_some_and(|entry| self.bodies[entry.handle].is_sleeping())
    }

    fn insert_body(&mut self, desc: &BodyDesc, cosmetic: bool) -> Result<BodyId, PhysicsError> {
        desc.validate()?;
        // Validate the pose (including quaternion length) before building anything or
        // touching the world sets.
        let pose = checked_pose(Transform::new(desc.position, desc.rotation))?;
        // Build the collider first: trimesh conversion may fail before any state is mutated.
        let mut collider_builder = build_collider(desc)?;
        if cosmetic {
            collider_builder = collider_builder.collision_groups(COSMETIC_GROUPS);
        } else if desc.kind != BodyKind::Static {
            collider_builder = collider_builder.collision_groups(GAMEPLAY_GROUPS);
        }

        let mut rb = match desc.kind {
            BodyKind::Static => RigidBodyBuilder::fixed(),
            BodyKind::Kinematic => RigidBodyBuilder::kinematic_position_based(),
            BodyKind::Dynamic => RigidBodyBuilder::dynamic()
                .linear_damping(desc.linear_damping)
                .angular_damping(desc.angular_damping)
                .gravity_scale(desc.gravity_scale)
                .ccd_enabled(desc.ccd),
        };
        rb = rb.pose(pose);
        if desc.lock_rotations {
            rb = rb.lock_rotations();
        }
        if desc.lock_translations {
            rb = rb.lock_translations();
        }

        let handle = self.bodies.insert(rb);
        let collider = self
            .colliders
            .insert_with_parent(collider_builder, handle, &mut self.bodies);

        let id = BodyId(self.next_body_id);
        self.next_body_id += 1;
        self.bodies_by_id.insert(
            id,
            BodyEntry {
                handle,
                collider,
                kind: desc.kind,
            },
        );
        if !cosmetic {
            self.invalidate_terrain();
        }
        self.body_id_by_handle.insert(handle, id);
        self.collider_body.insert(collider, id);
        Ok(id)
    }

    /// Number of live constraints.
    pub fn joint_count(&self) -> usize {
        self.impulse_joints.len()
    }

    fn invalidate_terrain(&mut self) {
        if self.terrain.take().is_some() {
            self.terrain_probes = TerrainProbes::default();
            self.batch_computed.clear();
        }
    }

    // Publish only registered static geometry, with no other gameplay bodies.
    // CharacterScene's standalone colliders are not levels.
    fn index_terrain(&mut self) {
        let count = self.bodies_by_id.len();
        if self.terrain.is_some() || self.colliders.len() != self.collider_character.len() + count {
            return;
        }
        let liquid = match count {
            1 if self.liquid.is_none() => None,
            2 if self.split_liquid_fast && self.liquid.is_some() => self.liquid,
            _ => return,
        };
        let committed = self.query_pipeline(QueryFilter::default()).bvh;
        let mut floor = None;
        for entry in self.bodies_by_id.values() {
            let handle = entry.collider;
            let collider = &self.colliders[handle];
            if entry.kind != BodyKind::Static
                || committed.leaf_node(handle.into_raw_parts().0).is_none()
                || self.bodies[entry.handle].position() != collider.position()
                || (liquid.is_some()
                    && (collider.position() != &Pose::IDENTITY
                        || collider.shape().as_trimesh().is_none()
                        || collider.is_sensor()
                        // Level colliders also support cosmetic bodies. Test query
                        // compatibility instead of requiring an exclusive group.
                        || !QueryFilter::default().groups(GAMEPLAY_GROUPS)
                            .test(&self.bodies, handle, collider)))
            {
                return;
            }
            if Some(handle) != liquid {
                floor = Some(handle);
            }
        }
        let Some(floor) = floor else { return };
        let mut query_bvh = BroadPhaseBvh::new();
        for handle in std::iter::once(floor).chain(liquid) {
            query_bvh.set_aabb(
                &self.integration_parameters,
                handle,
                self.colliders[handle].compute_aabb(),
            );
        }
        self.crowd.spawning = self.steps == 0 && self.characters.is_empty() && self.guard_walk;
        self.terrain = Some(Box::new(TerrainIndex { query_bvh, floor, liquid }));
    }

    /// Enable indexed Fast queries for an authored terrain with a separate liquid mesh.
    pub fn optimize_split_liquid(&mut self, enabled: bool) {
        if self.split_liquid_fast == enabled {
            return;
        }
        self.split_liquid_fast = enabled;
        if self.liquid.is_some() {
            self.invalidate_terrain();
            self.index_terrain();
        }
    }

    /// Builds a query pipeline over the current broad-phase state.
    fn query_pipeline<'a>(&'a self, filter: QueryFilter<'a>) -> QueryPipeline<'a> {
        self.broad_phase.as_query_pipeline(
            self.narrow_phase.query_dispatcher(),
            &self.bodies,
            &self.colliders,
            filter,
        )
    }

    /// Dense lookup of a live character entry (`CharacterId` indexes the slot table).
    #[inline]
    fn character(&self, id: CharacterId) -> Option<&CharacterEntry> {
        self.characters
            .get(id.0 as usize)
            .and_then(|slot| slot.as_ref())
    }

    /// Dense mutable lookup of a live character entry.
    #[inline]
    fn character_mut(&mut self, id: CharacterId) -> Option<&mut CharacterEntry> {
        self.characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.as_mut())
    }

    /// Stores a character entry in its dense slot (growing the table as needed).
    #[inline]
    fn put_character(&mut self, id: CharacterId, entry: CharacterEntry) {
        let idx = id.0 as usize;
        if self.characters.len() <= idx {
            self.characters.resize_with(idx + 1, || None);
        }
        self.characters[idx] = Some(entry);
    }

    /// Keep walking NPCs on supported, unobstructed terrain. Player and free-fall
    /// movement retain the regular Fast controller policy.
    pub fn guard_npc_walks(&mut self, enabled: bool) {
        if self.guard_walk != enabled {
            self.batch_computed.clear();
            self.guard_walk = enabled;
        }
    }

    // Identity poses let world-space bounds query the local mesh BVHs directly.
    fn movement_mesh(&self) -> Option<ColliderHandle> {
        let handle = self.terrain.as_ref()?.floor;
        (self.colliders[handle].position() == &Pose::IDENTITY).then_some(handle)
    }

    fn terrain_bvh(&self) -> Option<&BroadPhaseBvh> {
        self.terrain.as_ref().map(|terrain| &terrain.query_bvh)
    }

    fn walk_meshes<'a>(
        terrain: Option<&TerrainIndex>,
        bodies: &RigidBodySet,
        colliders: &'a ColliderSet,
        ignored_liquid: Option<ColliderHandle>,
    ) -> Option<WalkMeshes<'a>> {
        let terrain = terrain?;
        let floor = &colliders[terrain.floor];
        if floor.position() != &Pose::IDENTITY
            || !QueryFilter::default().groups(GAMEPLAY_GROUPS).test(bodies, terrain.floor, floor)
        {
            return None;
        }
        let liquid = terrain.liquid.filter(|&liquid| Some(liquid) != ignored_liquid);
        Some(WalkMeshes {
            floor: WalkMesh::get(colliders, Some(terrain.floor))?,
            liquid: WalkMesh::get(colliders, liquid),
        })
    }

    fn cache_movement(&self) -> bool {
        self.terrain.is_some() && self.characters.len() >= TERRAIN_PROBE_THRESHOLD
    }

    /// Read-only context for resolving character moves (usable from rayon workers).
    fn move_ctx(&self) -> MoveCtx<'_> {
        self.move_ctx_with_liquid_filter(self.ignored_liquid())
    }

    fn move_ctx_with_liquid_filter(&self, ignored_liquid: Option<ColliderHandle>) -> MoveCtx<'_> {
        MoveCtx {
            broad_phase: &self.broad_phase,
            guard_walk: self.guard_walk,
            probes: (ignored_liquid.is_none() && self.cache_movement()).then_some(&self.terrain_probes),
            terrain: self.terrain_bvh(),
            ignored_liquid,
            mesh: Self::walk_meshes(self.terrain.as_deref(), &self.bodies, &self.colliders, ignored_liquid),
            dispatcher: self.narrow_phase.query_dispatcher(),
            bodies: &self.bodies,
            colliders: &self.colliders,
            collider_body: &self.collider_body,
            collider_character: &self.collider_character,
            gravity: self.gravity,
            bodies_by_id: &self.bodies_by_id,
        }
    }

    /// Marks the separate CFORM liquid sheet. It remains a normal collider
    /// except during explicitly scoped local movement queries.
    pub fn mark_liquid_sheet(&mut self, id: BodyId) -> Result<(), PhysicsError> {
        let handle = self.bodies_by_id.get(&id).ok_or(PhysicsError::InvalidBody(id))?.collider;
        if self.liquid != Some(handle) {
            self.liquid = Some(handle);
            self.invalidate_terrain();
        }
        Ok(())
    }

    pub fn has_liquid_sheet(&self) -> bool {
        self.liquid.is_some()
    }

    /// Conservative world-space bounds for rejecting dry NPC supports before a ray.
    pub fn liquid_bounds(&self) -> Option<(Vec3, Vec3)> {
        let bounds = self.colliders.get(self.liquid?)?.compute_aabb();
        Some((from_vec(bounds.mins), from_vec(bounds.maxs)))
    }

    pub fn is_liquid_sheet(&self, id: BodyId) -> bool {
        self.bodies_by_id.get(&id).is_some_and(|entry| Some(entry.collider) == self.liquid)
    }

    pub fn enable_local_ice(&mut self) {
        self.local_ice_ready = true;
    }

    pub fn local_ice_ready(&self) -> bool {
        self.local_ice_ready
    }

    fn ignored_liquid(&self) -> Option<ColliderHandle> {
        if self.ignore_liquid { self.liquid } else { None }
    }

    pub fn with_liquid_passthrough<T>(&mut self, step: impl FnOnce(&mut Self) -> T) -> T {
        let previous = std::mem::replace(&mut self.ignore_liquid, true);
        let result = step(self);
        self.ignore_liquid = previous;
        result
    }

    /// Sweep a swimming capsule without walking gravity, steps or ground snap.
    /// The caller can test the result against the local ice edge before committing
    /// a pose. Rejected directions never move a body or invalidate a crowd batch.
    pub fn swim_translation(
        &self,
        id: CharacterId,
        velocity: Vec3,
        dt: f32,
    ) -> Result<Vec3, PhysicsError> {
        if !dt.is_finite() || dt <= 0.0 || !velocity.is_finite() {
            return Err(PhysicsError::InvalidArgument("invalid swimming motion"));
        }
        let ch = self.character(id).ok_or(PhysicsError::InvalidCharacter(id))?;
        let ctx = self.move_ctx_with_liquid_filter(self.liquid);
        let queries = ctx.pipeline(ch.body);
        let controller = KinematicCharacterController {
            snap_to_ground: None,
            autostep: None,
            ..ch.controller
        };
        let movement = controller.move_shape(
            dt,
            &queries,
            &ch.shape,
            &Pose::from_translation(ch.position),
            to_vec(velocity) * dt,
            |_| {},
        );
        Ok(from_vec(movement.translation))
    }

    /// Recompute vertical movement from the supplied pre-move height and corrected
    /// horizontal position, letting this character pass through the liquid sheet.
    pub fn replay_vertical_through_liquid(
        &mut self,
        id: CharacterId,
        start: CharacterResumeState,
        dt: f32,
    ) -> Result<MoveResult, PhysicsError> {
        if !dt.is_finite() || dt <= 0.0 {
            return Err(PhysicsError::InvalidArgument("dt must be finite and > 0"));
        }
        if !start.is_finite() {
            return Err(PhysicsError::InvalidArgument("character state must be finite"));
        }
        if !self.crowd.pending || self.crowd.blocked || self.terrain.is_none() {
            self.set_character_resume_state(id, &start)?;
            return self.with_liquid_passthrough(|world| world.move_character(id, Vec3::ZERO, dt));
        }

        let entry = self.character(id).ok_or(PhysicsError::InvalidCharacter(id))?;
        let computed = self.move_ctx_with_liquid_filter(self.liquid).compute_move(
            &entry.setup(),
            CharMoveState {
                position: to_vec(start.position),
                vertical_velocity: start.vertical_velocity,
                grounded: start.grounded,
                support_y: start.support_y,
            },
            Vector::ZERO,
            dt,
            true,
        );
        let entry = self.character_mut(id).unwrap();
        entry.apply(&BatchMove::new(&computed, Some(entry.body)));
        // Publish the correction just like a contact adjustment. The other
        // deferred moves still use the query-only crowd step.
        self.sync_character_pose(id);
        Ok(MoveResult {
            translation: from_vec(computed.translation),
            velocity: from_vec(computed.translation) / dt,
            grounded: computed.grounded,
            sliding_down_slope: computed.sliding_down_slope,
            collisions: computed.log.full.unwrap_or_default(),
        })
    }

    fn cast_ray_with_filter(
        &self,
        broad_phase: &BroadPhaseBvh,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> RaycastResult {
        let dir = match direction.try_normalize() {
            Some(d) => d,
            None => return RaycastResult::miss(),
        };
        if !origin.is_finite() || !max_distance.is_finite() || max_distance <= 0.0 {
            return RaycastResult::miss();
        }
        // One zone per ray cast (both `cast_ray` and `cast_ray_excluding` go through here).
        let _zone = gwe_profiler::zone!("phys/raycast");
        let ray = Ray::new(to_vec(origin), to_vec(dir));
        let queries = broad_phase.as_query_pipeline(
            self.narrow_phase.query_dispatcher(),
            &self.bodies,
            &self.colliders,
            filter,
        );
        match queries.cast_ray_and_get_normal(&ray, max_distance, true) {
            Some((handle, hit)) => {
                let distance = hit.time_of_impact;
                RaycastResult {
                    // The subshape identifies the triangle. FeatureId::Face
                    // only distinguishes sides within that triangle.
                    surface: self.triangle_surfaces.get(&handle)
                        .and_then(|faces| {
                            let id = faces.ids.get(hit.subshape as usize)?;
                            faces.classes.get(usize::from(*id)).copied().flatten()
                        }),
                    hit: true,
                    body: self.collider_body.get(&handle).copied(),
                    character: self.collider_character.get(&handle).copied(),
                    point: origin + dir * distance,
                    normal: from_vec(hit.normal).normalize_or_zero(),
                    distance,
                }
            }
            None => RaycastResult::miss(),
        }
    }

    /// Sweeps the upright player capsule (`half_height`, `radius`, centred at
    /// `center`) along `motion` and reports the first collider it touches, or
    /// `None` when the whole swept volume stays clear.
    ///
    /// Additive helper for the player step assist (plan 55/C1): the assist
    /// repositions the capsule without the kinematic controller, so it has to
    /// validate every segment it adds. The query tests the same colliders the
    /// `ControllerMode::Full` controller collides with — static and dynamic
    /// bodies and the other characters' capsules — skipping the character
    /// `exclude_character` itself (its own capsule) and sensor colliders.
    ///
    /// A zero `motion` is an overlap test at `center`; any other motion is a
    /// shape cast of the capsule with `stop_at_penetration`, so a pose that
    /// already overlaps is reported at `toi = 0`. `toi` is the fraction
    /// (`0..=1`) of `motion` at which the capsule first touches.
    ///
    /// Degenerate arguments (non-finite, `radius <= 0`, `half_height < 0`)
    /// report no obstacle.
    pub fn capsule_sweep(
        &self,
        center: Vec3,
        motion: Vec3,
        half_height: f32,
        radius: f32,
        exclude_character: Option<CharacterId>,
    ) -> Option<CapsuleContact> {
        if !center.is_finite()
            || !motion.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || radius <= 0.0
            || half_height < 0.0
        {
            return None;
        }
        let _zone = gwe_profiler::zone!("phys/capsule_sweep");
        let shape = Capsule::new_y(half_height, radius);
        // Same masks as the Full controller: only the own capsule is excluded;
        // sensors are not obstacles.
        let mut filter = QueryFilter::default().groups(GAMEPLAY_GROUPS);
        if let Some(id) = exclude_character {
            if let Some(ch) = self.character(id) {
                filter = filter.exclude_rigid_body(ch.body);
            }
        }
        if let Some(liquid) = self.ignored_liquid() {
            filter = filter.exclude_collider(liquid);
        }
        let solid = |_: ColliderHandle, collider: &Collider| !collider.is_sensor();
        let queries = self.query_pipeline(filter.predicate(&solid));
        let contact = |handle: ColliderHandle, toi: f32| CapsuleContact {
            toi,
            body: self.collider_body.get(&handle).copied(),
            character: self.collider_character.get(&handle).copied(),
        };
        let pose = Pose::from_translation(to_vec(center));
        if motion.length_squared() <= 1.0e-12 {
            // Zero motion: a shape cast cannot resolve a stationary overlap
            // (its ray has no length), so test the pose directly.
            let (handle, _) = queries.intersect_shape(pose, &shape).next()?;
            return Some(contact(handle, 0.0));
        }
        let options = ShapeCastOptions {
            max_time_of_impact: 1.0,
            target_distance: 0.0,
            stop_at_penetration: true,
            compute_impact_geometry_on_penetration: false,
        };
        let (handle, hit) = queries.cast_shape(&pose, to_vec(motion), &shape, options)?;
        Some(contact(handle, hit.time_of_impact))
    }
    /// Checks a prop's oriented box against solid geometry and character capsules,
    /// excluding the prop's own body. Motion is a displacement over one tick.
    pub fn prop_box_blocked(
        &self,
        id: BodyId,
        pose: Transform,
        half: Vec3,
        motion: Vec3,
    ) -> bool {
        self.prop_box_query(id, pose, half, motion, None)
    }

    /// Check the full moving leaf against characters and props. Only the
    /// static level mesh may overlap the decorative trim of the doorway.
    pub fn door_pose_blocked(
        &self, id: BodyId, pose: Transform, half: Vec3, panel: Vec3,
    ) -> bool {
        self.door_panel_pose_blocked(id, pose, half, Vec3::ZERO, panel)
    }

    /// Like [`Self::door_pose_blocked`] with a local offset for the panel.
    pub fn door_panel_pose_blocked(
        &self, id: BodyId, pose: Transform, half: Vec3, offset: Vec3, panel: Vec3,
    ) -> bool {
        let extent = Vec3::new(offset.x.abs(), offset.y.abs(), offset.z.abs()) + panel;
        if !extent.is_finite() || panel.x <= 0. || panel.y <= 0. || panel.z <= 0.
            || extent.x > half.x || extent.y > half.y || extent.z > half.z
        {
            return true;
        }
        self.prop_box_query(id, pose, half, Vec3::ZERO, Some((offset, panel)))
    }

    fn prop_box_query(
        &self, id: BodyId, pose: Transform, half: Vec3, motion: Vec3, panel: Option<(Vec3, Vec3)>,
    ) -> bool {
        let Some(entry) = self.bodies_by_id.get(&id) else {
            return true;
        };
        let Ok(pose) = checked_pose(pose) else {
            return true;
        };
        if !half.is_finite() || half.x <= 0. || half.y <= 0. || half.z <= 0. || !motion.is_finite() {
            return true;
        }
        let shape = rapier3d::parry::shape::Cuboid::new(to_vec(half));
        // Character moves queue the new capsule pose for the upcoming step.
        // Include that pose before the broad phase commits it.
        let moved_character_blocks = self.characters.iter().flatten().any(|character| {
            let committed = self.colliders[character.collider].translation();
            if committed == character.position {
                return false;
            }
            let capsule = Pose::from_translation(character.position);
            let relative = pose.inv_mul(&capsule);
            rapier3d::parry::query::details::intersection_test_support_map_support_map(
                &relative,
                &shape,
                &character.shape,
            )
        });
        if moved_character_blocks {
            return true;
        }
        let solid = |_: ColliderHandle, collider: &Collider| !collider.is_sensor();
        let queries = self.query_pipeline(
            QueryFilter::default().groups(GAMEPLAY_GROUPS)
                .exclude_rigid_body(entry.handle)
                .predicate(&solid),
        );
        if motion.length_squared() <= 1.0e-12 {
            if let Some((offset, panel)) = panel {
                let mut frame_contact = false;
                for (_, collider) in queries.intersect_shape(pose, &shape) {
                    if collider.shape().as_trimesh().is_none()
                        || collider.position() != &Pose::IDENTITY
                        || !collider.parent().is_some_and(|body| self.bodies[body].is_fixed())
                    {
                        return true;
                    }
                    frame_contact = true;
                }
                if !frame_contact {
                    return false;
                }
                let core = rapier3d::parry::shape::Cuboid::new(to_vec(panel));
                let panel_pose = pose * Pose::from_translation(to_vec(offset));
                return queries.intersect_shape(panel_pose, &core).next().is_some();
            }
            return queries.intersect_shape(pose, &shape).next().is_some();
        }
        let options = ShapeCastOptions {
            max_time_of_impact: 1.0,
            target_distance: 0.0,
            stop_at_penetration: true,
            compute_impact_geometry_on_penetration: false,
        };
        queries.cast_shape(&pose, to_vec(motion), &shape, options).is_some()
    }

    /// True when an upright capsule (`half_height`, `radius`, centred at `center`)
    /// overlaps world rigid geometry (static, kinematic and dynamic bodies) —
    /// every character capsule and every sensor collider is ignored.
    ///
    /// Additive helper of the inter-character contact resolution (plan 55 N3):
    /// a corrected capsule position is validated with this query before it is
    /// applied, so contact corrections can never push an NPC into a wall. A
    /// degenerate argument reports `false` (no obstacle).
    pub fn capsule_blocked(&self, center: Vec3, half_height: f32, radius: f32) -> bool {
        if !center.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || radius <= 0.0
            || half_height < 0.0
        {
            return false;
        }
        let _zone = gwe_profiler::zone!("phys/capsule_blocked");
        if let Some(meshes) = Self::walk_meshes(self.terrain.as_deref(), &self.bodies, &self.colliders, None) {
            return !self.colliders[meshes.floor.handle].is_sensor() && terrain_capsule(
                meshes, self.cache_movement().then_some(&self.terrain_probes.capsules),
                to_vec(center), half_height, radius,
            );
        }
        let shape = Capsule::new_y(half_height, radius);
        let pose = Pose::from_translation(to_vec(center));
        let world_only = |handle: ColliderHandle, collider: &Collider| {
            !collider.is_sensor() && !self.collider_character.contains_key(&handle)
        };
        let obstacles = self.terrain_bvh().unwrap_or(&self.broad_phase);
        let queries = obstacles.as_query_pipeline(
            self.narrow_phase.query_dispatcher(),
            &self.bodies,
            &self.colliders,
            QueryFilter::default().groups(GAMEPLAY_GROUPS).predicate(&world_only),
        );
        let blocked = queries.intersect_shape(pose, &shape).next().is_some();
        blocked
    }


    /// Removes a body entry and its Rapier objects; shared by `remove_body` and `remove_character`.
    /// Reserve a vacant NPC slot before the first movement batch. The private
    /// spawn BVH has not been published yet. Its next registration (normally
    /// the player on the scene worker) consumes the collider removal journal.
    /// Never relax the full-step fallback for live or mixed worlds.
    pub fn reserve_spawn_slot(&mut self, id: CharacterId) -> Result<(), PhysicsError> {
        if self.crowd.spawning && self.crowd.prepared.is_some()
            && !self.crowd.blocked && !self.crowd.pending
            && self.crowd.edits.is_empty() && !self.crowd.single_move
            && self.collider_character.len() > CROWD_STEP_MIN
        {
            self.remove_character_internal(id)?;
            self.crowd.registered_tail = 0;
            return Ok(());
        }
        self.remove_character(id)
    }

    fn remove_character_internal(&mut self, id: CharacterId) -> Result<CharacterEntry, PhysicsError> {
        let entry = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.take())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        self.collider_character.remove(&entry.collider);
        self.bodies.remove(
            entry.body,
            &mut self.islands,
            &mut self.colliders,
            &mut self.impulse_joints,
            &mut self.multibody_joints,
            &mut self.soft_bodies,
            true,
        );
        Ok(entry)
    }
}

/// Minimum batch size for the parallel apply tail of `move_characters_batch` (only used
/// with the `parallel` feature, on a multi-threaded rayon pool; smaller batches and
/// single-threaded pools keep the sequential loop).
///
/// The crossover was measured on 5k and 10k batches. This threshold
/// controls entry updates only. Outcome construction runs with the casts.
#[cfg(feature = "parallel")]
const BATCH_APPLY_PARALLEL_THRESHOLD: usize = 8192;

/// Outcome of one applied batch move, built from its resolved computation.
#[inline]
fn applied_outcome(
    req: &CharacterMoveRequest,
    computed: &MoveComputation,
    dt: f32,
) -> CharacterMoveOutcome {
    CharacterMoveOutcome {
        character: req.character,
        position: from_vec(computed.position),
        translation: from_vec(computed.translation),
        velocity: from_vec(computed.translation) / dt,
        grounded: computed.grounded,
        sliding_down_slope: computed.sliding_down_slope,
        collision_count: computed.log.count,
        collisions: computed.log.inline,
        error: None,
    }
}

#[cfg(feature = "parallel")]
impl RapierPhysicsWorld {
    // Scattered batches use epoch stamps to map disjoint slots to their
    // requests. Dense batches already applied their private controller state.
    fn apply_scattered_entries(&mut self, n: usize) {
        use rayon::prelude::*;
        let Self {
            characters,
            batch_computed,
            batch_seen,
            batch_pos,
            batch_epoch,
            ..
        } = self;
        let (epoch, moves) = (*batch_epoch, &batch_computed[..n]);
        let (seen, pos) = (&batch_seen[..], &batch_pos[..]);
        // 2a) Entry updates over disjoint chunks of the slot table: a slot belongs to this
        // batch iff its epoch stamp matches, and `pos` maps it to its request. A stamped
        // slot without a live entry (a removed character) has no computed move and is
        // reported as failed in 2b.
        let _entries = gwe_profiler::zone!("phys/batch/apply_entries");
        characters
            .par_iter_mut()
            .enumerate()
            .for_each_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/phys/apply_entries"),
                |_, (idx, slot)| {
                    if seen.get(idx) != Some(&epoch) {
                        return;
                    }
                    let (Some(entry), Some(move_computed)) =
                        (slot.as_mut(), moves[pos[idx] as usize].as_ref())
                    else {
                        return;
                    };
                    entry.apply(move_computed);
                },
            );
    }

    fn apply_batch_targets(&mut self, n: usize) {
        let moves = &self.batch_computed[..n];
        let bodies = &mut self.bodies;
        let _bodies = gwe_profiler::zone!("phys/batch/apply_bodies");
        // Keep target order stable, including when a later world edit
        // requires a full step and the deferred targets must be flushed.
        let mut writes = 0usize;
        let mut reused = 0usize;
        let mut walks = 0usize;
        for computed in moves {
            let Some(computed) = computed else { continue };
            reused += usize::from(computed.reused);
            walks += usize::from(computed.walk_reused);
            if let Some(handle) = computed.target {
                if let Some(rb) = bodies.get_mut(handle) {
                    CrowdStep::queue_translation(rb, computed.position);
                }
                writes += 1;
            }
        }
        gwe_profiler::plot("phys/batch/body_writes", writes as f64);
        gwe_profiler::plot("phys/batch/rest_reused", (reused - walks) as f64);
        gwe_profiler::plot("phys/batch/walk_reused", walks as f64);
    }
}

impl PhysicsWorld for RapierPhysicsWorld {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "rapier3d 0.36.1",
            parallel: cfg!(feature = "parallel"),
            // Rapier is deterministic on one binary/platform; bit-exact cross-platform
            // determinism additionally requires the `enhanced-determinism` feature (libm).
            deterministic: cfg!(feature = "enhanced-determinism"),
            max_bodies: u32::MAX,
            trimesh: true,
            character_controller: true,
            joints: true,
        }
    }

    fn add_body(&mut self, desc: &BodyDesc) -> Result<BodyId, PhysicsError> {
        self.insert_body(desc, false)
    }

    fn remove_body(&mut self, id: BodyId) -> Result<(), PhysicsError> {
        let entry = self.bodies_by_id.remove(&id).ok_or(PhysicsError::InvalidBody(id))?;
        if self.colliders[entry.collider].collision_groups() != COSMETIC_GROUPS {
            self.invalidate_terrain();
        }
        self.body_id_by_handle.remove(&entry.handle);
        self.triangle_surfaces.remove(&entry.collider);
        if self.liquid == Some(entry.collider) {
            self.liquid = None;
        }
        self.collider_body.remove(&entry.collider);
        // Read the edges before Rapier drops them along with the body.
        if !self.joints.is_empty() {
            for (_, _, _, joint) in self.impulse_joints.attached_joints(entry.handle) {
                self.joints.remove(&JointId(joint.data.user_data as u32));
            }
        }
        self.bodies.remove(
            entry.handle,
            &mut self.islands,
            &mut self.colliders,
            &mut self.impulse_joints,
            &mut self.multibody_joints,
            &mut self.soft_bodies,
            true,
        );
        Ok(())
    }

    fn body_kind(&self, id: BodyId) -> Option<BodyKind> {
        self.bodies_by_id
            .get(&id)
            .map(|e| e.kind)
            .or_else(|| self.query_platforms.get(&id).map(|p| p.0))
    }

    fn body_transform(&self, id: BodyId) -> Option<Transform> {
        if let Some(&(_, handle)) = self.query_platforms.get(&id) {
            let pose = self.colliders.get(handle)?.position();
            return Some(Transform::new(from_vec(pose.translation), from_rot(pose.rotation)));
        }
        let entry = self.bodies_by_id.get(&id)?;
        let rb = self.bodies.get(entry.handle)?;
        Some(Transform::new(
            from_vec(rb.translation()),
            from_rot(*rb.rotation()),
        ))
    }

    fn set_body_transform(&mut self, id: BodyId, transform: Transform) -> Result<(), PhysicsError> {
        // Validate position and rotation length before touching any body.
        let pose = checked_pose(transform)?;
        self.invalidate_terrain();
        let entry = *self
            .bodies_by_id
            .get(&id)
            .ok_or(PhysicsError::InvalidBody(id))?;
        let rb = self
            .bodies
            .get_mut(entry.handle)
            .ok_or(PhysicsError::InvalidBody(id))?;
        rb.set_position(pose, true);
        if entry.kind == BodyKind::Dynamic {
            rb.set_linvel(Vector::ZERO, true);
            rb.set_angvel(Vector::ZERO, true);
        }
        Ok(())
    }

    fn set_body_next_kinematic_transform(
        &mut self,
        id: BodyId,
        transform: Transform,
    ) -> Result<(), PhysicsError> {
        // Validate position and rotation length before touching any body.
        let pose = checked_pose(transform)?;
        self.invalidate_terrain();
        let entry = *self
            .bodies_by_id
            .get(&id)
            .ok_or(PhysicsError::InvalidBody(id))?;
        let rb = self
            .bodies
            .get_mut(entry.handle)
            .ok_or(PhysicsError::InvalidBody(id))?;
        match entry.kind {
            BodyKind::Kinematic => {
                rb.set_next_kinematic_translation(pose.translation);
                rb.set_next_kinematic_rotation(pose.rotation);
            }
            BodyKind::Dynamic | BodyKind::Static => {
                rb.set_position(pose, true);
                if entry.kind == BodyKind::Dynamic {
                    rb.set_linvel(Vector::ZERO, true);
                    rb.set_angvel(Vector::ZERO, true);
                }
            }
        }
        Ok(())
    }

    fn body_velocity(&self, id: BodyId) -> Option<Velocity> {
        let entry = self.bodies_by_id.get(&id)?;
        let rb = self.bodies.get(entry.handle)?;
        Some(Velocity {
            linear: from_vec(rb.linvel()),
            angular: from_vec(rb.angvel()),
        })
    }

    fn set_body_velocity(&mut self, id: BodyId, velocity: Velocity) -> Result<(), PhysicsError> {
        if !velocity.linear.is_finite() || !velocity.angular.is_finite() {
            return Err(PhysicsError::InvalidArgument("velocity must be finite"));
        }
        let entry = *self
            .bodies_by_id
            .get(&id)
            .ok_or(PhysicsError::InvalidBody(id))?;
        if entry.kind != BodyKind::Dynamic {
            return Err(PhysicsError::Unsupported(
                "set_body_velocity is only supported for dynamic bodies (kinematic bodies are position-based)",
            ));
        }
        let rb = self
            .bodies
            .get_mut(entry.handle)
            .ok_or(PhysicsError::InvalidBody(id))?;
        rb.set_linvel(to_vec(velocity.linear), true);
        rb.set_angvel(to_vec(velocity.angular), true);
        Ok(())
    }

    fn apply_impulse(&mut self, id: BodyId, impulse: Vec3) -> Result<(), PhysicsError> {
        if !impulse.is_finite() {
            return Err(PhysicsError::InvalidArgument("impulse must be finite"));
        }
        let entry = *self
            .bodies_by_id
            .get(&id)
            .ok_or(PhysicsError::InvalidBody(id))?;
        if entry.kind != BodyKind::Dynamic {
            return Err(PhysicsError::Unsupported(
                "apply_impulse is only supported for dynamic bodies",
            ));
        }
        let rb = self
            .bodies
            .get_mut(entry.handle)
            .ok_or(PhysicsError::InvalidBody(id))?;
        rb.apply_impulse(to_vec(impulse), true);
        Ok(())
    }

    fn gravity(&self) -> Vec3 {
        from_vec(self.gravity)
    }

    fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError> {
        if !gravity.is_finite() {
            return Err(PhysicsError::InvalidArgument("gravity must be finite"));
        }
        self.batch_computed.clear();
        self.gravity = to_vec(gravity);
        Ok(())
    }

    fn step(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let _zone = gwe_profiler::zone!("phys/step");
        self.integration_parameters.dt = dt;
        let query_only = self.crowd.pending && !self.crowd.blocked && self.terrain.is_some();
        gwe_profiler::plot("phys/rapier/query_only", f64::from(query_only));
        let single_move = std::mem::take(&mut self.crowd.single_move);
        let spawning = std::mem::take(&mut self.crowd.spawning);
        if let Some(mut tree) = self.crowd.prepared.take() {
            if query_only {
                // A queued next pose leaves the original collider intact.
                // A restore or teleport changes the current pose as well.
                if self.crowd.registered_tail != self.collider_character.len()
                    || self.crowd.edits.iter().any(|id| {
                        let ch = self.characters[id.0 as usize].as_ref().unwrap();
                        self.bodies[ch.body].translation() != self.colliders[ch.collider].translation()
                    })
                {
                    self.register_crowd(&mut tree);
                }
            }
            self.broad_phase = *tree;
            self.crowd.was_query_only = true;
        }
        if query_only {
            self.step_crowd(single_move, spawning);
            self.steps += 1;
            return;
        }
        self.flush_crowd_targets();
        self.crowd.edits.clear();
        self.crowd.departed.clear();
        self.crowd.velocity_masks.clear();
        self.crowd.blocked = false;
        if std::mem::take(&mut self.crowd.was_query_only) {
            // Query-only steps do not advance activation islands. Rejoin
            // once before the solver sees a dynamic body or a topology edit.
            let _z = gwe_profiler::zone!("phys/rapier/rejoin");
            for ch in self.characters.iter().flatten() {
                // Also restore movers outside the latest batch and
                // characters without another queued target.
                // Mutable indexing also queues never-integrated characters
                // for island registration on this first full step.
                let body = &mut self.bodies[ch.body];
                if body.body_type() == RigidBodyType::KinematicVelocityBased {
                    body.set_body_type(RigidBodyType::KinematicPositionBased, false);
                }
                self.islands.wake_up(&mut self.bodies, ch.body, true);
            }
        }
        self.pipeline.step(
            self.gravity,
            &self.integration_parameters,
            &mut self.islands,
            &mut self.broad_phase,
            &mut self.narrow_phase,
            &mut self.bodies,
            &mut self.colliders,
            &mut self.impulse_joints,
            &mut self.multibody_joints,
            &mut self.soft_bodies,
            &mut self.ccd_solver,
            &(),
            &(),
        );
        #[cfg(feature = "rapier-profiler")]
        if gwe_profiler::enabled() {
            record_rapier_step(&self.pipeline.counters);
        }
        self.index_terrain();
        gwe_profiler::plot("phys/active_bodies", self.islands.num_active_bodies() as f64);
        self.steps += 1;
    }

    fn create_character(
        &mut self,
        desc: &CharacterControllerDesc,
    ) -> Result<CharacterId, PhysicsError> {
        desc.validate()?;
        let up = to_vec(desc.up.normalize_or_zero());
        let controller = KinematicCharacterController {
            up,
            offset: CharacterLength::Absolute(desc.offset),
            slide: desc.slide,
            autostep: if desc.max_step_height > 0.0 {
                Some(CharacterAutostep {
                    max_height: CharacterLength::Absolute(desc.max_step_height),
                    min_width: CharacterLength::Absolute(desc.min_step_width),
                    include_dynamic_bodies: desc.step_on_dynamic,
                })
            } else {
                None
            },
            max_slope_climb_angle: desc.max_slope_climb_angle,
            min_slope_slide_angle: desc.min_slope_slide_angle,
            snap_to_ground: if desc.snap_to_ground > 0.0 {
                Some(CharacterLength::Absolute(desc.snap_to_ground))
            } else {
                None
            },
            normal_nudge_factor: 1.0e-4,
        };
        let shape = Capsule::new_y(desc.half_height, desc.radius);
        let position = to_vec(desc.position);

        // Kinematic query body so that rays/overlaps can hit the character capsule.
        // A prepared wave must pass through the query step or rejoin.
        // Set the final query mode at construction so the first move
        // does not recompute mass properties for a second time.
        let rb = if self.crowd.prepared.is_some() && !self.crowd.blocked {
            RigidBodyBuilder::kinematic_velocity_based()
        } else {
            RigidBodyBuilder::kinematic_position_based()
        }
        .pose(Pose::from_translation(position));
        let body = self.bodies.insert(rb);
        // A spawn wave usually has identical Y capsules. Keep a single
        // immutable shape hot for Rapier's per-leaf AABB queries. Bodies,
        // collider flags and transforms are still unique. Exact dimensions
        // only, and no cache to invalidate when the previous slot is gone.
        let geometry = self.characters.last().and_then(Option::as_ref)
            .filter(|prev| prev.desc.half_height.to_bits() == desc.half_height.to_bits()
                && prev.desc.radius.to_bits() == desc.radius.to_bits())
            .map(|prev| self.colliders[prev.collider].shared_shape().clone())
            .unwrap_or_else(|| SharedShape::capsule_y(desc.half_height, desc.radius));
        let collider = self.colliders.insert_with_parent(
            ColliderBuilder::new(geometry)
                .friction(0.0)
                .collision_groups(GAMEPLAY_GROUPS),
            body,
            &mut self.bodies,
        );

        let id = CharacterId(self.next_character_id);
        self.next_character_id += 1;
        self.crowd.blocked |= !self.crowd.spawning || self.crowd.pending;
        self.put_character(
            id,
            CharacterEntry {
                desc: desc.clone(),
                controller,
                shape,
                up,
                position,
                velocity: Vector::ZERO,
                vertical_velocity: 0.0,
                grounded: false,
                sliding: false,
                body,
                collider,
                edited_step: u64::MAX,
                support_y: None,
            },
        );
        self.collider_character.insert(collider, id);
        // Chunk initial spawns only. A removal, a second obstacle or any
        // motion ends preparation. Existing queries still use the old BVH.
        if self.crowd.spawning
            && !self.crowd.blocked
            && self.terrain.is_some()
            && self.crowd.edits.is_empty()
        {
            let count = self.collider_character.len();
            // The player usually arrives last. Prepare the remainder once,
            // even if more Full controllers are added before the first tick.
            if count % CROWD_STEP_MIN != 0 {
                if self.crowd.prepared.is_none()
                    || self.crowd.registered_tail != 0
                    || !matches!(desc.mode, ControllerMode::Full)
                {
                    return Ok(id);
                }
                self.crowd.registered_tail = count;
            }
            if count == CROWD_STEP_MIN && self.movement_mesh().is_some() {
                let _z = gwe_profiler::zone!("phys/rapier/prepare_walk");
                self.terrain_probes.prepare_walk();
            }
            self.batch_computed.resize_with(count, || None);
            // Allocate publication scratch alongside controller batches.
            self.crowd.targets.reserve(count);
            self.crowd.modified.reserve(count);
            self.crowd.velocity_masks.reserve(count.div_ceil(64));
            #[cfg(feature = "parallel")]
            self.crowd.staged.prepare(count.div_ceil(COLLIDER_BLOCK) + 1);
            let mut tree = self.crowd.prepared.take()
                .unwrap_or_else(|| Box::new(self.broad_phase.clone()));
            if count == CROWD_STEP_MIN {
                // Earlier controllers were created before we knew this
                // would be a crowd. Direct moves and full rejoin restore
                // position control before the solver integrates them.
                for ch in self.characters.iter().flatten() {
                    self.bodies[ch.body].set_body_type(RigidBodyType::KinematicVelocityBased, false);
                }
            }
            self.register_crowd(&mut tree);
            self.crowd.prepared = Some(tree);
        }
        Ok(id)
    }

    fn remove_character(&mut self, id: CharacterId) -> Result<(), PhysicsError> {
        // A departure from a pure kinematic crowd has no solver contacts.
        // Keep insertions, mixed worlds and edits during a batch on rejoin.
        if self.crowd.was_query_only && !self.crowd.blocked && !self.crowd.pending
            && self.crowd.edits.is_empty() && !self.crowd.single_move
            && self.terrain.is_some() && self.collider_character.len() > CROWD_STEP_MIN
            && self.character(id).is_some_and(|ch| matches!(ch.desc.mode, ControllerMode::Fast))
        {
            let removed = self.remove_character_internal(id)?;
            self.crowd.departed.push(removed.collider);
            return Ok(());
        }
        self.crowd.blocked = true;
        self.remove_character_internal(id).map(|_| ())
    }

    fn character_position(&self, id: CharacterId) -> Option<Vec3> {
        self.character(id).map(|c| from_vec(c.position))
    }

    fn character_grounded(&self, id: CharacterId) -> Option<bool> {
        self.character(id).map(|c| c.grounded)
    }

    fn character_state(&self, id: CharacterId) -> Option<CharacterState> {
        self.character(id).map(|c| CharacterState {
            position: from_vec(c.position),
            vertical_velocity: c.vertical_velocity,
            grounded: c.grounded,
        })
    }

    fn set_character_state(
        &mut self,
        id: CharacterId,
        state: &CharacterState,
    ) -> Result<(), PhysicsError> {
        if !state.is_finite() {
            return Err(PhysicsError::InvalidArgument(
                "character state must be finite",
            ));
        }
        let ch = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        ch.position = to_vec(state.position);
        ch.velocity = Vector::ZERO;
        ch.vertical_velocity = state.vertical_velocity;
        ch.grounded = state.grounded;
        ch.sliding = false;
        // The support of the restored state is unknown here (this is the
        // contract-level teleport/restore): the next move derives it from the
        // position instead of comparing against a stale height. Snapshot
        // restores that must continue bit-exactly use
        // `set_character_resume_state`, which keeps the cached support.
        ch.support_y = None;
        self.sync_character_pose(id);
        Ok(())
    }

    fn character_resume_state(&self, id: CharacterId) -> Option<CharacterResumeState> {
        self.character(id).map(|c| CharacterResumeState {
            position: from_vec(c.position),
            vertical_velocity: c.vertical_velocity,
            grounded: c.grounded,
            // The cached support height is what makes the next move continue
            // the continuous run (plan 93/S1): `fast_move` reads it as
            // `base_support` for the rise / step / head-room decision.
            support_y: c.support_y,
        })
    }

    fn set_character_resume_state(
        &mut self,
        id: CharacterId,
        state: &CharacterResumeState,
    ) -> Result<(), PhysicsError> {
        if !state.is_finite() {
            return Err(PhysicsError::InvalidArgument(
                "character state must be finite",
            ));
        }
        let ch = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        ch.position = to_vec(state.position);
        // `velocity` (last requested velocity) and `sliding` (last sliding flag)
        // are recorded for diagnostics only: no move decision reads them, so a
        // restore resets them like a teleport.
        ch.velocity = Vector::ZERO;
        ch.sliding = false;
        ch.vertical_velocity = state.vertical_velocity;
        ch.grounded = state.grounded;
        ch.support_y = state.support_y;
        self.sync_character_pose(id);
        Ok(())
    }

    fn set_character_position(
        &mut self,
        id: CharacterId,
        position: Vec3,
    ) -> Result<(), PhysicsError> {
        if !position.is_finite() {
            return Err(PhysicsError::InvalidArgument("character position must be finite"));
        }
        let ch = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        ch.position = to_vec(position);
        ch.velocity = Vector::ZERO;
        ch.vertical_velocity = 0.0;
        ch.grounded = false;
        ch.support_y = None;
        self.sync_character_pose(id);
        Ok(())
    }

    fn translate_character(
        &mut self,
        id: CharacterId,
        position: Vec3,
    ) -> Result<(), PhysicsError> {
        if !position.is_finite() {
            return Err(PhysicsError::InvalidArgument("character position must be finite"));
        }
        let ch = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        // A cancelled step must not retain the rejected upper support.
        // Horizontal contact projections preserve the support cache (N4).
        if ch.position.y != position.y {
            ch.support_y = None;
        }
        ch.position = to_vec(position);
        ch.velocity = Vector::ZERO;
        self.sync_character_pose(id);
        Ok(())
    }

    fn move_character(
        &mut self,
        id: CharacterId,
        desired_velocity: Vec3,
        dt: f32,
    ) -> Result<MoveResult, PhysicsError> {
        if !dt.is_finite() || dt <= 0.0 {
            return Err(PhysicsError::InvalidArgument("dt must be finite and > 0"));
        }
        if !desired_velocity.is_finite() {
            return Err(PhysicsError::InvalidArgument("desired_velocity must be finite"));
        }
        // A move after a batch still flushes it and forces a full step.
        self.flush_crowd_targets();
        let _zone = gwe_profiler::zone!("phys/character_move");
        // Take the entry out so the (immutable) query structures can be borrowed while the
        // entry's own state is rewritten.
        let mut ch = self
            .characters
            .get_mut(id.0 as usize)
            .and_then(|slot| slot.take())
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        let computed = {
            let ctx = self.move_ctx();
            ctx.compute_move(
                &ch.setup(),
                ch.state(),
                to_vec(desired_velocity),
                dt,
                true,
            )
        };
        ch.apply(&BatchMove::new(&computed, Some(ch.body)));
        // Advance the kinematic query body so later queries/rays see the new pose.
        if let Some(rb) = self.bodies.get_mut(ch.body) {
            CrowdStep::queue_translation(rb, ch.position);
        }
        let result = MoveResult {
            translation: from_vec(computed.translation),
            velocity: from_vec(computed.translation) / dt,
            grounded: computed.grounded,
            sliding_down_slope: computed.sliding_down_slope,
            collisions: computed.log.full.unwrap_or_default(),
        };
        // Scheduled players move before NPCs. Keep Rapier's current pose
        // intact for a possible full step (e.g. a dynamic body is added).
        // If a crowd batch follows, its edit prefix commits this target.
        // An early move before the first block was prepared must keep the
        // full-step path even if more characters are created afterwards.
        self.crowd.blocked |= !ch.position.is_finite()
            || (self.crowd.spawning && self.crowd.prepared.is_none());
        if !self.crowd.blocked
            && self.terrain.is_some()
            && self.collider_character.len() >= CROWD_STEP_MIN
        {
            self.crowd.record_edit(id, &mut ch, self.steps);
            self.crowd.single_move = true;
        }
        self.characters[id.0 as usize] = Some(ch);
        Ok(result)
    }

    fn move_characters_batch(
        &mut self,
        requests: &[CharacterMoveRequest],
        dt: f32,
    ) -> Result<Vec<CharacterMoveOutcome>, PhysicsError> {
        self.resolve_batch(requests, dt, Vec::new())
    }

    fn jump_character(&mut self, id: CharacterId) -> Result<bool, PhysicsError> {
        let ch = self
            .character_mut(id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        if !ch.grounded {
            return Ok(false);
        }
        ch.vertical_velocity = ch.desc.jump_speed;
        ch.grounded = false;
        Ok(true)
    }

    fn cast_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult {
        self.cast_ray_with_filter(
            &self.broad_phase,
            origin,
            direction,
            max_distance,
            QueryFilter::default().groups(GAMEPLAY_GROUPS),
        )
    }

    fn cast_ray_excluding(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        exclude_body: Option<BodyId>,
        exclude_character: Option<CharacterId>,
    ) -> RaycastResult {
        let mut filter = QueryFilter::default().groups(GAMEPLAY_GROUPS);
        if let Some(body_id) = exclude_body {
            if let Some(entry) = self.bodies_by_id.get(&body_id) {
                filter = filter.exclude_rigid_body(entry.handle);
            }
        }
        if let Some(char_id) = exclude_character {
            if let Some(ch) = self.character(char_id) {
                filter = filter.exclude_rigid_body(ch.body);
            }
        }
        self.cast_ray_with_filter(&self.broad_phase, origin, direction, max_distance, filter)
    }

    fn cast_ray_world(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult {
        let characters = &self.collider_character;
        let skip_characters =
            |handle: ColliderHandle, _: &Collider| !characters.contains_key(&handle);
        if let Some(liquid) = self.ignored_liquid() {
            return self.cast_ray_with_filter(
                &self.broad_phase, origin, direction, max_distance,
                QueryFilter::default().groups(GAMEPLAY_GROUPS)
                    .exclude_collider(liquid).predicate(&skip_characters),
            );
        }
        // The full BVH retains the existing hit order for coincident meshes
        // and keeps triangle material lookup on the original shape.
        let terrain = self.terrain.as_ref().filter(|terrain| terrain.liquid.is_none());
        let query = || self.cast_ray_with_filter(
            terrain.map_or(&self.broad_phase, |terrain| &terrain.query_bvh),
            origin,
            direction,
            max_distance,
            QueryFilter::default().groups(GAMEPLAY_GROUPS).predicate(&skip_characters),
        );
        // Repeated support rays benefit from reuse. Leave arbitrary
        // directions (in particular fire confirmation) on the direct path.
        if terrain.is_some()
            && self.characters.len() >= TERRAIN_PROBE_THRESHOLD
            && direction == -Vec3::Y
        {
            terrain_query(
                &self.terrain_probes.rays,
                [origin.x, origin.y, origin.z, direction.x, direction.y, direction.z, max_distance],
                query,
            )
        } else {
            query()
        }
    }

    fn capsule_blocked(&self, center: Vec3, half_height: f32, radius: f32) -> bool {
        // The inherent helper holds the implementation (plan 55 N3).
        RapierPhysicsWorld::capsule_blocked(self, center, half_height, radius)
    }

    fn overlap_sphere(&self, center: Vec3, radius: f32) -> Vec<BodyId> {
        if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return Vec::new();
        }
        let _zone = gwe_profiler::zone!("phys/overlap");
        let shape = Ball::new(radius);
        let pos = Pose::from_translation(to_vec(center));
        let queries = self.query_pipeline(QueryFilter::default().groups(GAMEPLAY_GROUPS));
        let mut out = Vec::new();
        for (handle, _collider) in queries.intersect_shape(pos, &shape) {
            if let Some(id) = self.collider_body.get(&handle) {
                out.push(*id);
            }
        }
        out
    }

    fn body_count(&self) -> usize {
        self.bodies_by_id.len()
    }

    fn stats(&self) -> WorldStats {
        WorldStats {
            bodies: self.bodies_by_id.len() as u32,
            colliders: self.colliders.len() as u32,
            characters: self.characters.iter().flatten().count() as u32,
            steps: self.steps,
        }
    }
}

// Private workspace handoff for WorldSim. Keep the public PhysicsWorld
// contract and the standalone Rapier backend independent of sim scratch.
#[cfg(feature = "sim-internal")]
#[doc(hidden)]
pub fn move_sim_batch(
    world: &mut RapierPhysicsWorld,
    requests: &[CharacterMoveRequest],
    dt: f32,
    buffer: Vec<CharacterMoveOutcome>,
) -> Result<Vec<CharacterMoveOutcome>, PhysicsError> {
    world.resolve_batch(requests, dt, buffer)
}

impl RapierPhysicsWorld {
    /// Compute idle Fast queries for an unpublished travel scene. This only
    /// fills query scratch. The first batch checks ID, dt, pose, support,
    /// grounded state and desired velocity again before using any result.
    #[doc(hidden)]
    pub fn warm_spawn_moves(&mut self, ids: &[CharacterId], dt: f32) {
        // index_terrain sets spawning during the terrain-only step. By the
        // time the scene worker gets the roster that step has completed.
        if self.steps != 1 || !self.crowd.spawning || self.crowd.blocked || self.crowd.pending
            || self.terrain.is_none() || !dt.is_finite() || dt <= 0.0 { return; }
        let _zone = gwe_profiler::zone!("startup/rapier/spawn_moves");
        self.batch_computed.resize_with(ids.len(), || None);
        {
            let ctx = MoveCtx {
                broad_phase: &self.broad_phase,
                guard_walk: self.guard_walk,
                probes: self.cache_movement().then_some(&self.terrain_probes),
                terrain: self.terrain.as_ref().map(|terrain| &terrain.query_bvh),
                ignored_liquid: None,
                mesh: Self::walk_meshes(self.terrain.as_deref(), &self.bodies, &self.colliders, None),
                dispatcher: self.narrow_phase.query_dispatcher(),
                bodies: &self.bodies,
                colliders: &self.colliders,
                collider_body: &self.collider_body,
                collider_character: &self.collider_character,
                gravity: self.gravity,
                bodies_by_id: &self.bodies_by_id,
            };
            let chars = &self.characters;
            let fill = |(slot, &id): (&mut Option<BatchMove>, &CharacterId)| {
                let Some(entry) = chars.get(id.0 as usize).and_then(Option::as_ref) else { return };
                if entry.grounded || entry.support_y.is_some() || entry.vertical_velocity.to_bits() != 0
                    || !matches!(entry.desc.mode, ControllerMode::Fast) { return; }
                let result = ctx.compute_move(&entry.setup(), entry.state(), Vector::ZERO, dt, false);
                if result.log.count != 0 { return; }
                let mut row = BatchMove::new(&result, None);
                // Validate the next grounded query on the same immutable
                // terrain. Only promote an exact fixed point after spawn.
                let rest_dy = if result.grounded && result.vertical_velocity.to_bits() == 0 {
                    let state = CharMoveState {
                        position: result.position,
                        grounded: true,
                        vertical_velocity: 0.0,
                        support_y: result.support_y,
                    };
                    let rest = ctx.compute_move(&entry.setup(), state, Vector::ZERO, dt, false);
                    let fixed = rest.log.count == 0 && rest.grounded && rest.vertical_velocity.to_bits() == 0
                        && rest.support_y.map(f32::to_bits) == result.support_y.map(f32::to_bits)
                        && rest.sliding_down_slope == result.sliding_down_slope
                        && rest.velocity.to_array().map(f32::to_bits) == result.velocity.to_array().map(f32::to_bits)
                        && rest.position.to_array().map(f32::to_bits) == result.position.to_array().map(f32::to_bits)
                        && rest.translation.x.to_bits() == 0 && rest.translation.z.to_bits() == 0;
                    // The reported displacement can be nonzero even when
                    // adding it to the centre rounds back to the same pose.
                    fixed.then_some(rest.translation.y)
                } else {
                    None
                };
                row.cached = Some(CachedMove {
                    spawned: true, rest_dy, start: entry.position, desired: Vector::ZERO,
                    id, dt, translation: result.translation,
                });
                *slot = Some(row);
            };
            #[cfg(feature = "parallel")]
            {
                use rayon::prelude::*;
                self.batch_computed.par_iter_mut().zip(ids.par_iter()).for_each(fill);
            }
            #[cfg(not(feature = "parallel"))]
            self.batch_computed.iter_mut().zip(ids).for_each(fill);
        }
    }

    fn resolve_batch(
        &mut self,
        requests: &[CharacterMoveRequest],
        dt: f32,
        buffer: Vec<CharacterMoveOutcome>,
    ) -> Result<Vec<CharacterMoveOutcome>, PhysicsError> {
        #[cfg(not(feature = "parallel"))]
        drop(buffer);
        if !dt.is_finite() || dt <= 0.0 {
            return Err(PhysicsError::InvalidArgument("dt must be finite and > 0"));
        }
        if requests.iter().any(|r| !r.desired_velocity.is_finite()) {
            return Err(PhysicsError::InvalidArgument("desired_velocity must be finite"));
        }
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        // One zone for the whole batch on the calling thread: the per-character work runs in
        // parallel (rayon) inside it, so a per-character zone would only add noise.
        let _zone = gwe_profiler::zone!("phys/characters_batch");
        let n = requests.len();
        // A character may appear at most once: the moves are resolved against one snapshot
        // of the world and applied afterwards. `CharacterId`s are dense, so the duplicate
        // check is an O(1) epoch stamp per slot instead of a hash set.
        let validate = gwe_profiler::zone!("phys/batch/validate");
        #[cfg(feature = "parallel")]
        let parallel_apply = n >= BATCH_APPLY_PARALLEL_THRESHOLD && rayon::current_num_threads() > 1;
        // A consecutive range proves uniqueness without an epoch table. Its
        // slots may include removed characters, which still fail individually.
        #[cfg(feature = "parallel")]
        let dense_len = {
            let start = requests[0].character.0 as usize;
            if parallel_apply && n <= self.characters.len().saturating_sub(start) {
                let prefix = requests.iter().enumerate()
                    .position(|(i, r)| r.character.0 as usize != start + i).unwrap_or(n);
                // A traveller can replace one of the vacant final slots. Prove
                // the small suffix is disjoint and unique before any writes.
                if prefix == n || (prefix >= CROWD_STEP_MIN && n - prefix <= 64
                    && requests[prefix..].iter().enumerate().all(|(i, r)| {
                        let id = r.character.0 as usize;
                        id >= start + prefix && id < self.characters.len()
                            && !requests[prefix..prefix+i].iter().any(|q| q.character == r.character)
                    }))
                { prefix } else { 0 }
            } else { 0 }
        };
        #[cfg(feature = "parallel")]
        let dense = dense_len != 0;
        #[cfg(not(feature = "parallel"))]
        let dense = false;
        if n > 1 && !dense {
            self.batch_epoch = self.batch_epoch.wrapping_add(1);
            if self.batch_epoch == 0 {
                self.batch_seen.fill(0);
                self.batch_epoch = 1;
            }
            let epoch = self.batch_epoch;
            for (i, req) in requests.iter().enumerate() {
                #[cfg(not(feature = "parallel"))]
                let _ = i; // only the parallel apply tail needs the request index
                let idx = req.character.0 as usize;
                if idx >= self.characters.len() {
                    // Unknown ids fail individually in step 2; never grow the
                    // stamp table by a bogus id (e.g. `u32::MAX`).
                    continue;
                }
                if self.batch_seen.len() <= idx {
                    self.batch_seen.resize(idx + 1, 0);
                    // `batch_pos` maps a stamped slot back to its request (parallel step 2).
                    #[cfg(feature = "parallel")]
                    self.batch_pos.resize(idx + 1, 0);
                }
                if self.batch_seen[idx] == epoch {
                    return Err(PhysicsError::InvalidArgument(
                        "duplicate character id in batch",
                    ));
                }
                self.batch_seen[idx] = epoch;
                #[cfg(feature = "parallel")]
                {
                    self.batch_pos[idx] = i as u32;
                }
            }
        }

        // A second batch needs to see every previous next pose, including
        // a queued move that returns to the current position.
        self.flush_crowd_targets();
        if self.crowd.blocked
            || (self.crowd.spawning && self.crowd.prepared.is_none())
            || n < CROWD_STEP_MIN
            || self.collider_character.len() < CROWD_STEP_MIN
            || self.terrain.is_none()
        {
            self.crowd.blocked = true;
        } else {
            self.crowd.edits_before_batch = self.crowd.edits.len();
            self.crowd.pending = true;
        }
        drop(validate);
        let compute_batch = gwe_profiler::zone!("phys/batch/compute");
        // 1) Workers fill the output in request order and retain only compact
        // controller state in scratch. Rapier bodies and colliders stay frozen until join.
        if self.batch_computed.len() < n {
            self.batch_computed.resize_with(n, || None);
        }
        #[cfg(feature = "parallel")]
        let filter = (parallel_apply || self.crowd.pending) && self.filter_body_writes;
        #[cfg(feature = "parallel")]
        let committed_step = {
            let range = (dense && self.crowd.pending).then_some((requests[0].character, dense_len));
            let consecutive = range.is_some() && self.crowd.dense_range == range;
            self.crowd.dense_range = range;
            // Fresh controllers have identical current and queued poses.
            // Any teleport or direct move since spawn is tagged as an edit.
            let fresh = range.is_some() && self.crowd.spawning;
            (fresh || (consecutive && self.crowd.was_query_only)).then_some(self.steps)
        };
        let outcomes = {
            let ctx = MoveCtx {
                broad_phase: &self.broad_phase,
                guard_walk: self.guard_walk,
                probes: self.cache_movement().then_some(&self.terrain_probes),
                terrain: self.terrain.as_ref().map(|terrain| &terrain.query_bvh),
                ignored_liquid: None,
                mesh: Self::walk_meshes(self.terrain.as_deref(), &self.bodies, &self.colliders, None),
                dispatcher: self.narrow_phase.query_dispatcher(),
                bodies: &self.bodies,
                colliders: &self.colliders,
                collider_body: &self.collider_body,
                collider_character: &self.collider_character,
                gravity: self.gravity,
                bodies_by_id: &self.bodies_by_id,
            };
            let computed = &mut self.batch_computed[..n];
            let compute = |slot: &mut Option<BatchMove>,
                           req: &CharacterMoveRequest,
                           entry: Option<&CharacterEntry>| {
                let Some(entry) = entry else {
                    *slot = None;
                    return CharacterMoveOutcome::failed(
                        req.character,
                        Vec3::ZERO,
                        PhysicsError::InvalidCharacter(req.character),
                    );
                };
                // Fast ignores other characters. Setup is immutable for a
                // character ID. Gravity and terrain changes clear all rows.
                let desired = to_vec(req.desired_velocity);
                // Even an exact query hit can have a different pending body pose.
                #[cfg(feature = "parallel")]
                let target = |position| {
                    let committed = committed_step.filter(|_| {
                        (req.character.0 as usize) < requests[0].character.0 as usize + dense_len
                    });
                    if filter && unchanged_batch_target(ctx.bodies, entry, position, committed) {
                        None
                    } else {
                        Some(entry.body)
                    }
                };
                #[cfg(not(feature = "parallel"))]
                let target = |_: Vector| Some(entry.body);
                let cacheable = ctx.terrain.is_some()
                    && matches!(entry.desc.mode, ControllerMode::Fast)
                    && entry.vertical_velocity.to_bits() == 0;
                if cacheable {
                    if let Some(row) = slot {
                        if let Some(out) = row.cached_result(req.character, dt, entry, desired) {
                            row.target = target(row.position);
                            // Spawn probes are one-shot and do not count as
                            // a resting or walking hit on a grounded capsule.
                            if entry.grounded {
                                row.reused = true;
                                row.walk_reused = desired.to_array().map(f32::to_bits) != [0; 3];
                            } else {
                                // The outgoing spawn translation is already in out.
                                row.cached = row.cached.take().and_then(|mut c| {
                                    c.spawned = false;
                                    c.start = row.position;
                                    c.translation = Vector::new(0.0, c.rest_dy.take()?, 0.0);
                                    Some(c)
                                });
                            }
                            return out;
                        }
                    }
                }
                let result = ctx.compute_move(&entry.setup(), entry.state(), desired, dt, false);
                let mut row = BatchMove::new(&result, target(result.position));
                if cacheable && entry.grounded
                    && result.grounded
                    && result.vertical_velocity.to_bits() == 0
                    && result.log.count == 0
                    && entry.support_y.map(f32::to_bits) == result.support_y.map(f32::to_bits)
                {
                    row.cached = Some(CachedMove {
                        spawned: false,
                        rest_dy: None,
                        start: entry.position,
                        desired,
                        id: req.character,
                        dt,
                        translation: result.translation,
                    });
                }
                *slot = Some(row);
                applied_outcome(req, &result, dt)
            };
            #[cfg(feature = "parallel")]
            {
                use rayon::prelude::*;
                if dense {
                    // CharacterEntry is private to this request. All collision
                    // queries read the separate, immutable MoveCtx, including
                    // when the Full controller can see other capsules.
                    let start = requests[0].character.0 as usize;
                    let resolve = |slot: &mut Option<BatchMove>,
                                   req: &CharacterMoveRequest,
                                   entry: &mut Option<CharacterEntry>| {
                        let outcome = compute(slot, req, entry.as_ref());
                        let decision = if let (Some(entry), Some(row)) = (entry, slot) {
                            entry.apply(row);
                            CrowdStep::decision(row)
                        } else {
                            0
                        };
                        (outcome, decision)
                    };
                    let entries = &mut self.characters[start..start + dense_len];
                    let mut outcomes = buffer;
                    // Reuse initialized output rows. Each task can finish without
                    // waiting for another worker to propagate an unzip result.
                    // A growing batch or a missing scratch buffer uses Rayon collection.
                    if self.crowd.pending && outcomes.len() >= dense_len
                        && dense_len >= CROWD_STEP_MIN && rayon::current_num_threads() >= 4
                    {
                        let block = CrowdStep::motion_block(dense_len, rayon::current_num_threads());
                        outcomes.truncate(dense_len);
                        self.crowd.decisions.resize(dense_len, 0);
                        let samples = &mut self.crowd.motion_times;
                        samples.resize(dense_len.div_ceil(block), (0, 0));
                        let start = gwe_profiler::enabled().then(std::time::Instant::now);
                        let elapsed = || start.map_or(0, |t| t.elapsed().as_nanos() as u64);
                        let blocks = computed[..dense_len].chunks_mut(block)
                            .zip(requests[..dense_len].chunks(block))
                            .zip(entries.chunks_mut(block))
                            .zip(outcomes.chunks_mut(block))
                            .zip(self.crowd.decisions.chunks_mut(block));
                        let resolve = &resolve;
                        let block_count = samples.len();
                        let workers = rayon::current_num_threads().min(block_count);
                        #[cfg(windows)]
                        let dispatch = self.crowd.worker_dispatch.prepare(samples.len());
                        #[cfg(not(windows))]
                        let dispatch = std::iter::repeat(());
                        let jobs = blocks.zip(samples.iter_mut()).zip(dispatch).map(
                            |((((((slots, reqs), chars), out), flags), time), _probe)| move || {
                                let begin = elapsed();
                                let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/compute_dense");
                                let len = slots.len();
                                let mut run = |range: std::ops::Range<usize>| {
                                    for i in range {
                                        (out[i], flags[i]) = resolve(&mut slots[i], &reqs[i], &mut chars[i]);
                                    }
                                };
                                #[cfg(windows)]
                                if let Some(probe) = _probe {
                                    probe.measure(len, run);
                                } else {
                                    run(0..len);
                                }
                                #[cfg(not(windows))]
                                run(0..len);
                                *time = (begin, elapsed());
                            },
                        );
                        // A preempted worker must not hold the next claim.
                        if CrowdStep::publish_motion_blocks(block_count, workers) {
                            rayon::in_place_scope(|scope| {
                                let mut jobs = jobs;
                                let first = jobs.next().expect("nonempty dense batch");
                                for job in jobs {
                                    scope.spawn(move |_| job());
                                }
                                first();
                            });
                        } else {
                            // Bound task creation for large queues. Release the
                            // iterator lock before running any collision query.
                            let pending = std::sync::Mutex::new(jobs);
                            let drain = || loop {
                                let next = pending.lock().unwrap().next();
                                let Some(job) = next else { break };
                                job();
                            };
                            rayon::in_place_scope(|scope| {
                                for _ in 1..workers {
                                    scope.spawn(|_| drain());
                                }
                                drain();
                            });
                        }
                        if start.is_some() {
                            let tail = CrowdStep::motion_tail(samples, elapsed());
                            #[cfg(windows)]
                            self.crowd.worker_dispatch.record(self.steps, samples);
                            let names = [
                                "mt/capsules/longest_ms",
                                "mt/capsules/join_tail_ms",
                                "mt/capsules/last_start_ms",
                                "mt/capsules/finisher_start_ms",
                                "mt/capsules/finisher_duration_ms",
                                "mt/capsules/solo_tail_ms",
                            ];
                            for (name, value) in names.into_iter().zip(tail) {
                                gwe_profiler::record_ns(name, value);
                                gwe_profiler::plot(name, value as f64 * 1e-6);
                            }
                        }
                    } else {
                        let resolved = computed[..dense_len]
                            .par_iter_mut()
                            .zip(requests[..dense_len].par_iter())
                            .zip(entries.par_iter_mut())
                            .with_min_len(16)
                            .with_max_len(128)
                            .map_init(
                                || gwe_profiler::tracy_zone!(rayon, "worker/phys/compute_dense"),
                                |_, ((slot, req), entry)| resolve(slot, req, entry),
                            );
                        if self.crowd.pending {
                            resolved.unzip_into_vecs(&mut outcomes, &mut self.crowd.decisions);
                        } else {
                            resolved.map(|(outcome, _)| outcome).collect_into_vec(&mut outcomes);
                        }
                    }
                    for i in dense_len..n {
                        let req = &requests[i];
                        let entry = &mut self.characters[req.character.0 as usize];
                        let slot = &mut computed[i];
                        outcomes.push(compute(slot, req, entry.as_ref()));
                        let mut decision = 0;
                        if let (Some(entry), Some(row)) = (entry, slot) {
                            entry.apply(row);
                            decision = CrowdStep::decision(row);
                        }
                        if self.crowd.pending {
                            self.crowd.decisions.push(decision);
                        }
                    }
                    outcomes
                } else {
                    // An arrival may replace a single reserved slot with a
                    // non-consecutive ID. Reuse the outcome storage and emit
                    // compact flags here too. Apply entries only after the join.
                    let resolved = computed
                        .par_iter_mut()
                        .zip(requests.par_iter())
                        .map_init(
                            || gwe_profiler::tracy_zone!(rayon, "worker/phys/compute"),
                            |_, (slot, req)| {
                                let entry = self.characters.get(req.character.0 as usize);
                                let outcome = compute(slot, req, entry.and_then(Option::as_ref));
                                (outcome, slot.as_ref().map_or(0, CrowdStep::decision))
                            },
                        );
                    let mut outcomes = buffer;
                    if self.crowd.pending {
                        resolved.unzip_into_vecs(&mut outcomes, &mut self.crowd.decisions);
                    } else {
                        resolved.map(|(outcome, _)| outcome).collect_into_vec(&mut outcomes);
                    }
                    outcomes
                }
            }
            #[cfg(not(feature = "parallel"))]
            {
                computed
                    .iter_mut()
                    .zip(requests.iter())
                    .map(|(slot, req)| {
                        let entry = self.characters.get(req.character.0 as usize);
                        compute(slot, req, entry.and_then(Option::as_ref))
                    })
                    .collect()
            }
        };
        drop(compute_batch);

        // 2) Step 0 guaranteed one writer per valid character.
        #[cfg(feature = "parallel")]
        if parallel_apply {
            if !dense {
                self.apply_scattered_entries(n);
            }
            if dense_len != n && self.crowd.pending {
                self.crowd.defer_decisions(|i| requests[i as usize].character);
            } else if dense && self.crowd.pending {
                // Consecutive IDs and indexed unzip preserve request order,
                // including holes. No second read of all controller states.
                self.crowd.defer_dense(requests[0].character);
            } else {
                self.apply_batch_targets(n);
            }
            return Ok(outcomes);
        }
        let _apply = gwe_profiler::zone!("phys/batch/apply_serial");
        for (req, state) in requests.iter().zip(&self.batch_computed) {
            let Some(state) = state else { continue };
            let entry = self.characters[req.character.0 as usize]
                .as_mut()
                .expect("computed move requires a live character");
            entry.apply(state);
            if let Some(handle) = state.target {
                if self.crowd.pending {
                    self.crowd.blocked |= !state.position.is_finite();
                    self.crowd.targets.push(req.character);
                } else if let Some(rb) = self.bodies.get_mut(handle) {
                    CrowdStep::queue_translation(rb, state.position);
                }
            }
        }
        Ok(outcomes)
    }
}

#[cfg(all(test, feature = "parallel"))]
mod batch_writes;
#[cfg(test)]
mod stage4_contacts {
    use super::*;

    #[test]
    fn removing_either_endpoint_expires_only_attached_joint_ids() {
        let mut world = RapierPhysicsWorld::new();
        let body = BodyDesc::dynamic(ColliderShape::sphere(0.1));
        let [a, b, c, d] = std::array::from_fn(|_| world.add_body(&body).unwrap());
        let fixed = |body1, body2| JointDesc {
            body1, body2,
            kind: JointKind::Fixed { anchor1: Vec3::ZERO, anchor2: Vec3::ZERO },
        };
        let ab = world.add_joint(&fixed(a, b)).unwrap();
        let bc = world.add_joint(&fixed(b, c)).unwrap();
        let cd = world.add_joint(&fixed(c, d)).unwrap();
        world.remove_body(b).unwrap();
        assert_eq!(world.joints.len(), 1);
        let replacement = world.add_body(&body).unwrap();
        let fresh = world.add_joint(&fixed(a, replacement)).unwrap();
        for old in [ab, bc] {
            assert!(matches!(world.remove_joint(old), Err(PhysicsError::InvalidArgument(_))));
        }
        assert_eq!(world.joint_count(), 2);
        world.remove_joint(fresh).unwrap();
        world.remove_joint(cd).unwrap();
        for i in 0..100 {
            let other = world.add_body(&body).unwrap();
            let dead = world.add_joint(&fixed(other, a)).unwrap();
            world.remove_body(other).unwrap();
            let live = world.add_joint(&fixed(a, c)).unwrap();
            assert!(world.remove_joint(dead).is_err(), "cycle {i}");
            world.remove_joint(live).unwrap();
        }
        world.next_joint_id = u32::MAX;
        assert!(world.add_joint(&fixed(a, c)).is_err());
        assert_eq!(world.joint_count(), 0);
        assert!(world.joints.is_empty());
    }

    #[test]
    fn contact_probes_keep_both_colliding_keys_and_refresh_the_recent_hit() {
        let slots = ProbeSlots::<bool, 1, 2>::default();
        // These distinct bit patterns all map to bucket zero.
        let a = [0.0];
        let b = [f32::from_bits(28_657)];
        let c = [f32::from_bits(57_314)];
        assert!(terrain_query(&slots, a, || true));
        assert!(!terrain_query(&slots, b, || false));
        assert!(terrain_query(&slots, a, || panic!("conflict lost the first key")));
        assert!(!terrain_query(&slots, c, || false));
        assert!(terrain_query(&slots, a, || panic!("recent hit was evicted")));
        assert!(terrain_query(&slots, b, || true));
    }

    #[test]
    fn terrain_probe_contention_and_bit_changes_fall_back_to_query() {
        let slots = ProbeSlots::<bool, 1>::default();
        assert!(terrain_query(&slots, [0.0], || true));
        assert!(terrain_query(&slots, [0.0], || panic!("exact repeat")));
        {
            // The all-zero key hashes to slot zero.
            let _busy = slots.get().unwrap()[0].lock().unwrap();
            assert!(!terrain_query(&slots, [0.0], || false));
        }
        assert!(terrain_query(&slots, [0.0], || panic!("busy lookup replaced entry")));
        assert!(!terrain_query(&slots, [-0.0], || false));
    }

    #[test]
    fn crowd_departure_keeps_queries_and_rejoins_on_reuse() {
        let mut world = RapierPhysicsWorld::new();
        world.guard_npc_walks(true);
        let dt = 1. / 60.;
        let mesh = ColliderShape::trimesh(
            vec![Vec3::new(-200., 0., -200.), Vec3::new(0., 0., 200.), Vec3::new(200., 0., -200.)],
            vec![[0, 1, 2]],
        );
        world.add_body(&BodyDesc::static_body(mesh)).unwrap();
        world.step(dt);
        let mut requests = Vec::new();
        let mut desc = CharacterControllerDesc::human(Vec3::ZERO);
        desc.mode = ControllerMode::Fast;
        for i in 0..CROWD_STEP_MIN + 2 {
            desc.position = Vec3::new((i % 96) as f32 - 48., 0.92, (i / 96) as f32 - 48.);
            let id = world.create_character(&desc).unwrap();
            requests.push(CharacterMoveRequest::new(id, Vec3::ZERO));
        }
        let tick = |world: &mut RapierPhysicsWorld, batch: &[CharacterMoveRequest]| {
            world.resolve_batch(batch, dt, Vec::new()).unwrap();
            world.step(dt);
        };
        tick(&mut world, &requests);
        assert!(world.crowd.was_query_only);
        let gone = requests.remove(20).character;
        let old = world.character(gone).unwrap().collider;
        world.remove_character(gone).unwrap();
        assert_eq!(world.crowd.departed, [old]);
        tick(&mut world, &requests);
        assert!(world.crowd.was_query_only && world.crowd.departed.is_empty());
        assert!(world.character_position(gone).is_none());
        assert!(!world.cast_ray(Vec3::new(-28., 3., -48.), -Vec3::Y, 2.5).hit);
        desc.position = Vec3::new(-28., 0.92, -48.);
        let added = world.create_character(&desc).unwrap();
        requests.push(CharacterMoveRequest::new(added, Vec3::ZERO));
        tick(&mut world, &requests);
        assert!(!world.crowd.was_query_only);
        assert!(world.character_position(added).is_some());
        assert!(world.cast_ray(Vec3::new(-28., 3., -48.), -Vec3::Y, 2.5).hit);
    }

    #[test]
    fn fast_probes_match_uncached_walk_and_expire_on_topology_change() {
        let mut world = RapierPhysicsWorld::new();
        world.guard_npc_walks(true);
        let mesh = ColliderShape::trimesh(
            vec![
                Vec3::new(-4., 0., -4.), Vec3::new(4., 0., -4.),
                Vec3::new(-4., 0., 4.), Vec3::new(4., 0., 4.),
                Vec3::new(0., 0., -2.), Vec3::new(0., 0., 2.),
                Vec3::new(0., 2., -2.), Vec3::new(0., 2., 2.),
            ],
            vec![[0, 2, 1], [1, 2, 3], [4, 5, 6], [5, 7, 6]],
        );
        world.add_body(&BodyDesc::static_body(mesh)).unwrap();
        let mut desc = CharacterControllerDesc::human(Vec3::new(-1., 0.92, 0.));
        desc.mode = ControllerMode::Fast;
        let id = world.create_character(&desc).unwrap();
        let dt = 1. / 60.;
        world.step(dt);
        assert!(world.move_ctx().probes.is_none());
        world.characters.resize_with(TERRAIN_PROBE_THRESHOLD, || None);
        let entry = world.character(id).unwrap();
        let cached = world.move_ctx();
        let mut reference = world.move_ctx();
        reference.probes = None;
        reference.mesh = None;
        assert!(cached.mesh.is_some());
        let q = cached.filtered_pipeline(entry.body, &|_, _| true);
        let point = |(h, hit): (ColliderHandle, RayIntersection)| {
            (h, hit.time_of_impact.to_bits(), hit.normal.to_array().map(f32::to_bits))
        };
        // Hit exactly at the range limit, just beyond, at seams and outside the mesh.
        for x in [-4., -1., 0., 1., 4., 5.] {
            for dir in [-Vector::Y, Vector::X, -Vector::X] {
                let ray = Ray::new(Vector::new(x, 1., 0.), dir);
                for limit in [0.99999, 1., 1.00001, 7.] {
                    assert_eq!(
                        walk_ray(cached.mesh, &q, &ray, limit).map(point),
                        q.cast_ray_and_get_normal(&ray, limit, true).map(point)
                    );
                }
            }
        }
        let run = |ctx: &MoveCtx<'_>, state, velocity| {
            let req = CharacterMoveRequest::new(id, velocity);
            let result = ctx.compute_move(&entry.setup(), state, to_vec(velocity), dt, false);
            (applied_outcome(&req, &result, dt), result.support_y.map(f32::to_bits))
        };
        for x in [-1., -0.37, -0.35, 0.35, 4.1] {
            for y in [0.92, 1.02, 2.5] {
                let state = CharMoveState {
                    position: Vector::new(x, y, 0.),
                    vertical_velocity: 0.,
                    grounded: true,
                    support_y: Some(0.),
                };
                for v in [Vec3::X, -Vec3::X, Vec3::new(2., 0., 3.), Vec3::Y, Vec3::ZERO] {
                    let expected = run(&reference, state, v);
                    for _ in 0..2 {
                        assert_eq!(run(&cached, state, v), expected, "x={x} y={y} v={v:?}");
                    }
                }
            }
        }
        assert!(world.terrain_probes.walk.get().is_some());
        assert!(world.terrain_probes.fans.get().is_some());
        assert!(world.terrain_probes.steps.get().is_some());
        assert!(world.terrain_probes.ground.get().is_some());
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2))).unwrap();
        assert!(world.move_ctx().probes.is_none());
        assert!(world.terrain_probes.walk.get().is_none());
        assert!(world.terrain_probes.fans.get().is_none());
        assert!(world.terrain_probes.steps.get().is_none());
        assert!(world.terrain_probes.ground.get().is_none());
    }

    #[test]
    fn step_probes_follow_the_indexed_liquid_filter() {
        let mut world = RapierPhysicsWorld::new();
        split_liquid_fixture(&mut world);
        world.step(1. / 60.);
        world.optimize_split_liquid(true);
        world.characters.resize_with(TERRAIN_PROBE_THRESHOLD, || None);
        let key = [0.; 17];
        let probes = world.move_ctx().probes.unwrap();
        assert_eq!(terrain_query(&probes.steps, key, || Some(Vector::Y)), Some(Vector::Y));
        world.with_liquid_passthrough(|world| {
            assert!(world.move_ctx().probes.is_none());
        });
        let probes = world.move_ctx().probes.unwrap();
        assert_eq!(terrain_query(&probes.steps, key, || panic!("lost step")), Some(Vector::Y));
        world.optimize_split_liquid(false);
        assert!(world.terrain_probes.steps.get().is_none());
    }

    #[test]
    fn cached_step_distinguishes_support_heights_at_the_same_position() {
        let mut world = RapierPhysicsWorld::new();
        // One fixed collider. Its front face stops the horizontal fan,
        // but the top can be reached from the higher of two supports.
        let curb = ColliderShape::cuboid(1., 0.21, 2.);
        world.add_body(&BodyDesc::static_body(curb).at(Vec3::new(1., 0.21, 0.))).unwrap();
        let desc = CharacterControllerDesc::human(Vec3::new(-0.4, 0.92, 0.))
            .with_mode(ControllerMode::Fast)
            .with_step(0.45, 0.35);
        let id = world.create_character(&desc).unwrap();
        world.step(1. / 60.);
        world.characters.resize_with(TERRAIN_PROBE_THRESHOLD, || None);
        let entry = world.character(id).unwrap();
        let cached = world.move_ctx();
        let mut reference = world.move_ctx();
        reference.probes = None;
        for height in [0., -0.1, 0., -0.1] {
            let state = CharMoveState {
                position: to_vec(desc.position),
                vertical_velocity: 0.,
                grounded: true,
                support_y: Some(height),
            };
            let run = |ctx: &MoveCtx<'_>| {
                ctx.compute_move(&entry.setup(), state, Vector::X * 6., 1. / 60., false)
            };
            let expected = run(&reference);
            let actual = run(&cached);
            assert_eq!(expected.position.x > 0., height == 0.);
            assert_eq!(actual.position, expected.position);
            assert_eq!(actual.support_y, expected.support_y);
        }
        let slots = world.terrain_probes.steps.get().unwrap();
        for success in [true, false] {
            assert!(slots.iter().any(|slot| {
                slot.lock().unwrap()[0].is_some_and(|(_, p)| p.is_some() == success)
            }));
        }
    }

    #[test]
    fn terrain_probes_are_exact_and_expire_with_the_level() {
        let mut world = RapierPhysicsWorld::new();
        // Empty slots left by removals suffice to exercise the crowd path.
        world.characters.resize_with(TERRAIN_PROBE_THRESHOLD, || None);
        let mesh = ColliderShape::trimesh(
            vec![Vec3::new(-2., 0., -2.), Vec3::new(0., 0., 2.), Vec3::new(2., 0., -2.)],
            vec![[0, 1, 2]],
        );
        let body = world.add_body(&BodyDesc::static_body(mesh)).unwrap();
        world.step(1. / 60.);
        let p = Vec3::new(0., 0.875, 0.);
        for _ in 0..2 {
            assert!(world.capsule_blocked(p, 0.55, 0.35));
            assert!(!world.capsule_blocked(p, 0.46, 0.35));
            assert!(!world.capsule_blocked(p, 0.55, 0.30));
            assert!(!world.capsule_blocked(p + Vec3::Y, 0.55, 0.35));
            assert!(world.cast_ray_world(p, -Vec3::Y, 1.).hit);
            assert!(!world.cast_ray_world(p, Vec3::Y, 1.).hit);
            assert!(!world.cast_ray_world(p, -Vec3::Y, 0.8).hit);
        }
        assert!(world.terrain_probes.capsules.get().is_some());
        assert!(world.terrain_probes.rays.get().is_some());
        world.set_triangle_materials(body, [0].into_iter(), [(0, "glass")].into_iter());
        assert_eq!(
            world.cast_ray_world(p, -Vec3::Y, 1.).surface,
            Some(gwe_physics::ImpactSurface::Glass),
        );
        world.remove_body(body).unwrap();
        assert!(world.terrain_probes.capsules.get().is_none());
        assert!(world.terrain_probes.rays.get().is_none());
        world.step(1. / 60.);
        assert!(!world.capsule_blocked(p, 0.55, 0.35));
        assert!(!world.cast_ray_world(p, -Vec3::Y, 1.).hit);
    }

    #[test]
    fn terrain_capsule_matches_dispatcher_at_edges_and_after_topology_changes() {
        let mut world = RapierPhysicsWorld::new();
        let mesh = ColliderShape::trimesh(
            vec![
                Vec3::new(-2., 0., -2.),
                Vec3::new(2., 0., -2.),
                Vec3::new(-2., 0., 2.),
                Vec3::new(2., 0., 2.),
                Vec3::new(2., 2., 2.),
            ],
            vec![[0, 2, 1], [1, 2, 3], [1, 3, 4]],
        );
        world.add_body(&BodyDesc::static_body(mesh)).unwrap();
        world.step(1. / 60.);
        assert!(world.movement_mesh().is_some());
        let check = |world: &RapierPhysicsWorld| {
            let pipeline = world.query_pipeline(QueryFilter::default().groups(GAMEPLAY_GROUPS));
            for hh in [0., 0.46, 0.55] {
                let capsule = Capsule::new_y(hh, 0.35);
                let touch = hh + 0.35;
                for y in [0., touch.next_down(), touch, touch.next_up(), 1.5] {
                    for x in [-2.4, -2., 0., 1.65, 2., 2.35, 3.] {
                        for z in [-2., 0., 1.95, 2.1] {
                            let center = Vec3::new(x, y, z);
                            let pose = Pose::from_translation(to_vec(center));
                            let expected = pipeline.intersect_shape(pose, &capsule).next().is_some();
                            assert_eq!(
                                world.capsule_blocked(center, hh, 0.35),
                                expected,
                                "center={center:?} half_height={hh}",
                            );
                        }
                    }
                }
            }
        };
        check(&world);
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.25))
            .at(Vec3::new(3., 1.5, 0.))).unwrap();
        world.step(1. / 60.);
        assert!(world.movement_mesh().is_none());
        check(&world);
    }

    fn split_liquid_fixture(world: &mut RapierPhysicsWorld) -> (BodyId, BodyId) {
        let sheet = |y| ColliderShape::trimesh(
            vec![
                Vec3::new(-200., y, -200.),
                Vec3::new(0., y, 200.),
                Vec3::new(200., y, -200.),
            ],
            vec![[0, 1, 2]],
        );
        let bed = world.add_body(&BodyDesc::static_body(sheet(0.))).unwrap();
        let liquid = world.add_body(&BodyDesc::static_body(sheet(2.))).unwrap();
        world.mark_liquid_sheet(liquid).unwrap();
        (bed, liquid)
    }

    #[test]
    fn split_liquid_preserves_support_passthrough_and_material_hits() {
        let mut world = RapierPhysicsWorld::new();
        world.guard_npc_walks(true);
        let (bed, liquid) = split_liquid_fixture(&mut world);
        assert!(world.has_liquid_sheet());
        assert!(world.is_liquid_sheet(liquid));
        let (lo, hi) = world.liquid_bounds().unwrap();
        assert_eq!((lo.y, hi.y), (2., 2.));
        assert!(!world.is_liquid_sheet(bed));
        world.set_triangle_materials(liquid, [0].into_iter(), [(0, "glass")].into_iter());
        let dt = 1. / 60.;
        world.step(dt);
        assert!(world.terrain.is_none());
        world.optimize_split_liquid(true);
        assert!(world.move_ctx().mesh.unwrap().liquid.is_some());

        let ray_origin = Vec3::new(0., 4., 0.);
        let hit = world.cast_ray_world(ray_origin, -Vec3::Y, 8.);
        assert_eq!(hit.body, Some(liquid));
        assert_eq!(hit.surface, Some(gwe_physics::ImpactSurface::Glass));
        assert_eq!(world.cast_ray(ray_origin, -Vec3::Y, 8.).body, Some(liquid));
        assert!(world.capsule_blocked(Vec3::new(0., 2.2, 0.), 0.3, 0.15));
        assert!(!world.capsule_blocked(Vec3::new(0., 1., 0.), 0.3, 0.15));

        let desc = CharacterControllerDesc::human(ray_origin).with_mode(ControllerMode::Fast);
        let npc = world.create_character(&desc).unwrap();
        let start = world.character_resume_state(npc).unwrap();
        let walk = |world: &mut RapierPhysicsWorld| {
            for _ in 0..60 {
                world.move_character(npc, Vec3::X, dt).unwrap();
            }
            world.character_resume_state(npc).unwrap()
        };
        let indexed = walk(&mut world);
        assert!(indexed.grounded);
        assert!(indexed.position.y > 2.5);
        world.optimize_split_liquid(false);
        world.set_character_resume_state(npc, &start).unwrap();
        let reference = walk(&mut world);
        assert_eq!(indexed.position, reference.position);
        assert_eq!(indexed.support_y, reference.support_y);

        world.optimize_split_liquid(true);
        for mode in [ControllerMode::Fast, ControllerMode::Full] {
            let swimmer = world.create_character(&desc.clone().with_mode(mode)).unwrap();
            world.with_liquid_passthrough(|world| {
                assert_eq!(world.cast_ray_world(ray_origin, -Vec3::Y, 8.).body, Some(bed));
                for _ in 0..90 {
                    world.move_character(swimmer, Vec3::ZERO, dt).unwrap();
                }
            });
            assert!(world.character_grounded(swimmer).unwrap());
            assert!(world.character_position(swimmer).unwrap().y < 1.1);
            world.remove_character(swimmer).unwrap();
        }
        assert_eq!(world.cast_ray_world(ray_origin, -Vec3::Y, 8.).body, Some(liquid));

        let prop = world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.25))
            .at(Vec3::new(20., 3., 0.))).unwrap();
        world.step(dt);
        assert!(world.terrain.is_none());
        world.remove_body(prop).unwrap();
        world.step(dt);
        assert!(world.terrain.is_some());
        world.remove_body(liquid).unwrap();
        world.step(dt);
        assert!(!world.has_liquid_sheet());
        assert_eq!(world.liquid_bounds(), None);
        assert!(world.move_ctx().mesh.unwrap().liquid.is_none());
    }

    #[test]
    fn split_liquid_replay_keeps_crowd_query_step_and_other_supports() {
        let dt = 1. / 60.;
        let mut world = RapierPhysicsWorld::new();
        world.guard_npc_walks(true);
        world.optimize_split_liquid(true);
        split_liquid_fixture(&mut world);
        world.step(dt);
        let mut desc = CharacterControllerDesc::human(Vec3::ZERO).with_mode(ControllerMode::Fast);
        let mut requests = Vec::new();
        for index in 0..CROWD_STEP_MIN {
            desc.position = Vec3::new((index % 96) as f32 - 48., 2.92, (index / 96) as f32 - 80.);
            let id = world.create_character(&desc).unwrap();
            requests.push(CharacterMoveRequest::new(id, Vec3::ZERO));
        }
        let first = requests[0].character;
        let other = requests[1].character;
        let start = world.character_resume_state(first).unwrap();
        world.resolve_batch(&requests, dt, Vec::new()).unwrap();
        assert!(world.crowd.pending);
        assert!(world.character_grounded(first).unwrap());
        assert!(world.character_grounded(other).unwrap());

        let result = world.replay_vertical_through_liquid(first, start, dt).unwrap();
        assert!(result.translation.y < 0.);
        assert!(!result.grounded);
        assert!(world.crowd.pending && !world.crowd.blocked);
        world.step(dt);
        assert!(world.crowd.was_query_only);
        assert!(world.character_position(first).unwrap().y < start.position.y);
        assert!(world.character_grounded(other).unwrap());
        let first = world.character(first).unwrap();
        assert_eq!(world.colliders[first.collider].translation(), first.position);
    }

    #[test]
    fn empty_fan_shortcut_preserves_low_and_side_hits() {
        let mut world = RapierPhysicsWorld::new();
        // One thin side post and one curb below the centre rays.
        let mesh = ColliderShape::trimesh(
            vec![
                Vec3::new(0.4, 1.1, 0.15),
                Vec3::new(0.4, 1.6, 0.21),
                Vec3::new(0.4, 1.1, 0.27),
                Vec3::new(0.4, 0.0, 1.8),
                Vec3::new(0.4, 0.48, 2.0),
                Vec3::new(0.4, 0.0, 2.2),
            ],
            vec![[0, 2, 1], [3, 5, 4]],
        );
        world.add_body(&BodyDesc::static_body(mesh)).unwrap();
        world.step(1. / 60.);
        let q = world.query_pipeline(QueryFilter::default().groups(GAMEPLAY_GROUPS));
        let mut ctx = world.move_ctx();
        let indexed = ctx.mesh.take().expect("single static mesh");
        for (z, blocked) in [(0., true), (1., false), (2., true)] {
            let cast = |ctx: &MoveCtx<'_>| {
                ctx.horizontal_limit(
                    &q, Vector::new(0., 1., z), Vector::Y, Vector::X,
                    0.2, 0.5, 0.3, 0.02, 0.7, 0.2,
                )
            };
            ctx.mesh = None;
            let reference = cast(&ctx);
            assert_eq!(reference.blocked, blocked, "z={z}");
            ctx.mesh = Some(indexed);
            let hit = cast(&ctx);
            assert_eq!(hit.travel.to_bits(), reference.travel.to_bits());
            assert_eq!(hit.handle, reference.handle);
            assert_eq!(hit.normal, reference.normal);
        }
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2))).unwrap();
        assert!(world.move_ctx().mesh.is_none());
    }

    #[test]
    fn skipped_planes_preserve_distance_and_range() {
        let mut world = RapierPhysicsWorld::new();
        for x in [1., 2., 3.] {
            world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.0002, 1., 1.))
                .at(Vec3::new(x, 0., 0.))).unwrap();
        }
        world.step(1. / 60.);
        let q = world.query_pipeline(QueryFilter::default().groups(GAMEPLAY_GROUPS));
        let cast = |range| {
            let mut n = 0;
            cast_ray_skipping(None, &q, Vector::ZERO, Vector::X, range, |_, _| {
                n += 1;
                n == 3
            })
        };
        assert!(cast(2.99).is_none());
        let (_, hit) = cast(3.).unwrap();
        assert!((hit.time_of_impact - 2.9998).abs() < 1e-5, "{hit:?}");
    }
}
