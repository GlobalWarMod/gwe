//! Jolt Physics backend for the [`gwe_physics`] contract (spike S4).
//!
//! Built on `oxijolt` 2.0.1 (safe Rust API over JoltC, Jolt 5.7.0, MIT). The native
//! JoltC library comes from oxijolt-sys' `prebuilt` feature (verified: the build script
//! downloaded `oxijolt-sys-2.0.1-x86_64-pc-windows-msvc-default` with `Jolt.lib`; no
//! CMake/MSVC invocation was needed on this machine).
//!
//! # What is implemented in this spike (subset of the contract)
//!
//! * rigid bodies — static / kinematic / dynamic with capsule, box, sphere and
//!   triangle-mesh colliders (`BodySettings`, `Shape`);
//! * body queries and mutation — transform, velocity, impulse, gravity, add/remove;
//! * [`PhysicsWorld::step`] through Jolt's physics system (with a worker thread pool);
//! * [`PhysicsWorld::cast_ray`] / [`PhysicsWorld::cast_ray_excluding`] through Jolt's
//!   narrow-phase query.
//!
//! # What is NOT wired yet (reported as [`PhysicsError::Unsupported`])
//!
//! * character controller — Jolt's `CharacterVirtual` needs its own settings, filters,
//!   contact listener and update loop; only stubs are in place;
//! * constraints / ragdolls — `create_constraint` exists in oxijolt but the contract
//!   does not expose joints yet (the Rapier adapter has a backend extension for them);
//! * [`PhysicsWorld::overlap_sphere`] returns an empty list (use `cast_shape` in a
//!   follow-up);
//! * `lock_rotations` / `lock_translations` on [`BodyDesc`] (needs `AllowedDofs` mapping).
//!
//! Unsupported operations return [`PhysicsError::Unsupported`] instead of panicking.

use std::collections::HashMap;

use gwe_physics::{
    BodyDesc, BodyId, BodyKind, Capabilities, CharacterControllerDesc, CharacterId,
    CharacterState, ColliderShape, MoveResult, PhysicsError, PhysicsWorld, Quat, RaycastResult,
    Transform, Vec3, Velocity, WorldStats,
};
use oxijolt::{
    Activation, BodyId as JoltBodyId, BodySettings, MotionQuality, PhysicsWorld as JoltWorld,
    QueryFilter, RayCast, Real, Shape, WorldSettings,
};

// --- Type conversions between the contract types and oxijolt's plain value types. --------

#[inline]
fn to_rvec(v: Vec3) -> oxijolt::RVec3 {
    oxijolt::RVec3::new(v.x as Real, v.y as Real, v.z as Real)
}

#[inline]
fn from_rvec(v: oxijolt::RVec3) -> Vec3 {
    Vec3::new(v.x as f32, v.y as f32, v.z as f32)
}

#[inline]
fn to_jvec(v: Vec3) -> oxijolt::Vec3 {
    oxijolt::Vec3::new(v.x, v.y, v.z)
}

