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
//!   `phys/raycast` (one per ray cast) and `phys/overlap`.
//!
//! Coordinates: every [`PhysicsWorld`] method takes/returns [`gwe_physics`] value types;
//! the adapter converts to/from rapier's glam-based `Vector`/`Rotation`/`Pose`.
//!
//! Threading: enable the default `parallel` feature to let Rapier use rayon for its
//! island solver and broad-phase. Independently of that feature, `parallel` also enables
//! rayon for [`PhysicsWorld::move_characters_batch`] — a batch resolves the same way with
//! any number of threads (each character only reads the world and mutates its own state).

use std::collections::HashMap;

use gwe_physics::{
    BodyDesc, BodyId, BodyKind, Capabilities, CharacterControllerDesc, CharacterId,
    CharacterMoveOutcome, CharacterMoveRequest, CharacterState, ColliderShape, ControllerMode,
    MoveCollision, MoveResult, PhysicsError, PhysicsWorld, Quat, RaycastResult, Transform, Vec3,
    Velocity, WorldStats, BATCH_MAX_COLLISIONS,
};
use rapier3d::control::{CharacterAutostep, CharacterLength, KinematicCharacterController};
use rapier3d::parry::query::{QueryDispatcher, Ray};
use rapier3d::prelude::{
    Ball, BroadPhaseBvh, CCDSolver, Capsule, Collider, ColliderBuilder, ColliderHandle,
    ColliderSet, FixedJointBuilder, ImpulseJointSet, IntegrationParameters, IslandManager,
    MultibodyJointSet, NarrowPhase, PhysicsPipeline, Pose, QueryFilter, QueryPipeline,
    RevoluteJointBuilder, RigidBodyBuilder, RigidBodyHandle, RigidBodySet, Rotation, SoftBodySet,
    SphericalJointBuilder, Vector,
};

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
        }
    }

    /// Writes the resolved move back into the entry.
    fn apply(&mut self, computed: &MoveComputation) {
        self.position = computed.position;
        self.velocity = computed.velocity;
        self.vertical_velocity = computed.vertical_velocity;
        self.grounded = computed.grounded;
        self.sliding = computed.sliding_down_slope;
    }
}

/// Per-character mutable movement state (everything a move reads and writes).
#[derive(Debug, Clone, Copy)]
struct CharMoveState {
    position: Vector,
    vertical_velocity: f32,
    grounded: bool,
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
    log: CollisionLog,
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

/// Read-only view of the world used to resolve character moves. All members are shared
/// references into `Sync` data, so a `MoveCtx` can be sent to rayon workers; every worker
/// builds its own [`QueryPipeline`] (four references, no allocation) per character.
struct MoveCtx<'a> {
    broad_phase: &'a BroadPhaseBvh,
    dispatcher: &'a dyn QueryDispatcher,
    bodies: &'a RigidBodySet,
    colliders: &'a ColliderSet,
    collider_body: &'a HashMap<ColliderHandle, BodyId>,
    collider_character: &'a HashMap<ColliderHandle, CharacterId>,
    gravity: Vector,
}

/// Height offset of the extra ground-probe rays used when the centre ray misses (keeps the
/// ground detection from flickering on triangle edges / mesh seams).
const GROUND_FALLBACK_OFFSET: f32 = 0.2;

/// How far beyond the requested movement distance the horizontal ray fan reaches, as a
/// multiple of `radius + offset` (see `MoveCtx::horizontal_limit`).
const FAN_REACH_FACTOR: f32 = 4.0;

