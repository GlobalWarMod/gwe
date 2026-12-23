//! Rapier 3D backend for the [`gwe_physics`] contract (spike S4).
//!
//! Implements [`PhysicsWorld`] on top of `rapier3d` 0.36 (glam-based math, BVH broad-phase):
//!
//! * rigid bodies (`RigidBodySet`) with capsule / box / sphere / triangle-mesh colliders;
//! * `KinematicCharacterController` for NPCs (mountains of the contract are mapped 1:1);
//! * scene queries through `BroadPhaseBvh::as_query_pipeline` (ray casts, sphere overlaps);
//! * joints ([`JointDesc`]) for ragdolls — an extension on top of the contract, since the
//!   contract does not (yet) expose constraints.
//!
//! Coordinates: every [`PhysicsWorld`] method takes/returns [`gwe_physics`] value types;
//! the adapter converts to/from rapier's glam-based `Vector`/`Rotation`/`Pose`.
//!
//! Threading: enable the default `parallel` feature to let Rapier use rayon for its
//! island solver and broad-phase.

use std::collections::HashMap;

use gwe_physics::{
    BodyDesc, BodyId, BodyKind, Capabilities, CharacterControllerDesc, CharacterId, ColliderShape,
    MoveCollision, MoveResult, PhysicsError, PhysicsWorld, Quat, RaycastResult, Transform, Vec3,
    Velocity, WorldStats,
};
use rapier3d::control::{CharacterAutostep, CharacterLength, KinematicCharacterController};
use rapier3d::parry::query::Ray;
use rapier3d::prelude::{
    Ball, BroadPhaseBvh, CCDSolver, Capsule, ColliderBuilder, ColliderHandle, ColliderSet,
    ImpulseJointSet, IntegrationParameters, IslandManager, MultibodyJointSet, NarrowPhase, Pose,
    PhysicsPipeline, QueryFilter, RigidBodyBuilder, RigidBodyHandle, RigidBodySet, Rotation,
    SoftBodySet, SphericalJointBuilder, FixedJointBuilder, RevoluteJointBuilder, Vector,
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
fn to_rot(q: Quat) -> Rotation {
    Rotation::from_xyzw(q.x, q.y, q.z, q.w)
}

#[inline]
fn from_rot(q: Rotation) -> Quat {
    Quat::new(q.x, q.y, q.z, q.w)
}

#[inline]
fn to_pose(t: Transform) -> Pose {
    Pose::from_parts(to_vec(t.position), to_rot(t.rotation).normalize())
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

    characters: HashMap<CharacterId, CharacterEntry>,
    collider_character: HashMap<ColliderHandle, CharacterId>,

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
            characters: HashMap::new(),
            collider_character: HashMap::new(),
            next_body_id: 0,
            next_character_id: 0,
            next_joint_id: 0,
            steps: 0,
        }
    }

    /// Adds a constraint between two bodies (ragdoll / hinge). Backend extension.
    pub fn add_joint(&mut self, desc: &JointDesc) -> Result<JointId, PhysicsError> {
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
                let axis = to_vec(axis).normalize_or_zero();
                if axis == Vector::ZERO {
                    return Err(PhysicsError::InvalidArgument("revolute axis must be non-zero"));
                }
                let mut builder = RevoluteJointBuilder::new(axis)
                    .local_anchor1(to_vec(anchor1))
                    .local_anchor2(to_vec(anchor2))
                    .contacts_enabled(false);
                if let Some([lo, hi]) = limits {
                    if !lo.is_finite() || !hi.is_finite() || lo > hi {
                        return Err(PhysicsError::InvalidArgument("revolute limits must be finite and lo <= hi"));
                    }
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
    fn query_pipeline<'a>(&'a self, filter: QueryFilter<'a>) -> rapier3d::prelude::QueryPipeline<'a> {
        self.broad_phase.as_query_pipeline(
            self.narrow_phase.query_dispatcher(),
            &self.bodies,
            &self.colliders,
            filter,
        )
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
            .remove(&id)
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
        rb = rb.pose(to_pose(Transform::new(desc.position, desc.rotation)));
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
        if !transform.is_finite() {
            return Err(PhysicsError::InvalidArgument("transform must be finite"));
        }
        let entry = *self
            .bodies_by_id
            .get(&id)
            .ok_or(PhysicsError::InvalidBody(id))?;
        let rb = self
            .bodies
            .get_mut(entry.handle)
            .ok_or(PhysicsError::InvalidBody(id))?;
        rb.set_position(to_pose(transform), true);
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
        if !transform.is_finite() {
            return Err(PhysicsError::InvalidArgument("transform must be finite"));
        }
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
                rb.set_next_kinematic_translation(to_vec(transform.position));
                rb.set_next_kinematic_rotation(to_rot(transform.rotation).normalize());
            }
            BodyKind::Dynamic | BodyKind::Static => {
                rb.set_position(to_pose(transform), true);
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
        self.characters.insert(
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
        self.characters.get(&id).map(|c| from_vec(c.position))
    }

    fn character_grounded(&self, id: CharacterId) -> Option<bool> {
        self.characters.get(&id).map(|c| c.grounded)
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
            .get_mut(&id)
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
        // Temporarily take the entry out so the query pipeline can borrow the sets immutably.
        let mut ch = self
            .characters
            .remove(&id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;

        let up = ch.up;
        let g_up = self.gravity.dot(up) * ch.desc.gravity_scale;
        let desired = to_vec(desired_velocity);
        let v_up_req = desired.dot(up);
        let v_horiz = desired - up * v_up_req;

        // Vertical velocity state machine:
        // * grounded and not requesting upward speed -> reset accumulated fall speed;
        // * caller-provided upward speed (jump pad, launch) raises vertical velocity;
        // * gravity is always integrated along `up`.
        let mut grounded = ch.grounded;
        if grounded && ch.vertical_velocity <= 0.0 && v_up_req <= 0.0 {
            ch.vertical_velocity = 0.0;
        }
        if v_up_req > 0.0 {
            if ch.vertical_velocity < v_up_req {
                ch.vertical_velocity = v_up_req;
            }
            grounded = false;
        }
        // Small downward probe when standing so snapping/slopes keep ground contact.
        let stick = if grounded && ch.vertical_velocity <= 0.0 {
            (g_up * dt).min(0.0).max(-0.25)
        } else {
            0.0
        };
        let mut v_vert = ch.vertical_velocity + g_up * dt;
        if grounded && v_vert < stick {
            // Standing: do not accumulate fall speed, apply a small downward probe instead.
            v_vert = stick;
        }
        ch.vertical_velocity = v_vert;

        let velocity = v_horiz + up * v_vert;
        let desired_translation = velocity * dt;
        let character_pose = Pose::from_translation(ch.position);

        let mut collisions: Vec<MoveCollision> = Vec::new();
        let movement = {
            let filter = QueryFilter::default().exclude_rigid_body(ch.body);
            let queries = self.query_pipeline(filter);
            let collider_body = &self.collider_body;
            let collider_character = &self.collider_character;
            ch.controller.move_shape(
                dt,
                &queries,
                &ch.shape,
                &character_pose,
                desired_translation,
                |collision| {
                    // `normal1` comes out of Rapier's composite shape cast in world space and
                    // points from the obstacle back toward the character — which is exactly the
                    // contract's obstacle surface normal.
                    let obstacle_normal = character_pose.rotation * collision.hit.normal1;
                    collisions.push(MoveCollision {
                        body: collider_body.get(&collision.handle).copied(),
                        character: collider_character.get(&collision.handle).copied(),
                        toi: collision.hit.time_of_impact,
                        normal: from_vec(obstacle_normal).normalize_or_zero(),
                        translation_remaining: from_vec(collision.translation_remaining),
                    });
                },
            )
        };

        ch.position += movement.translation;
        ch.velocity = velocity;
        ch.grounded = movement.grounded;
        ch.sliding = movement.is_sliding_down_slope;
        if movement.grounded && ch.vertical_velocity < 0.0 {
            ch.vertical_velocity = 0.0;
        }

        // Advance the kinematic query body so later queries/rays see the new pose.
        if let Some(rb) = self.bodies.get_mut(ch.body) {
            rb.set_next_kinematic_translation(ch.position);
        }
        let result = MoveResult {
            translation: from_vec(movement.translation),
            velocity: from_vec(movement.translation) / dt,
            grounded: movement.grounded,
            sliding_down_slope: movement.is_sliding_down_slope,
            collisions,
        };
        self.characters.insert(id, ch);
        Ok(result)
    }

    fn jump_character(&mut self, id: CharacterId) -> Result<bool, PhysicsError> {
        let ch = self
            .characters
            .get_mut(&id)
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
            if let Some(ch) = self.characters.get(&char_id) {
                filter = filter.exclude_rigid_body(ch.body);
            }
        }
        self.cast_ray_with_filter(origin, direction, max_distance, filter)
    }

    fn overlap_sphere(&self, center: Vec3, radius: f32) -> Vec<BodyId> {
        if !center.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return Vec::new();
        }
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
            characters: self.characters.len() as u32,
            steps: self.steps,
        }
    }
}