#[inline]
fn from_jvec(v: oxijolt::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
fn to_quat(q: Quat) -> oxijolt::Quat {
    let q = q.normalize();
    oxijolt::Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

#[inline]
fn from_quat(q: oxijolt::Quat) -> Quat {
    Quat::new(q.x, q.y, q.z, q.w)
}

/// Builds a Jolt shape from a contract collider shape.
fn build_shape(shape: &ColliderShape, kind: BodyKind) -> Result<Shape, PhysicsError> {
    match shape {
        ColliderShape::Capsule { half_height, radius } => {
            Shape::new_capsule(*half_height, *radius)
                .map_err(|_| PhysicsError::InvalidShape("capsule rejected by Jolt"))
        }
        ColliderShape::Box { half_extents } => Shape::new_box(to_jvec(*half_extents))
            .map_err(|_| PhysicsError::InvalidShape("box rejected by Jolt")),
        ColliderShape::Sphere { radius } => Shape::new_sphere(*radius)
            .map_err(|_| PhysicsError::InvalidShape("sphere rejected by Jolt")),
        ColliderShape::Trimesh { vertices, indices } => {
            if kind != BodyKind::Static {
                return Err(PhysicsError::InvalidArgument(
                    "Jolt only supports triangle-mesh shapes on static bodies",
                ));
            }
            let verts: Vec<oxijolt::Vec3> = vertices.iter().map(|v| to_jvec(*v)).collect();
            let (mesh, _dropped) = Shape::new_mesh(&verts, indices)
                .map_err(|_| PhysicsError::InvalidShape("trimesh rejected by Jolt"))?;
            Ok(mesh)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BodyEntry {
    jolt: JoltBodyId,
    kind: BodyKind,
}

/// Jolt-backed physics world (spike subset, see crate docs).
pub struct JoltPhysicsWorld {
    world: JoltWorld,
    bodies: HashMap<BodyId, BodyEntry>,
    body_by_jolt_raw: HashMap<u32, BodyId>,
    next_body_id: u32,
    gravity: Vec3,
    steps: u64,
    worker_threads: u32,
}

impl Default for JoltPhysicsWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl JoltPhysicsWorld {
    /// Creates a world with Earth gravity and a Jolt worker pool sized from the machine.
    pub fn new() -> Self {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 16) as u32)
            .unwrap_or(1);
        Self::with_worker_threads(workers).expect("Jolt world initialisation")
    }

    /// Creates a world with an explicit number of Jolt worker threads
    /// (`1` worker + stepping thread = 2 threads of work).
    pub fn with_worker_threads(workers: u32) -> Result<Self, PhysicsError> {
        let settings = WorldSettings::default()
            .max_bodies(65536)
            .max_body_pairs(524_288)
            .max_contact_constraints(65536)
            .worker_threads(workers.clamp(1, 16))
            .gravity(to_jvec(Vec3::new(0.0, -9.81, 0.0)));
        let world = JoltWorld::new(settings)
            .map_err(|_| PhysicsError::Unsupported("Jolt physics system initialisation failed"))?;
        Ok(Self {
            world,
            bodies: HashMap::new(),
            body_by_jolt_raw: HashMap::new(),
            next_body_id: 0,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            steps: 0,
            worker_threads: workers.clamp(1, 16),
        })
    }

    /// Number of Jolt worker threads configured for this world.
    pub fn worker_threads(&self) -> u32 {
        self.worker_threads
    }

    /// Access to the raw oxijolt world (backend extension for spike benchmarks/tests).
    pub fn jolt(&self) -> &JoltWorld {
        &self.world
    }

    /// Mutable access to the raw oxijolt world.
    pub fn jolt_mut(&mut self) -> &mut JoltWorld {
        &mut self.world
    }

    fn entry(&self, id: BodyId) -> Result<BodyEntry, PhysicsError> {
        self.bodies.get(&id).copied().ok_or(PhysicsError::InvalidBody(id))
    }

    fn cast_ray_filtered(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: &QueryFilter<'_>,
    ) -> RaycastResult {
        let dir = match direction.try_normalize() {
            Some(d) => d,
            None => return RaycastResult::miss(),
        };
        if !origin.is_finite() || !max_distance.is_finite() || max_distance <= 0.0 {
            return RaycastResult::miss();
        }
        let ray_dir = dir * max_distance;
        let ray = RayCast::new(to_rvec(origin), to_jvec(ray_dir));
        match self.world.cast_ray(&ray, filter) {
            Ok(Some(hit)) => {
                let body = self
                    .body_by_jolt_raw
                    .get(&hit.body.to_raw())
                    .copied();
                RaycastResult {
                    surface: None,
                    hit: true,
                    body,
                    character: None,
                    point: origin + dir * hit.distance,
                    normal: from_jvec(hit.normal).normalize_or_zero(),
                    distance: hit.distance,
                }
            }
            _ => RaycastResult::miss(),
        }
    }
}

impl PhysicsWorld for JoltPhysicsWorld {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "oxijolt 2.0.1 (Jolt 5.7.0)",
            // Jolt runs its solver on its own job system; this adapter starts a worker pool.
            parallel: true,
            deterministic: false,
            max_bodies: self.world.max_bodies(),
            trimesh: true,
            // Character controller / joints are stubs in this spike.
            character_controller: false,
            joints: false,
        }
    }

    fn add_body(&mut self, desc: &BodyDesc) -> Result<BodyId, PhysicsError> {
        desc.validate()?;
        if desc.lock_rotations || desc.lock_translations {
            return Err(PhysicsError::Unsupported(
                "Jolt adapter: lock_rotations/lock_translations are not wired yet",
            ));
        }
        let shape = build_shape(&desc.shape, desc.kind)?;
        let mut settings = match desc.kind {
            BodyKind::Static => BodySettings::new_static(),
            BodyKind::Kinematic => BodySettings::new_kinematic(),
            BodyKind::Dynamic => {
                let mut s = BodySettings::new_dynamic()
                    .linear_damping(desc.linear_damping)
                    .angular_damping(desc.angular_damping)
                    .gravity_factor(desc.gravity_scale);
                if let Some(mass) = desc.mass {
                    s = s.mass(mass);
                }
                if desc.ccd {
                    s = s.motion_quality(MotionQuality::LinearCast);
                }
                s
            }
        }
        .position(to_rvec(desc.position))
        .rotation(to_quat(desc.rotation))
        .friction(desc.friction)
        .restitution(desc.restitution);
        if desc.sensor {
            settings = settings.sensor(true);
        }
        let jolt = self
            .world
            .create_body(&shape, &settings)
            .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected the body settings"))?;
        let id = BodyId(self.next_body_id);
        self.next_body_id += 1;
        self.bodies.insert(id, BodyEntry { jolt, kind: desc.kind });
        self.body_by_jolt_raw.insert(jolt.to_raw(), id);
        Ok(id)
    }

    fn remove_body(&mut self, id: BodyId) -> Result<(), PhysicsError> {
        let entry = self.entry(id)?;
        self.bodies.remove(&id);
        self.body_by_jolt_raw.remove(&entry.jolt.to_raw());
        self.world
            .remove_body(entry.jolt)
            .map_err(|_| PhysicsError::InvalidBody(id))
    }

    fn body_kind(&self, id: BodyId) -> Option<BodyKind> {
        self.bodies.get(&id).map(|e| e.kind)
    }

    fn body_transform(&self, id: BodyId) -> Option<Transform> {
        let entry = self.bodies.get(&id)?;
        let body = self.world.body(entry.jolt).ok()?;
        Some(Transform::new(
            from_rvec(body.position()),
            from_quat(body.rotation()),
        ))
    }

    fn set_body_transform(&mut self, id: BodyId, transform: Transform) -> Result<(), PhysicsError> {
        if !transform.is_finite() {
            return Err(PhysicsError::InvalidArgument("transform must be finite"));
        }
        let entry = self.entry(id)?;
        let mut body = self
            .world
            .body_mut(entry.jolt)
            .map_err(|_| PhysicsError::InvalidBody(id))?;
        body.set_position_and_rotation(
            to_rvec(transform.position),
            to_quat(transform.rotation),
            Activation::Activate,
        )
        .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected the transform"))?;
        if entry.kind == BodyKind::Dynamic {
            let _ = body.set_linear_velocity(oxijolt::Vec3::ZERO);
            let _ = body.set_angular_velocity(oxijolt::Vec3::ZERO);
        }
        Ok(())
    }

    fn set_body_next_kinematic_transform(
        &mut self,
        id: BodyId,
        transform: Transform,
    ) -> Result<(), PhysicsError> {
        // Jolt derives kinematic velocities from direct position changes; for the spike this
        // is the same as an immediate transform update.
        self.set_body_transform(id, transform)
    }

    fn body_velocity(&self, id: BodyId) -> Option<Velocity> {
        let entry = self.bodies.get(&id)?;
        let body = self.world.body(entry.jolt).ok()?;
        Some(Velocity {
            linear: from_jvec(body.linear_velocity()),
            angular: from_jvec(body.angular_velocity()),
        })
    }

    fn set_body_velocity(&mut self, id: BodyId, velocity: Velocity) -> Result<(), PhysicsError> {
        if !velocity.linear.is_finite() || !velocity.angular.is_finite() {
            return Err(PhysicsError::InvalidArgument("velocity must be finite"));
        }
        let entry = self.entry(id)?;
        if entry.kind != BodyKind::Dynamic {
            return Err(PhysicsError::Unsupported(
                "set_body_velocity is only supported for dynamic bodies",
            ));
        }
        let mut body = self
            .world
            .body_mut(entry.jolt)
            .map_err(|_| PhysicsError::InvalidBody(id))?;
        body.set_linear_velocity(to_jvec(velocity.linear))
            .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected linear velocity"))?;
        body.set_angular_velocity(to_jvec(velocity.angular))
            .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected angular velocity"))?;
        Ok(())
    }

    fn apply_impulse(&mut self, id: BodyId, impulse: Vec3) -> Result<(), PhysicsError> {
        if !impulse.is_finite() {
            return Err(PhysicsError::InvalidArgument("impulse must be finite"));
        }
        let entry = self.entry(id)?;
        if entry.kind != BodyKind::Dynamic {
            return Err(PhysicsError::Unsupported(
                "apply_impulse is only supported for dynamic bodies",
            ));
        }
        let mut body = self
            .world
            .body_mut(entry.jolt)
            .map_err(|_| PhysicsError::InvalidBody(id))?;
        body.add_impulse(to_jvec(impulse))
            .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected the impulse"))
    }

    fn gravity(&self) -> Vec3 {
        self.gravity
    }

    fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError> {
        if !gravity.is_finite() {
            return Err(PhysicsError::InvalidArgument("gravity must be finite"));
        }
        self.world
            .set_gravity(to_jvec(gravity))
            .map_err(|_| PhysicsError::InvalidArgument("Jolt rejected gravity"))?;
        self.gravity = gravity;
        Ok(())
    }

    fn step(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        // A full simulator buffer makes Jolt drop contacts; the spike only counts steps.
        let _ = self.world.step(dt);
        self.steps += 1;
    }

    fn create_character(
        &mut self,
        _desc: &CharacterControllerDesc,
    ) -> Result<CharacterId, PhysicsError> {
        Err(PhysicsError::Unsupported(
            "Jolt adapter: CharacterVirtual controller is not wired in the S4 spike",
        ))
    }

    fn remove_character(&mut self, id: CharacterId) -> Result<(), PhysicsError> {
        Err(PhysicsError::InvalidCharacter(id))
    }

    fn character_position(&self, _id: CharacterId) -> Option<Vec3> {
        None
    }

    fn character_grounded(&self, _id: CharacterId) -> Option<bool> {
        None
    }

    fn character_state(&self, _id: CharacterId) -> Option<CharacterState> {
        // CharacterVirtual is not wired in this adapter (see `create_character`).
        None
    }

    fn set_character_state(
        &mut self,
        id: CharacterId,
        _state: &CharacterState,
    ) -> Result<(), PhysicsError> {
        Err(PhysicsError::InvalidCharacter(id))
    }

    fn set_character_position(
        &mut self,
        id: CharacterId,
        _position: Vec3,
    ) -> Result<(), PhysicsError> {
        Err(PhysicsError::InvalidCharacter(id))
    }

    fn move_character(
        &mut self,
        id: CharacterId,
        _desired_velocity: Vec3,
        _dt: f32,
    ) -> Result<MoveResult, PhysicsError> {
        Err(PhysicsError::InvalidCharacter(id))
    }

    fn jump_character(&mut self, id: CharacterId) -> Result<bool, PhysicsError> {
        Err(PhysicsError::InvalidCharacter(id))
    }

    fn cast_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult {
        self.cast_ray_filtered(origin, direction, max_distance, &QueryFilter::new())
    }

    fn cast_ray_excluding(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        exclude_body: Option<BodyId>,
        exclude_character: Option<CharacterId>,
    ) -> RaycastResult {
        let mut filter = QueryFilter::new();
        if let Some(body_id) = exclude_body {
            if let Some(entry) = self.bodies.get(&body_id) {
                filter = filter.exclude_body(entry.jolt);
            }
        }
        let _ = exclude_character; // characters are not supported in this adapter yet
        self.cast_ray_filtered(origin, direction, max_distance, &filter)
    }

    fn overlap_sphere(&self, _center: Vec3, _radius: f32) -> Vec<BodyId> {
        // Not wired in the spike: Jolt's collide-shape query needs a ShapeCast/CollideShape
        // setup; the contract has no error channel here, so an empty result is returned.
        Vec::new()
    }

    fn body_count(&self) -> usize {
        self.bodies.len()
    }

    fn stats(&self) -> WorldStats {
        WorldStats {
            bodies: self.bodies.len() as u32,
            // Jolt attaches one shape per body (no separate collider set).
            colliders: self.bodies.len() as u32,
            characters: 0,
            steps: self.steps,
        }
    }
}