impl MoveCtx<'_> {
    /// Builds a query pipeline that ignores the character's own kinematic body.
    fn pipeline(&self, exclude: RigidBodyHandle) -> QueryPipeline<'_> {
        self.broad_phase.as_query_pipeline(
            self.dispatcher,
            self.bodies,
            self.colliders,
            QueryFilter::default().exclude_rigid_body(exclude),
        )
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
        self.broad_phase.as_query_pipeline(
            self.dispatcher,
            self.bodies,
            self.colliders,
            QueryFilter::default()
                .exclude_rigid_body(exclude)
                .predicate(predicate),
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
                    log,
                }
            }
            ControllerMode::Fast => {
                let queries = self.pipeline(setup.body);
                // Ground probes must ignore every character capsule: in a dense crowd an
                // overlapping neighbour used to hide the floor below the probe rays and the
                // capsule lost support (falling through the terrain).
                let no_characters = |handle: ColliderHandle, _: &Collider| {
                    !self.collider_character.contains_key(&handle)
                };
                let ground_queries = self.filtered_pipeline(setup.body, &no_characters);
                let solved =
                    self.fast_move(setup, &queries, &ground_queries, state, velocity, dt, &mut log);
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
                    log,
                }
            }
        }
    }

    /// Ray-based [`ControllerMode::Fast`] move.
    ///
    /// Costs at most `max_slide_iterations * 3` horizontal rays plus one ground probe ray
    /// per character (and three more rays when a step-up is attempted), against dozens of
    /// capsule shape casts for [`ControllerMode::Full`].
    fn fast_move(
        &self,
        setup: &CharSetup<'_>,
        queries: &QueryPipeline<'_>,
        ground_queries: &QueryPipeline<'_>,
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
        let mut sliding = false;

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
            let fan = self.horizontal_limit(queries, pos, up, dir, dist, hh, r, o, cos_climb);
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
            // Blocked: try to walk up a low ledge instead of sliding along it.
            if step_h > 0.0 && desc.slide {
                let need = dist - fan.travel;
                if let Some(stepped) = self.try_step_up(
                    queries,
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
                ) {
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
        let mut grounded = false;
        // Vertical room left before the surface below is touched (None: nothing in range).
        let mut floor_limit: Option<f32> = None;
        if let Some((h, normal, _handle, from_fallback)) =
            self.ground_probe(ground_queries, pos, up, look)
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
                        pos += up * shift;
                        translation += up * shift;
                        grounded = true;
                        sliding = !walkable;
                    }
                }
            }
        }
        if !grounded {
            let mut dy_apply = dy;
            if dy_apply < 0.0 {
                // Never fall through the surface found by the ground probe.
                if let Some(limit) = floor_limit {
                    dy_apply = dy_apply.max(-limit);
                }
            } else if dy_apply > 0.0 {
                // Ceiling check when moving up: the ray starts at the top sphere centre.
                let ray = Ray::new(pos + up * hh, up);
                if let Some((_, inter)) =
                    queries.cast_ray_and_get_normal(&ray, dy_apply + r + o, true)
                {
                    dy_apply = dy_apply.min((inter.time_of_impact - r - o).max(0.0));
                }
            }
            let shift = up * dy_apply;
            pos += shift;
            translation += shift;
        }

        FastMove {
            position: pos,
            translation,
            grounded,
            sliding_down_slope: sliding,
        }
    }

    /// Casts the horizontal ray fan along `dir` and returns the largest travel distance
    /// that keeps the capsule clear of the geometry.
    ///
    /// The fan samples the capsule's core segment (bottom sphere centre, middle, top sphere
    /// centre). Each ray hit is interpreted as a supporting plane: the capsule may travel
    /// until the sphere that cast the ray is `radius + offset` away from that plane, which
    /// keeps the limit geometrically exact for walls, corners and overhangs at any
    /// incidence angle. Hits on walkable floors (normal within `max_slope_climb_angle` of
    /// `up`) are ignored here — the ground probe handles climbing and snapping.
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
        for y in [-hh, 0.0, hh] {
            let ray = Ray::new(pos + up * y, dir);
            let Some((handle, inter)) = queries.cast_ray_and_get_normal(&ray, max_toi, true) else {
                continue;
            };
            let n = inter.normal;
            // Walkable floors are climbed by the vertical pass, not blocked horizontally.
            if n.dot(up) >= cos_climb {
                continue;
            }
            let n_dot_dir = n.dot(dir);
            // Parallel or receding surface: no constraint on this movement.
            if n_dot_dir > -1.0e-3 {
                continue;
            }
            // Travel limit: the sphere that cast the ray must stay `radius + offset` away
            // from the hit plane.
            let travel = inter.time_of_impact + (r + o) / n_dot_dir;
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
    /// Character capsules are ignored: in a crowd a neighbouring capsule directly below the
    /// probe must not be mistaken for ground. The returned flag tells the caller whether the
    /// hit came from a fallback ray (such a hit may only lift the capsule by a fraction of a
    /// step).
    fn ground_probe(
        &self,
        queries: &QueryPipeline<'_>,
        pos: Vector,
        up: Vector,
        look: f32,
    ) -> Option<(f32, Vector, ColliderHandle, bool)> {
        let ray = Ray::new(pos, -up);
        if let Some((handle, inter)) = queries.cast_ray_and_get_normal(&ray, look, true) {
            if !self.collider_character.contains_key(&handle) {
                return Some((inter.time_of_impact, inter.normal, handle, false));
            }
        }
        let side = lateral_axis(up) * GROUND_FALLBACK_OFFSET;
        let side2 = up.cross(side);
        let mut best: Option<(f32, Vector, ColliderHandle, bool)> = None;
        for origin in [pos + side, pos - side, pos + side2, pos - side2] {
            let ray = Ray::new(origin, -up);
            let Some((handle, inter)) = queries.cast_ray_and_get_normal(&ray, look, true) else {
                continue;
            };
            // Only upward-facing surfaces of the static/dynamic world can hold the capsule.
            if inter.normal.dot(up) <= 0.1 || self.collider_character.contains_key(&handle) {
                continue;
            }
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
    /// room, the way is still blocked at the raised height, or the ground in front is not
    /// within one step.
    ///
    /// `reach` is `need` (the movement left over after the blocked fan) plus at least
    /// `min_step_width` (or the capsule radius): the landing probe has to get past the edge
    /// of the ledge, otherwise it would look at the ground in front of the obstacle. Like
    /// Rapier's own autostep, a successful step therefore advances the character by `reach`.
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
    ) -> Option<Vector> {
        if need <= 1.0e-4 {
            return None;
        }
        let reach = need + min_step_width.max(r);
        // 1) Head room: the top sphere centre must be able to rise by `step_h`.
        let head_ray = Ray::new(pos + up * hh, up);
        if queries
            .cast_ray_and_get_normal(&head_ray, step_h + r + 0.01, true)
            .is_some()
        {
            return None;
        }
        // 2) Forward clearance at the raised height (sampled at the foot sphere centre).
        let raised = pos + up * step_h;
        let foot = raised - up * hh;
        let forward = Ray::new(foot, dir);
        if let Some((_, inter)) =
            queries.cast_ray_and_get_normal(&forward, reach + (r + o) * FAN_REACH_FACTOR + 0.01, true)
        {
            // Walkable floors do not block the raised move either.
            if inter.normal.dot(up) < cos_climb {
                let n_dot_dir = inter.normal.dot(dir);
                if n_dot_dir < -1.0e-3 {
                    let travel = inter.time_of_impact + (r + o) / n_dot_dir;
                    if travel < reach - 1.0e-4 {
                        return None;
                    }
                }
            }
        }
        // 3) Landing surface below the raised destination.
        let down = Ray::new(foot + dir * reach, -up);
        let (drop, normal) = queries
            .cast_ray_and_get_normal(&down, step_h + r + 0.02, true)
            .map(|(_, inter)| (inter.time_of_impact, inter.normal))?;
        let cos_g = normal.dot(up);
        if cos_g < cos_climb {
            return None;
        }
        let rest = r / cos_g.max(0.2);
        if drop > step_h + rest + 1.0e-3 {
            return None;
        }
        let lift = (drop - rest).clamp(0.0, step_h);
        Some(raised + dir * reach - up * lift)
    }
}

/// Resolved [`ControllerMode::Fast`] move.
struct FastMove {
    position: Vector,
    translation: Vector,
    grounded: bool,
    sliding_down_slope: bool,
}

/// Horizontal unit vector perpendicular to `up` (deterministic, any direction is fine).
fn lateral_axis(up: Vector) -> Vector {
    let helper = if up.x.abs() < 0.9 { Vector::X } else { Vector::Y };
    let side = up.cross(helper);
    side.try_normalize().unwrap_or(Vector::X)
}

/// Rigid-body physics world backed by Rapier 3D.
pub struct RapierPhysicsWorld {
    gravity: Vector,
    integration_parameters: IntegrationParameters,
    pipeline: PhysicsPipeline,
    islands: IslandManager,
    broad_phase: BroadPhaseBvh,
    narrow_phase: NarrowPhase,
    bodies: RigidBodySet,
    colliders: ColliderSet,
    impulse_joints: ImpulseJointSet,
    multibody_joints: MultibodyJointSet,
    soft_bodies: SoftBodySet,
    ccd_solver: CCDSolver,

    bodies_by_id: HashMap<BodyId, BodyEntry>,
    body_id_by_handle: HashMap<RigidBodyHandle, BodyId>,
    collider_body: HashMap<ColliderHandle, BodyId>,
    joints: HashMap<JointId, rapier3d::prelude::ImpulseJointHandle>,

    /// Dense character slots indexed by `CharacterId::0` (`next_character_id` is
    /// monotonic, so the table only grows; removed characters leave `None`).
    characters: Vec<Option<CharacterEntry>>,
    collider_character: HashMap<ColliderHandle, CharacterId>,
    /// Reusable batch scratch: per-request resolved move, rewritten for `[..n]` on every call.
    batch_computed: Vec<Option<MoveComputation>>,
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
            islands: IslandManager::new(),
            broad_phase: BroadPhaseBvh::new(),
            narrow_phase: NarrowPhase::new(),
            bodies: RigidBodySet::new(),
            colliders: ColliderSet::new(),
            impulse_joints: ImpulseJointSet::new(),
            multibody_joints: MultibodyJointSet::new(),
            soft_bodies: SoftBodySet::new(),
            ccd_solver: CCDSolver::new(),
            bodies_by_id: HashMap::new(),
            body_id_by_handle: HashMap::new(),
            collider_body: HashMap::new(),
            joints: HashMap::new(),
            characters: Vec::new(),
            collider_character: HashMap::new(),
            batch_computed: Vec::new(),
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
        self.next_joint_id += 1;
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

    /// Number of live constraints.
    pub fn joint_count(&self) -> usize {
        self.impulse_joints.len()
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

    /// Read-only context for resolving character moves (usable from rayon workers).
    fn move_ctx(&self) -> MoveCtx<'_> {
        MoveCtx {
            broad_phase: &self.broad_phase,
            dispatcher: self.narrow_phase.query_dispatcher(),
            bodies: &self.bodies,
            colliders: &self.colliders,
            collider_body: &self.collider_body,
            collider_character: &self.collider_character,
            gravity: self.gravity,
        }
    }

    fn cast_ray_with_filter(
        &self,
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
        let queries = self.query_pipeline(filter);
        match queries.cast_ray_and_get_normal(&ray, max_distance, true) {
            Some((handle, hit)) => {
                let distance = hit.time_of_impact;
                RaycastResult {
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

    /// Removes a body entry and its Rapier objects; shared by `remove_body` and `remove_character`.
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
/// Measured on this repo's benchmark (5 000 / 10 000 characters on flat ground, release
/// build, 8 rayon threads, min of 5, machine shared with other builds):
///
/// * step 2 costs ~54 ns per character of which `entry.apply` is ~19 ns, the kinematic body
///   write ~20 ns and the outcome copy ~35 ns — the last two are memory bound;
/// * the parallel pass speeds up only the first part: 0.19 ms → 0.05 ms at 10 000, but the
///   entries it writes then sit in other cores' caches, so the sequential body pass that
///   has to follow (`RigidBodySet` is not splittable) gets slower;
/// * net effect at 10 000 characters: 0.82 ms → 0.74–0.77 ms (≈ 7–10 %, within the
///   run-to-run noise); at 5 000 characters the parallel tail is *slower*
///   (0.39 ms → 0.48 ms). The threshold therefore sits between the two measured sizes:
///   8 192 keeps the 5 000-agent world sim on the sequential path and only splits the
///   largest batches.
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
    /// Parallel apply tail (step 2) of [`PhysicsWorld::move_characters_batch`], used for
    /// batches of at least [`BATCH_APPLY_PARALLEL_THRESHOLD`] characters on a multi-threaded
    /// rayon pool. Requires the epoch stamps of step 0, hence two or more requests.
    fn apply_moves_parallel(
        &mut self,
        requests: &[CharacterMoveRequest],
        dt: f32,
    ) -> Vec<CharacterMoveOutcome> {
        use rayon::prelude::*;
        let n = requests.len();
        debug_assert!(n > 1, "the parallel apply needs the epoch stamps of step 0");
        let Self {
            characters,
            batch_computed,
            batch_seen,
            batch_pos,
            batch_epoch,
            bodies,
            ..
        } = self;
        let (epoch, moves) = (*batch_epoch, &batch_computed[..n]);
        let (seen, pos) = (&batch_seen[..], &batch_pos[..]);
        // 2a) Entry updates over disjoint chunks of the slot table: a slot belongs to this
        // batch iff its epoch stamp matches, and `pos` maps it to its request. A stamped
        // slot without a live entry (a removed character) has no computed move and is
        // reported as failed in 2b.
        characters
            .par_iter_mut()
            .enumerate()
            .for_each(|(idx, slot)| {
                if seen.get(idx) != Some(&epoch) {
                    return;
                }
                let (Some(entry), Some(move_computed)) =
                    (slot.as_mut(), moves[pos[idx] as usize].as_ref())
                else {
                    return;
                };
                entry.apply(move_computed);
            });
        // 2b) Kinematic bodies and outcomes, in request order and in one pass: the body pass
        // has to stay sequential (`RigidBodySet` is not splittable), and building the
        // outcome vector in the same loop keeps `moves` and `outcomes` to one sequential
        // stream each.
        let mut outcomes = Vec::with_capacity(n);
        for (i, req) in requests.iter().enumerate() {
            let Some(entry) = characters
                .get(req.character.0 as usize)
                .and_then(|slot| slot.as_ref())
            else {
                outcomes.push(CharacterMoveOutcome::failed(
                    req.character,
                    Vec3::ZERO,
                    PhysicsError::InvalidCharacter(req.character),
                ));
                continue;
            };
            if let Some(rb) = bodies.get_mut(entry.body) {
                rb.set_next_kinematic_translation(entry.position);
            }
            let move_computed = moves[i]
                .as_ref()
                .expect("entry present implies a computed move");
            outcomes.push(applied_outcome(req, move_computed, dt));
        }
        outcomes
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
        desc.validate()?;
        // Validate the pose (including quaternion length) before building anything or
        // touching the world sets.
        let pose = checked_pose(Transform::new(desc.position, desc.rotation))?;
        // Build the collider first: trimesh conversion may fail before any state is mutated.
        let collider_builder = build_collider(desc)?;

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
        self.body_id_by_handle.insert(handle, id);
        self.collider_body.insert(collider, id);
        Ok(id)
    }

    fn remove_body(&mut self, id: BodyId) -> Result<(), PhysicsError> {
        let entry = self.bodies_by_id.remove(&id).ok_or(PhysicsError::InvalidBody(id))?;
        self.body_id_by_handle.remove(&entry.handle);
        self.collider_body.remove(&entry.collider);
        // Also drops attached colliders and joints.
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
        self.bodies_by_id.get(&id).map(|e| e.kind)
    }

    fn body_transform(&self, id: BodyId) -> Option<Transform> {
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
        self.gravity = to_vec(gravity);
        Ok(())
    }

    fn step(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let _zone = gwe_profiler::zone!("phys/step");
        self.integration_parameters.dt = dt;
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
        let rb = RigidBodyBuilder::kinematic_position_based()
            .pose(Pose::from_translation(position));
        let body = self.bodies.insert(rb);
        let collider = self.colliders.insert_with_parent(
            ColliderBuilder::capsule_y(desc.half_height, desc.radius).friction(0.0),
            body,
            &mut self.bodies,
        );

        let id = CharacterId(self.next_character_id);
        self.next_character_id += 1;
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
            },
        );
        self.collider_character.insert(collider, id);
        Ok(id)
    }

    fn remove_character(&mut self, id: CharacterId) -> Result<(), PhysicsError> {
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
        let body_handle = ch.body;
        if let Some(rb) = self.bodies.get_mut(body_handle) {
            // `set_position` updates both the current and the next kinematic pose,
            // so the following `step` keeps the query body exactly here.
            rb.set_position(Pose::from_translation(ch.position), true);
        }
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
        let body_handle = ch.body;
        if let Some(rb) = self.bodies.get_mut(body_handle) {
            rb.set_position(Pose::from_translation(ch.position), true);
        }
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
        ch.apply(&computed);
        // Advance the kinematic query body so later queries/rays see the new pose.
        if let Some(rb) = self.bodies.get_mut(ch.body) {
            rb.set_next_kinematic_translation(ch.position);
        }
        let result = MoveResult {
            translation: from_vec(computed.translation),
            velocity: from_vec(computed.translation) / dt,
            grounded: computed.grounded,
            sliding_down_slope: computed.sliding_down_slope,
            collisions: computed.log.full.unwrap_or_default(),
        };
        self.characters[id.0 as usize] = Some(ch);
        Ok(result)
    }

    fn move_characters_batch(
        &mut self,
        requests: &[CharacterMoveRequest],
        dt: f32,
    ) -> Result<Vec<CharacterMoveOutcome>, PhysicsError> {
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
        if n > 1 {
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

        // 1) Resolve every move against the read-only world (parallel when enabled). The
        // character entries stay in their dense slots and the resolved moves land in a
        // reusable scratch buffer: no detach/re-attach hashing and no per-tick allocation
        // once the buffers are warm.
        if self.batch_computed.len() < n {
            self.batch_computed.resize_with(n, || None);
        }
        {
            let ctx = MoveCtx {
                broad_phase: &self.broad_phase,
                dispatcher: self.narrow_phase.query_dispatcher(),
                bodies: &self.bodies,
                colliders: &self.colliders,
                collider_body: &self.collider_body,
                collider_character: &self.collider_character,
                gravity: self.gravity,
            };
            let characters = &self.characters;
            let computed = &mut self.batch_computed[..n];
            let compute = |slot: &mut Option<MoveComputation>, req: &CharacterMoveRequest| {
                *slot = characters
                    .get(req.character.0 as usize)
                    .and_then(|entry| entry.as_ref())
                    .map(|entry| {
                        ctx.compute_move(
                            &entry.setup(),
                            entry.state(),
                            to_vec(req.desired_velocity),
                            dt,
                            false,
                        )
                    });
            };
            #[cfg(feature = "parallel")]
            {
                use rayon::prelude::*;
                computed
                    .par_iter_mut()
                    .zip(requests.par_iter())
                    .for_each(|(slot, req)| compute(slot, req));
            }
            #[cfg(not(feature = "parallel"))]
            {
                computed
                    .iter_mut()
                    .zip(requests.iter())
                    .for_each(|(slot, req)| compute(slot, req));
            }
        }

        // 2) Apply the resolved moves: update each character entry in place and advance its
        // kinematic query body. A character appears at most once in a batch (checked above),
        // so every request owns its slot: `characters`, `batch_computed` and `bodies` are
        // borrowed as disjoint fields, which lets `apply` write into the entry directly
        // instead of detaching it and copying it back. `outcomes` keeps the request order
        // in both paths.
        #[cfg(feature = "parallel")]
        if n >= BATCH_APPLY_PARALLEL_THRESHOLD && rayon::current_num_threads() > 1 {
            return Ok(self.apply_moves_parallel(requests, dt));
        }

        // Sequential path: small batches, or builds without the `parallel` feature.
        let Self {
            characters,
            batch_computed,
            bodies,
            ..
        } = self;
        let mut outcomes = Vec::with_capacity(n);
        for (i, req) in requests.iter().enumerate() {
            let idx = req.character.0 as usize;
            let Some(entry) = characters.get_mut(idx).and_then(|slot| slot.as_mut()) else {
                outcomes.push(CharacterMoveOutcome::failed(
                    req.character,
                    Vec3::ZERO,
                    PhysicsError::InvalidCharacter(req.character),
                ));
                continue;
            };
            let computed = batch_computed[i]
                .as_ref()
                .expect("entry present implies a computed move");
            entry.apply(computed);
            if let Some(rb) = bodies.get_mut(entry.body) {
                rb.set_next_kinematic_translation(entry.position);
            }
            outcomes.push(applied_outcome(req, computed, dt));
        }
        Ok(outcomes)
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
        self.cast_ray_with_filter(origin, direction, max_distance, QueryFilter::default())
    }

    fn cast_ray_excluding(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        exclude_body: Option<BodyId>,
        exclude_character: Option<CharacterId>,
    ) -> RaycastResult {
        let mut filter = QueryFilter::default();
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
        self.cast_ray_with_filter(origin, direction, max_distance, filter)
    }

    fn cast_ray_world(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult {
        let characters = &self.collider_character;
        let skip_characters =
            |handle: ColliderHandle, _: &Collider| !characters.contains_key(&handle);
        self.cast_ray_with_filter(
            origin,
            direction,
            max_distance,
            QueryFilter::default().predicate(&skip_characters),
        )
    }

    fn overlap_sphere(&self, center: Vec3, radius: f32) -> Vec<BodyId> {
        if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return Vec::new();
        }
        let _zone = gwe_profiler::zone!("phys/overlap");
        let shape = Ball::new(radius);
        let pos = Pose::from_translation(to_vec(center));
        let queries = self.query_pipeline(QueryFilter::default());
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
