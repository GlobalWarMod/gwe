//! Engine-agnostic physics contract for GWE.
//!
//! This crate defines the **contract** that physics backends (`gwe-physics-rapier`,
//! `gwe-physics-jolt`, ...) implement. It intentionally contains no backend types: all
//! math (`Vec3`, `Quat`, `Transform`), handles (`BodyId`, `CharacterId`), descriptors and
//! results are plain owned/value types defined here or in [`math`].
//!
//! # Scope (spike S4)
//!
//! The contract covers what the GlobalWar gameplay layer needs from a physics engine:
//!
//! * rigid bodies ([`BodyKind::Static`], [`BodyKind::Kinematic`], [`BodyKind::Dynamic`])
//!   with capsule / box / sphere / triangle-mesh colliders;
//! * a kinematic **character controller** for NPCs and the player (capsule, slopes,
//!   step-up, ground snapping, jump);
//! * scene queries: [`PhysicsWorld::cast_ray`], [`PhysicsWorld::overlap_sphere`];
//! * simulation stepping ([`PhysicsWorld::step`]) and world statistics.
//!
//! Backends advertise what they actually support through [`Capabilities`]. Fallible
//! operations return [`PhysicsError`] by value (no panics, no panicking from backend FFI).
//!
//! # Character movement model
//!
//! A character is a kinematic capsule driven through [`PhysicsWorld::move_character`]:
//!
//! * The caller supplies the **desired velocity** (typically horizontal, e.g. from AI
//!   steering or player input) and `dt`.
//! * The world integrates gravity along the controller's `up` axis, tracks vertical
//!   velocity and applies jumps requested via [`PhysicsWorld::jump_character`].
//! * The backend resolves the resulting displacement with shape casts (sliding along
//!   walls, climbing slopes up to `max_slope_climb_angle`, stepping over ledges up to
//!   `max_step_height`, snapping to ground within `snap_to_ground`).
//! * [`MoveResult`] reports the actually applied displacement, resulting velocity,
//!   grounded state and the collisions met on the way.
//!
//! # Minimal implementation example
//!
//! ```
//! use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3};
//!
//! # fn demo(world: &mut dyn PhysicsWorld) {
//! let ground = world
//!     .add_body(&BodyDesc::static_body(ColliderShape::box_shape(Vec3::new(50.0, 0.5, 50.0))))
//!     .unwrap();
//! let crate_body = world
//!     .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.5)).at(Vec3::new(0.0, 4.0, 0.0)))
//!     .unwrap();
//! world.step(1.0 / 60.0);
//! assert!(world.body_transform(crate_body).is_some());
//! assert_eq!(world.body_kind(ground), Some(gwe_physics::BodyKind::Static));
//! # }
//! ```

pub mod math;

pub use math::{Quat, Transform, Vec3};

pub mod registry;

pub use registry::{
    character_controller_value, collision_layer_value, collision_rule_value,
    physics_material_value, CharacterControllerDef, CollisionLayerDef, CollisionRuleDef,
    PhysicsMaterialDef, PhysicsRegistries, PhysicsRegistryCounts, BUILTIN_PROVIDER,
};

use core::fmt;

/// Opaque identifier of a rigid body inside one [`PhysicsWorld`].
///
/// Ids are valid until the body is removed; they are never reused by a world instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BodyId(pub u32);

/// Opaque identifier of a character controller inside one [`PhysicsWorld`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CharacterId(pub u32);

/// Complete kinematic state of a character controller needed to resume its
/// movement bit-exactly after a restore.
///
/// The horizontal velocity is supplied again on every move, so the state kept
/// between moves is the capsule-centre position, the accumulated vertical
/// velocity along the controller's `up` axis and the grounded flag. Backends
/// that only implement [`PhysicsWorld::set_character_position`] lose the
/// vertical velocity and grounded state (the default trait fallback).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterState {
    /// Capsule-centre world position.
    pub position: Vec3,
    /// Accumulated vertical velocity along the controller's `up` axis (m/s).
    pub vertical_velocity: f32,
    /// Whether the character rested on walkable ground after its last move.
    pub grounded: bool,
}

impl CharacterState {
    /// Convenience constructor (`position`, `vertical_velocity`, `grounded`).
    pub const fn new(position: Vec3, vertical_velocity: f32, grounded: bool) -> Self {
        Self {
            position,
            vertical_velocity,
            grounded,
        }
    }

    /// Whether every numeric field is finite.
    pub fn is_finite(&self) -> bool {
        self.position.is_finite() && self.vertical_velocity.is_finite()
    }
}

/// Complete controller state captured by
/// [`PhysicsWorld::character_resume_state`] and restored by
/// [`PhysicsWorld::set_character_resume_state`] (plan 93/S1).
///
/// [`CharacterState`] holds the state every backend reports; a controller that
/// caches the height of the surface the capsule last stood on needs that
/// support height as well, otherwise the first move after a restore derives
/// its `base_support` from the capsule position and can take a different
/// step / rise / head-room decision than a continuous run. The field is
/// `Option`, so a state without support (airborne or a backend that does not
/// cache it) is still represented.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterResumeState {
    /// Capsule-centre world position.
    pub position: Vec3,
    /// Accumulated vertical velocity along the controller's `up` axis (m/s).
    pub vertical_velocity: f32,
    /// Whether the character rested on walkable ground after its last move.
    pub grounded: bool,
    /// Height of the support surface the capsule last stood on (only while
    /// grounded; `None` when airborne, freshly created or unknown).
    pub support_y: Option<f32>,
}

impl CharacterResumeState {
    /// Convenience constructor (`position`, `vertical_velocity`, `grounded`, `support_y`).
    pub const fn new(
        position: Vec3,
        vertical_velocity: f32,
        grounded: bool,
        support_y: Option<f32>,
    ) -> Self {
        Self {
            position,
            vertical_velocity,
            grounded,
            support_y,
        }
    }

    /// Whether every numeric field is finite.
    pub fn is_finite(&self) -> bool {
        self.position.is_finite()
            && self.vertical_velocity.is_finite()
            && self.support_y.is_none_or(f32::is_finite)
    }

    /// The contract-level [`CharacterState`] part (drops the support height).
    pub const fn state(&self) -> CharacterState {
        CharacterState::new(self.position, self.vertical_velocity, self.grounded)
    }
}

impl From<CharacterState> for CharacterResumeState {
    fn from(state: CharacterState) -> Self {
        Self {
            position: state.position,
            vertical_velocity: state.vertical_velocity,
            grounded: state.grounded,
            support_y: None,
        }
    }
}

/// Error returned by fallible [`PhysicsWorld`] operations.
///
/// Errors are returned by value; no operation panics on invalid input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicsError {
    /// The [`BodyId`] does not belong to a live body.
    InvalidBody(BodyId),
    /// The [`CharacterId`] does not belong to a live character.
    InvalidCharacter(CharacterId),
    /// A descriptor or argument failed validation; the payload names the offending field.
    InvalidArgument(&'static str),
    /// A collider shape is malformed (empty, non-finite, bad index, ...).
    InvalidShape(&'static str),
    /// The backend does not support this feature (see [`Capabilities`]).
    Unsupported(&'static str),
}

impl fmt::Display for PhysicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PhysicsError::InvalidBody(id) => write!(f, "invalid body id {}", id.0),
            PhysicsError::InvalidCharacter(id) => write!(f, "invalid character id {}", id.0),
            PhysicsError::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            PhysicsError::InvalidShape(what) => write!(f, "invalid shape: {what}"),
            PhysicsError::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl std::error::Error for PhysicsError {}

/// Simulation role of a rigid body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BodyKind {
    /// Immovable level geometry (never integrated, zero velocity).
    Static,
    /// User-driven body: moved explicitly through
    /// [`PhysicsWorld::set_body_transform`] / [`PhysicsWorld::set_body_next_kinematic_transform`]
    /// and pushed through [`PhysicsWorld::set_body_velocity`] (velocity-based kinematics).
    Kinematic,
    /// Fully simulated body affected by gravity, contacts and impulses.
    Dynamic,
}

/// Collider shapes supported by the contract.
#[derive(Debug, Clone, PartialEq)]
pub enum ColliderShape {
    /// Y-axis aligned capsule: a cylinder of `half_height` plus two caps of `radius`.
    /// Total height is `2 * (half_height + radius)`.
    Capsule { half_height: f32, radius: f32 },
    /// Axis-aligned box described by its half extents.
    Box { half_extents: Vec3 },
    /// Sphere of the given radius.
    Sphere { radius: f32 },
    /// Static triangle mesh (level collision, terrain). Indices are vertex triples.
    Trimesh { vertices: Vec<Vec3>, indices: Vec<[u32; 3]> },
}

impl ColliderShape {
    /// Convenience constructor for [`ColliderShape::Capsule`] (`half_height`, `radius`).
    pub const fn capsule(half_height: f32, radius: f32) -> Self {
        Self::Capsule { half_height, radius }
    }

    /// Convenience constructor for [`ColliderShape::Box`] from half extents.
    pub const fn box_shape(half_extents: Vec3) -> Self {
        Self::Box { half_extents }
    }

    /// Convenience constructor for a cube-like box from half extents `(hx, hy, hz)`.
    pub const fn cuboid(hx: f32, hy: f32, hz: f32) -> Self {
        Self::Box { half_extents: Vec3::new(hx, hy, hz) }
    }

    /// Convenience constructor for [`ColliderShape::Sphere`].
    pub const fn sphere(radius: f32) -> Self {
        Self::Sphere { radius }
    }

    /// Convenience constructor for [`ColliderShape::Trimesh`].
    pub fn trimesh(vertices: Vec<Vec3>, indices: Vec<[u32; 3]>) -> Self {
        Self::Trimesh { vertices, indices }
    }

    /// True for [`ColliderShape::Trimesh`] (static-geometry only in most backends).
    pub fn is_trimesh(&self) -> bool {
        matches!(self, ColliderShape::Trimesh { .. })
    }

    /// Validates shape dimensions and mesh indices. Errors are [`PhysicsError::InvalidShape`].
    pub fn validate(&self) -> Result<(), PhysicsError> {
        match self {
            ColliderShape::Capsule { half_height, radius } => {
                if !half_height.is_finite() || *half_height < 0.0 {
                    return Err(PhysicsError::InvalidShape("capsule half_height must be finite and >= 0"));
                }
                if !radius.is_finite() || *radius <= 0.0 {
                    return Err(PhysicsError::InvalidShape("capsule radius must be finite and > 0"));
                }
                Ok(())
            }
            ColliderShape::Box { half_extents } => {
                if !half_extents.is_finite() {
                    return Err(PhysicsError::InvalidShape("box half_extents must be finite"));
                }
                if half_extents.x <= 0.0 || half_extents.y <= 0.0 || half_extents.z <= 0.0 {
                    return Err(PhysicsError::InvalidShape("box half_extents must be > 0"));
                }
                Ok(())
            }
            ColliderShape::Sphere { radius } => {
                if !radius.is_finite() || *radius <= 0.0 {
                    return Err(PhysicsError::InvalidShape("sphere radius must be finite and > 0"));
                }
                Ok(())
            }
            ColliderShape::Trimesh { vertices, indices } => {
                if vertices.is_empty() || indices.is_empty() {
                    return Err(PhysicsError::InvalidShape("trimesh needs at least one triangle"));
                }
                if vertices.len() > u32::MAX as usize {
                    return Err(PhysicsError::InvalidShape("trimesh has too many vertices"));
                }
                for v in vertices {
                    if !v.is_finite() {
                        return Err(PhysicsError::InvalidShape("trimesh vertex is not finite"));
                    }
                }
                for tri in indices {
                    for &i in tri {
                        if i as usize >= vertices.len() {
                            return Err(PhysicsError::InvalidShape("trimesh index out of range"));
                        }
                    }
                    if tri[0] == tri[1] || tri[1] == tri[2] || tri[0] == tri[2] {
                        return Err(PhysicsError::InvalidShape(
                            "trimesh triangle has repeated vertices",
                        ));
                    }
                    let a = vertices[tri[0] as usize];
                    let b = vertices[tri[1] as usize];
                    let c = vertices[tri[2] as usize];
                    if triangle_is_degenerate(a, b, c) {
                        return Err(PhysicsError::InvalidShape(
                            "trimesh triangle is degenerate (zero area)",
                        ));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Relative area threshold below which a triangle counts as degenerate
/// (collinear or coincident vertices): `|u x w| <= REL * max(|u|^2, |w|^2)`.
/// Must stay in sync with `gwe_assets_xray::DEGENERATE_TRIANGLE_REL`.
pub const TRIMESH_DEGENERATE_REL: f32 = 1.0e-12;

/// True when the triangle `(a, b, c)` is degenerate: coincident points or a
/// (near) zero area relative to the edge lengths. Non-finite coordinates are
/// rejected separately (the vertex finiteness loop in
/// [`ColliderShape::validate`]) and return `false` here.
pub fn triangle_is_degenerate(a: Vec3, b: Vec3, c: Vec3) -> bool {
    let u = b - a;
    let w = c - a;
    let n = u.cross(w);
    let n2 = n.length_squared();
    let scale = u.length_squared().max(w.length_squared());
    if !(n2.is_finite() && scale.is_finite()) {
        return false;
    }
    if scale <= 0.0 {
        return true;
    }
    let t = TRIMESH_DEGENERATE_REL * scale;
    n2 <= t * t
}

/// Rigid body descriptor returned by the fluent builders on [`BodyDesc`].
#[derive(Debug, Clone)]
pub struct BodyDesc {
    /// Simulation role of the body.
    pub kind: BodyKind,
    /// Collision shape.
    pub shape: ColliderShape,
    /// Initial world position of the body origin.
    pub position: Vec3,
    /// Initial world rotation.
    pub rotation: Quat,
    /// Explicit body mass in kg. `None` derives mass from the collider volume and density.
    pub mass: Option<f32>,
    /// Coulomb friction coefficient.
    pub friction: f32,
    /// Restitution (bounciness), `0.0` = inelastic.
    pub restitution: f32,
    /// Linear velocity damping.
    pub linear_damping: f32,
    /// Angular velocity damping.
    pub angular_damping: f32,
    /// Per-body gravity multiplier (`0.0` = weightless).
    pub gravity_scale: f32,
    /// Enables continuous collision detection (fast dynamic bodies).
    pub ccd: bool,
    /// Prevents the body from rotating (e.g. upright crates).
    pub lock_rotations: bool,
    /// Prevents the body from translating.
    pub lock_translations: bool,
    /// Body does not collide with anything and is only seen by queries (trigger volumes).
    pub sensor: bool,
}

impl BodyDesc {
    /// Base descriptor with sane defaults for the given kind.
    fn base(kind: BodyKind, shape: ColliderShape) -> Self {
        Self {
            kind,
            shape,
            position: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            mass: None,
            friction: 0.5,
            restitution: 0.0,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            ccd: false,
            lock_rotations: false,
            lock_translations: false,
            sensor: false,
        }
    }

    /// Descriptor for a gravity-driven dynamic body.
    pub fn dynamic(shape: ColliderShape) -> Self {
        Self::base(BodyKind::Dynamic, shape)
    }

    /// Descriptor for a user-driven kinematic body.
    pub fn kinematic(shape: ColliderShape) -> Self {
        Self::base(BodyKind::Kinematic, shape)
    }

    /// Descriptor for immovable static level geometry.
    pub fn static_body(shape: ColliderShape) -> Self {
        Self::base(BodyKind::Static, shape)
    }

    /// Sets the initial position.
    pub fn at(mut self, position: Vec3) -> Self {
        self.position = position;
        self
    }

    /// Sets the initial rotation.
    pub fn with_rotation(mut self, rotation: Quat) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets an explicit mass (kg), overriding density-derived mass.
    pub fn with_mass(mut self, mass: f32) -> Self {
        self.mass = Some(mass);
        self
    }

    /// Sets friction and restitution.
    pub fn with_material(mut self, friction: f32, restitution: f32) -> Self {
        self.friction = friction;
        self.restitution = restitution;
        self
    }

    /// Sets linear and angular damping.
    pub fn with_damping(mut self, linear: f32, angular: f32) -> Self {
        self.linear_damping = linear;
        self.angular_damping = angular;
        self
    }

    /// Sets the per-body gravity multiplier.
    pub fn with_gravity_scale(mut self, scale: f32) -> Self {
        self.gravity_scale = scale;
        self
    }

    /// Enables continuous collision detection.
    pub fn with_ccd(mut self) -> Self {
        self.ccd = true;
        self
    }

    /// Locks rotations (body stays upright).
    pub fn with_locked_rotations(mut self) -> Self {
        self.lock_rotations = true;
        self
    }

    /// Locks translations (rotation-only body).
    pub fn with_locked_translations(mut self) -> Self {
        self.lock_translations = true;
        self
    }

    /// Marks the body as a query-only sensor.
    pub fn with_sensor(mut self) -> Self {
        self.sensor = true;
        self
    }

    /// Validates the descriptor before it reaches a backend.
    pub fn validate(&self) -> Result<(), PhysicsError> {
        self.shape.validate()?;
        if !self.position.is_finite() {
            return Err(PhysicsError::InvalidArgument("position must be finite"));
        }
        if !self.rotation.is_finite() {
            return Err(PhysicsError::InvalidArgument("rotation must be finite"));
        }
        if let Some(mass) = self.mass {
            if !mass.is_finite() || mass <= 0.0 {
                return Err(PhysicsError::InvalidArgument("mass must be finite and > 0"));
            }
        }
        if !self.friction.is_finite() || self.friction < 0.0 {
            return Err(PhysicsError::InvalidArgument("friction must be finite and >= 0"));
        }
        if !self.restitution.is_finite() || !(0.0..=1.0).contains(&self.restitution) {
            return Err(PhysicsError::InvalidArgument("restitution must be in [0, 1]"));
        }
        if !self.linear_damping.is_finite() || self.linear_damping < 0.0 {
            return Err(PhysicsError::InvalidArgument("linear_damping must be finite and >= 0"));
        }
        if !self.angular_damping.is_finite() || self.angular_damping < 0.0 {
            return Err(PhysicsError::InvalidArgument("angular_damping must be finite and >= 0"));
        }
        if !self.gravity_scale.is_finite() {
            return Err(PhysicsError::InvalidArgument("gravity_scale must be finite"));
        }
        if self.sensor && self.kind == BodyKind::Dynamic {
            // Sensors are query-only; making them dynamic would be misleading.
            // Backends still accept it, but the contract forbids it to catch bugs early.
            return Err(PhysicsError::InvalidArgument("sensor bodies must be static or kinematic"));
        }
        Ok(())
    }
}

/// Kinematic-controller implementation used by a character (see
/// [`CharacterControllerDesc::mode`]).
///
/// The mode is chosen per character at [`PhysicsWorld::create_character`] time; it does not
/// change the meaning of [`MoveResult`], only how faithfully (and how cheaply) the
/// displacement is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ControllerMode {
    /// High-fidelity controller: shape casts against the world with wall sliding, slope
    /// climbing, autostep, ground snapping and full collision reporting. Costs several
    /// shape casts per contact (tens of microseconds each on a multi-million-triangle
    /// level mesh), so it is meant for the player and for a handful of nearby NPCs.
    #[default]
    Full,
    /// Lightweight ray-based controller for NPC crowds: one ground probe plus a short fan
    /// of rays along the desired movement, optional simple step-up, no full collision
    /// list. Roughly an order of magnitude cheaper per character than [`Self::Full`].
    Fast,
}

/// Character controller configuration (a kinematic capsule driven by shape casts).
#[derive(Debug, Clone, PartialEq)]
pub struct CharacterControllerDesc {
    /// Capsule half height (cylinder half length, without caps).
    pub half_height: f32,
    /// Capsule radius.
    pub radius: f32,
    /// Up axis of the controller (`Vec3::Y` by default).
    pub up: Vec3,
    /// Maximum slope angle (radians from horizontal) the character can climb.
    pub max_slope_climb_angle: f32,
    /// Minimum slope angle (radians) at which the character starts sliding down.
    pub min_slope_slide_angle: f32,
    /// Maximum ledge height the character automatically steps over (`0.0` disables autostep).
    pub max_step_height: f32,
    /// Minimum free width required on top of a step (only used when autostep is enabled).
    ///
    /// For Rapier's kinematic controller this is also the forward distance of the raised
    /// landing probe and the cap on the horizontal advance of one autostep, so it must be
    /// at least the capsule radius for the probe to clear the ledge edge *and* comparable
    /// to the per-tick movement: a per-tick advance far smaller than this makes the
    /// capsule lift in front of the ledge and drop back on the same tick (repeated
    /// "stumble" on every curb). For smooth per-tick traversal of curbs and stair treads
    /// keep autostep disabled (`max_step_height = 0`) and drive the step-up with a
    /// terrain/chamfer procedure (see `gwe-app`'s `player_step`).
    pub min_step_width: f32,
    /// Ground-snap distance (`0.0` disables snapping).
    pub snap_to_ground: f32,
    /// Skin offset kept between the capsule and obstacles (must be > 0).
    pub offset: f32,
    /// Whether the character slides along walls instead of stopping dead.
    pub slide: bool,
    /// Whether autostep may step on dynamic bodies as well.
    pub step_on_dynamic: bool,
    /// Initial upward velocity applied by [`PhysicsWorld::jump_character`].
    pub jump_speed: f32,
    /// Scale of the world gravity applied to the character's vertical velocity.
    pub gravity_scale: f32,
    /// Initial capsule center position.
    pub position: Vec3,
    /// Controller implementation used for this character (see [`ControllerMode`]).
    pub mode: ControllerMode,
    /// Maximum number of slide iterations resolved per move (`1..=16`).
    ///
    /// Only [`ControllerMode::Fast`] uses this budget; [`ControllerMode::Full`] keeps the
    /// backend's own iteration budget (20 for Rapier's kinematic controller).
    pub max_slide_iterations: u32,
}

impl Default for CharacterControllerDesc {
    fn default() -> Self {
        Self {
            half_height: 0.55,
            radius: 0.35,
            up: Vec3::Y,
            max_slope_climb_angle: 45.0_f32.to_radians(),
            min_slope_slide_angle: 45.0_f32.to_radians(),
            max_step_height: 0.3,
            min_step_width: 0.3,
            snap_to_ground: 0.2,
            offset: 0.02,
            slide: true,
            step_on_dynamic: false,
            jump_speed: 4.5,
            gravity_scale: 1.0,
            position: Vec3::Y,
            mode: ControllerMode::Full,
            max_slide_iterations: 4,
        }
    }
}

impl CharacterControllerDesc {
    /// Creates a human-sized stand-up capsule controller (1.8 m tall, 0.35 m radius).
    pub fn human(position: Vec3) -> Self {
        Self { position, ..Self::default() }
    }

    /// Sets the capsule dimensions.
    pub fn with_capsule(mut self, half_height: f32, radius: f32) -> Self {
        self.half_height = half_height;
        self.radius = radius;
        self
    }

    /// Sets the max climbable slope angle in radians and the slide-down threshold.
    pub fn with_slopes(mut self, max_climb: f32, min_slide: f32) -> Self {
        self.max_slope_climb_angle = max_climb;
        self.min_slope_slide_angle = min_slide;
        self
    }

    /// Sets the step height and the minimum step width.
    pub fn with_step(mut self, max_height: f32, min_width: f32) -> Self {
        self.max_step_height = max_height;
        self.min_step_width = min_width;
        self
    }

    /// Sets the ground-snap distance.
    pub fn with_snap_to_ground(mut self, distance: f32) -> Self {
        self.snap_to_ground = distance;
        self
    }

    /// Sets the skin offset.
    pub fn with_offset(mut self, offset: f32) -> Self {
        self.offset = offset;
        self
    }

    /// Sets the jump speed.
    pub fn with_jump_speed(mut self, jump_speed: f32) -> Self {
        self.jump_speed = jump_speed;
        self
    }

    /// Selects the controller implementation for this character.
    pub fn with_mode(mut self, mode: ControllerMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets the slide-iteration budget of [`ControllerMode::Fast`] (`1..=16`).
    pub fn with_max_slide_iterations(mut self, iterations: u32) -> Self {
        self.max_slide_iterations = iterations;
        self
    }

    /// Total capsule height (`2 * (half_height + radius)`).
    pub fn total_height(&self) -> f32 {
        2.0 * (self.half_height + self.radius)
    }

    /// Validates controller parameters.
    pub fn validate(&self) -> Result<(), PhysicsError> {
        if !self.half_height.is_finite() || self.half_height < 0.0 {
            return Err(PhysicsError::InvalidArgument("character half_height must be finite and >= 0"));
        }
        if !self.radius.is_finite() || self.radius <= 0.0 {
            return Err(PhysicsError::InvalidArgument("character radius must be finite and > 0"));
        }
        if !self.position.is_finite() {
            return Err(PhysicsError::InvalidArgument("character position must be finite"));
        }
        if self.up.try_normalize().is_none() {
            return Err(PhysicsError::InvalidArgument("character up must be a non-zero vector"));
        }
        if !self.max_slope_climb_angle.is_finite() || !(0.0..=core::f32::consts::FRAC_PI_2).contains(&self.max_slope_climb_angle) {
            return Err(PhysicsError::InvalidArgument("max_slope_climb_angle must be in [0, pi/2]"));
        }
        if !self.min_slope_slide_angle.is_finite() || !(0.0..=core::f32::consts::FRAC_PI_2).contains(&self.min_slope_slide_angle) {
            return Err(PhysicsError::InvalidArgument("min_slope_slide_angle must be in [0, pi/2]"));
        }
        if !self.max_step_height.is_finite() || self.max_step_height < 0.0 {
            return Err(PhysicsError::InvalidArgument("max_step_height must be finite and >= 0"));
        }
        if !self.min_step_width.is_finite() || self.min_step_width < 0.0 {
            return Err(PhysicsError::InvalidArgument("min_step_width must be finite and >= 0"));
        }
        if !self.snap_to_ground.is_finite() || self.snap_to_ground < 0.0 {
            return Err(PhysicsError::InvalidArgument("snap_to_ground must be finite and >= 0"));
        }
        if !self.offset.is_finite() || self.offset <= 0.0 {
            return Err(PhysicsError::InvalidArgument("offset must be finite and > 0"));
        }
        if !self.jump_speed.is_finite() || self.jump_speed < 0.0 {
            return Err(PhysicsError::InvalidArgument("jump_speed must be finite and >= 0"));
        }
        if !self.gravity_scale.is_finite() || self.gravity_scale < 0.0 {
            return Err(PhysicsError::InvalidArgument("gravity_scale must be finite and >= 0"));
        }
        if self.max_slide_iterations == 0 || self.max_slide_iterations > 16 {
            return Err(PhysicsError::InvalidArgument("max_slide_iterations must be in 1..=16"));
        }
        Ok(())
    }
}

/// A single collision met while a character moved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveCollision {
    /// Rigid body that was hit, if the hit collider belongs to a [`BodyId`].
    pub body: Option<BodyId>,
    /// Character that was hit, when the hit collider belongs to another character.
    pub character: Option<CharacterId>,
    /// Time of impact along the remaining translation (`0.0..=1.0`).
    pub toi: f32,
    /// World-space outward normal on the character at the impact point
    /// (points from the obstacle towards the character's open side).
    pub normal: Vec3,
    /// How much of the requested movement was still left when the hit occurred.
    pub translation_remaining: Vec3,
}

impl MoveCollision {
    /// Sentinel "no collision" value used to fill the fixed-size collision slots of
    /// [`CharacterMoveOutcome`].
    pub const NONE: Self = Self {
        body: None,
        character: None,
        toi: 0.0,
        normal: Vec3::ZERO,
        translation_remaining: Vec3::ZERO,
    };
}

/// Result of one [`PhysicsWorld::move_character`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct MoveResult {
    /// Displacement actually applied to the character this call (world space).
    pub translation: Vec3,
    /// Character velocity implied by the applied displacement (`translation / dt`).
    pub velocity: Vec3,
    /// Whether the character rests on walkable ground after the move.
    pub grounded: bool,
    /// Whether the character is sliding down a too-steep slope.
    pub sliding_down_slope: bool,
    /// Collisions met during this move (may be empty).
    pub collisions: Vec<MoveCollision>,
}


/// Number of collisions captured inline per character in [`CharacterMoveOutcome`].
pub const BATCH_MAX_COLLISIONS: usize = 4;

/// One entry of a [`PhysicsWorld::move_characters_batch`] call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterMoveRequest {
    /// Character to move.
    pub character: CharacterId,
    /// Desired velocity in m/s (world space). Gravity along the controller's `up` axis and
    /// jump velocity are integrated by the world, exactly like
    /// [`PhysicsWorld::move_character`].
    pub desired_velocity: Vec3,
}

impl CharacterMoveRequest {
    /// Convenience constructor (`character`, `desired_velocity`).
    pub const fn new(character: CharacterId, desired_velocity: Vec3) -> Self {
        Self {
            character,
            desired_velocity,
        }
    }
}

/// Per-character outcome of [`PhysicsWorld::move_characters_batch`].
///
/// A plain `Copy` value: the batch call never allocates per character and never returns a
/// `Result` per entry — an entry that could not be moved carries its [`PhysicsError`] in
/// [`Self::error`] and leaves the character untouched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterMoveOutcome {
    /// Character this outcome belongs to (echo of the request).
    pub character: CharacterId,
    /// New capsule-center position after the move.
    pub position: Vec3,
    /// Displacement applied by this move (world space); includes ground snapping.
    pub translation: Vec3,
    /// Velocity implied by the applied displacement (`translation / dt`).
    pub velocity: Vec3,
    /// Whether the character rests on walkable ground after the move.
    pub grounded: bool,
    /// Whether the character is sliding down a too-steep slope.
    pub sliding_down_slope: bool,
    /// Total number of collisions met during the move (may exceed `collisions.len()`).
    pub collision_count: u32,
    /// The first [`BATCH_MAX_COLLISIONS`] collisions met, padded with
    /// [`MoveCollision::NONE`].
    pub collisions: [MoveCollision; BATCH_MAX_COLLISIONS],
    /// `None` when the move was applied, `Some(err)` otherwise (bad id, non-finite input).
    pub error: Option<PhysicsError>,
}

impl CharacterMoveOutcome {
    /// A failed outcome for `character`; positions are echoed from `position`.
    pub const fn failed(character: CharacterId, position: Vec3, error: PhysicsError) -> Self {
        Self {
            character,
            position,
            translation: Vec3::ZERO,
            velocity: Vec3::ZERO,
            grounded: false,
            sliding_down_slope: false,
            collision_count: 0,
            collisions: [MoveCollision::NONE; BATCH_MAX_COLLISIONS],
            error: Some(error),
        }
    }

    /// Collisions recorded inline (never more than [`BATCH_MAX_COLLISIONS`]).
    pub fn collisions(&self) -> &[MoveCollision] {
        let n = self.collisions.len().min(self.collision_count as usize);
        &self.collisions[..n]
    }
}
/// Result of a ray cast against the world.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaycastResult {
    /// Cosmetic triangle metadata.
    pub surface: Option<ImpactSurface>,
    /// `true` when the ray hit something within the requested distance.
    pub hit: bool,
    /// Rigid body that owns the hit collider, if any.
    pub body: Option<BodyId>,
    /// Character that owns the hit collider, if any.
    pub character: Option<CharacterId>,
    /// World-space hit point (`origin + dir * distance`).
    pub point: Vec3,
    /// World-space surface normal at the hit point, pointing outwards from the surface.
    pub normal: Vec3,
    /// Distance from the ray origin to the hit point (0.0 for a miss).
    pub distance: f32,
}

/// Cosmetic surface class, independent of friction and gameplay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactSurface {
    Metal,
    Wood,
    Masonry,
    Soil,
    Glass,
}

impl RaycastResult {
    /// Creates a "no hit" result.
    pub const fn miss() -> Self {
        Self {
            surface: None,
            hit: false,
            body: None,
            character: None,
            point: Vec3::ZERO,
            normal: Vec3::ZERO,
            distance: 0.0,
        }
    }
}

/// Backend capabilities reported by [`PhysicsWorld::capabilities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Short backend name, e.g. `"rapier3d 0.36"`.
    pub backend: &'static str,
    /// Whether the backend can use multiple threads for simulation.
    pub parallel: bool,
    /// Whether identical inputs reproduce identical results bit-for-bit on one machine.
    pub deterministic: bool,
    /// Practical upper bound of simultaneous rigid bodies (`u32::MAX` = no hard limit).
    pub max_bodies: u32,
    /// Supports [`ColliderShape::Trimesh`] colliders.
    pub trimesh: bool,
    /// Supports the kinematic character controller.
    pub character_controller: bool,
    /// Supports joints/constraints (ragdolls).
    pub joints: bool,
}

/// Counters describing the current state of a [`PhysicsWorld`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorldStats {
    /// Number of rigid bodies currently registered.
    pub bodies: u32,
    /// Number of colliders currently registered (bodies + character capsules).
    pub colliders: u32,
    /// Number of character controllers currently registered.
    pub characters: u32,
    /// Number of [`PhysicsWorld::step`] calls since world creation.
    pub steps: u64,
}

/// Velocity/transform snapshot of a rigid body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Velocity {
    /// Linear velocity in m/s.
    pub linear: Vec3,
    /// Angular velocity in rad/s (axis * angle).
    pub angular: Vec3,
}

/// The physics world contract implemented by every backend.
///
/// The trait is object safe: store a backend as `Box<dyn PhysicsWorld>`.
/// Methods that cannot fail return values directly; fallible ones return
/// [`PhysicsError`] by value.
pub trait PhysicsWorld {
    /// Reports the backend's static capabilities.
    fn capabilities(&self) -> Capabilities;

    /// Adds a rigid body with a collider. Returns its id.
    fn add_body(&mut self, desc: &BodyDesc) -> Result<BodyId, PhysicsError>;

    /// Removes a rigid body and its colliders. Returns [`PhysicsError::InvalidBody`] for
    /// unknown ids.
    fn remove_body(&mut self, id: BodyId) -> Result<(), PhysicsError>;

    /// Returns the simulation role of a body, or `None` for unknown ids.
    fn body_kind(&self, id: BodyId) -> Option<BodyKind>;

    /// Returns the world transform of a body, or `None` for unknown ids.
    fn body_transform(&self, id: BodyId) -> Option<Transform>;

    /// Teleports a body (immediate set, clears velocities for dynamic bodies).
    fn set_body_transform(&mut self, id: BodyId, transform: Transform) -> Result<(), PhysicsError>;

    /// Sets the kinematic target applied on the next [`PhysicsWorld::step`]
    /// (kinematic bodies). For dynamic bodies this teleports the body.
    fn set_body_next_kinematic_transform(
        &mut self,
        id: BodyId,
        transform: Transform,
    ) -> Result<(), PhysicsError>;

    /// Returns linear and angular velocity of a body, or `None` for unknown ids.
    fn body_velocity(&self, id: BodyId) -> Option<Velocity>;

    /// Sets linear and angular velocity.
    ///
    /// Dynamic bodies only. Kinematic bodies in this contract are position-based (drive
    /// them with [`Self::set_body_next_kinematic_transform`]); backends may answer
    /// [`PhysicsError::Unsupported`] for non-dynamic bodies.
    fn set_body_velocity(&mut self, id: BodyId, velocity: Velocity) -> Result<(), PhysicsError>;

    /// Applies an impulse (kg*m/s, world space) at the body center of mass.
    fn apply_impulse(&mut self, id: BodyId, impulse: Vec3) -> Result<(), PhysicsError>;

    /// Returns the world gravity.
    fn gravity(&self) -> Vec3;

    /// Sets the world gravity (m/s^2).
    fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError>;

    /// Advances the simulation by `dt` seconds.
    ///
    /// Backends with a broad-phase acceleration structure (e.g. Rapier's BVH) only see
    /// bodies added since the previous call in queries after one `step`; call `step` once
    /// after spawning geometry before casting rays or moving characters.
    fn step(&mut self, dt: f32);

    /// Creates a kinematic character controller and its query capsule.
    fn create_character(
        &mut self,
        desc: &CharacterControllerDesc,
    ) -> Result<CharacterId, PhysicsError>;

    /// Removes a character controller.
    fn remove_character(&mut self, id: CharacterId) -> Result<(), PhysicsError>;

    /// Returns the current capsule-center position of a character.
    fn character_position(&self, id: CharacterId) -> Option<Vec3>;

    /// Returns whether the character was grounded after its last move.
    fn character_grounded(&self, id: CharacterId) -> Option<bool>;

    /// Returns the full movement state of a character (position, vertical
    /// velocity, grounded flag), or `None` for unknown ids.
    ///
    /// The default implementation reports a zero vertical velocity (backends
    /// that do not track it); override it to support bit-exact restore.
    fn character_state(&self, id: CharacterId) -> Option<CharacterState> {
        let position = self.character_position(id)?;
        Some(CharacterState {
            position,
            vertical_velocity: 0.0,
            grounded: self.character_grounded(id).unwrap_or(false),
        })
    }

    /// Restores a character state captured by [`Self::character_state`]
    /// (position, accumulated vertical velocity and grounded flag).
    ///
    /// The default fallback only repositions the character through
    /// [`Self::set_character_position`], which resets the vertical velocity
    /// and grounded flag in backends that track them.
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
        self.set_character_position(id, state.position)
    }

    /// Returns the complete controller state needed to resume movement after a
    /// restore (plan 93/S1): the [`CharacterState`] plus the cached support
    /// height of the surface the capsule last stood on.
    ///
    /// The default implementation reports `support_y: None` (a backend that
    /// keeps no cached support); override it together with
    /// [`Self::set_character_resume_state`] so a restore can continue
    /// bit-exactly on the next move.
    fn character_resume_state(&self, id: CharacterId) -> Option<CharacterResumeState> {
        self.character_state(id).map(CharacterResumeState::from)
    }

    /// Restores a character state captured by [`Self::character_resume_state`].
    ///
    /// The default fallback drops the support height and delegates to
    /// [`Self::set_character_state`].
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
        self.set_character_state(id, &state.state())
    }

    /// Teleports a character to `position` (capsule center) and resets vertical velocity.
    fn set_character_position(
        &mut self,
        id: CharacterId,
        position: Vec3,
    ) -> Result<(), PhysicsError>;
    /// Teleports a character to `position` keeping the movement state of its last
    /// move (vertical velocity, grounded flag and support height). Used by the
    /// inter-character contact resolution (plan 55 N3) to apply a positional
    /// correction that is not a new move: unlike [`Self::set_character_position`]
    /// the capsule stays grounded and keeps its accumulated fall speed.
    ///
    /// The default fallback delegates to [`Self::set_character_position`], which
    /// resets the vertical state; backends that track it should override.
    fn translate_character(
        &mut self,
        id: CharacterId,
        position: Vec3,
    ) -> Result<(), PhysicsError> {
        self.set_character_position(id, position)
    }

    /// Moves a character with the desired velocity (m/s) for `dt` seconds.
    ///
    /// Gravity along the controller's `up` axis and jump velocity are integrated by the
    /// world; the displacement is resolved with shape casts. `dt` must be finite and > 0.
    fn move_character(
        &mut self,
        id: CharacterId,
        desired_velocity: Vec3,
        dt: f32,
    ) -> Result<MoveResult, PhysicsError>;

    /// Moves many characters in one call (batched form of [`Self::move_character`]).
    ///
    /// Semantics are identical to calling [`Self::move_character`] for each request in the
    /// order given (gravity/jump integration, ground snapping, collision reporting).
    /// Since the individual moves are independent — each one only reads the world through
    /// spatial queries and mutates the state of its own character — backends are free to
    /// resolve them in parallel; the outcomes are the same regardless of the thread count.
    ///
    /// Returns one outcome per request, in request order. `dt` must be finite and `> 0`
    /// and every `desired_velocity` must be finite; otherwise
    /// [`PhysicsError::InvalidArgument`] is returned and no character is moved. Unknown
    /// character ids do not fail the whole call: such an outcome carries
    /// [`PhysicsError::InvalidCharacter`] in [`CharacterMoveOutcome::error`] and the
    /// character is left untouched. A character may appear at most once per call: a
    /// duplicate id is rejected with [`PhysicsError::InvalidArgument`] (the whole batch is
    /// resolved against one snapshot of the world, so two moves for the same character
    /// cannot be chained).
    ///
    /// The default implementation loops over [`Self::move_character`]. Characters that
    /// should not be simulated this tick (far-away physics LOD) are simply left out of
    /// `requests`; the world keeps their last state.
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
        let mut outcomes = Vec::with_capacity(requests.len());
        for req in requests {
            let before = self.character_position(req.character).unwrap_or(Vec3::ZERO);
            match self.move_character(req.character, req.desired_velocity, dt) {
                Ok(res) => {
                    let mut collisions = [MoveCollision::NONE; BATCH_MAX_COLLISIONS];
                    let n = res.collisions.len().min(BATCH_MAX_COLLISIONS);
                    collisions[..n].copy_from_slice(&res.collisions[..n]);
                    let position = self
                        .character_position(req.character)
                        .unwrap_or(before + res.translation);
                    outcomes.push(CharacterMoveOutcome {
                        character: req.character,
                        position,
                        translation: res.translation,
                        velocity: res.velocity,
                        grounded: res.grounded,
                        sliding_down_slope: res.sliding_down_slope,
                        collision_count: res.collisions.len() as u32,
                        collisions,
                        error: None,
                    });
                }
                Err(err) => outcomes.push(CharacterMoveOutcome::failed(req.character, before, err)),
            }
        }
        Ok(outcomes)
    }
    /// Requests a jump: if the character is grounded, sets its vertical velocity to
    /// `desc.jump_speed`. Returns whether the jump was applied.
    ///
    fn jump_character(&mut self, id: CharacterId) -> Result<bool, PhysicsError>;

    /// Casts a ray from `origin` along `direction` up to `max_distance` meters.
    ///
    /// `direction` does not need to be normalized. Returns [`RaycastResult::miss`] when
    /// nothing is hit.
    fn cast_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult;

    /// Casts a ray and ignores colliders belonging to `exclude` (typically the shooter's
    /// own body or character) and their attached shapes.
    fn cast_ray_excluding(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        exclude_body: Option<BodyId>,
        exclude_character: Option<CharacterId>,
    ) -> RaycastResult;

    /// Casts a ray against the world geometry only, ignoring every character
    /// capsule. Used by the simulation ground fallback: another NPC overlapping
    /// the probe ray must never hide the level floor.
    ///
    /// The default implementation has no way to tell character colliders apart and
    /// falls back to [`Self::cast_ray`]; backends that track character colliders
    /// should override it.
    fn cast_ray_world(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> RaycastResult {
        self.cast_ray(origin, direction, max_distance)
    }

    /// True when an upright capsule (`half_height`, `radius`, centred at `center`)
    /// overlaps static/world rigid geometry. Character capsules and sensors are
    /// ignored on purpose: this is the query the inter-character contact
    /// resolution (plan 55 N3) runs on a corrected position before applying it, so
    /// a contact correction can never push a capsule into a wall.
    ///
    /// The default implementation cannot tell character colliders apart and
    /// reports `false` (no evidence of static overlap), so a backend that does
    /// not override it applies every contact correction unvalidated; backends
    /// that own the collider sets should override it.
    fn capsule_blocked(&self, center: Vec3, half_height: f32, radius: f32) -> bool {
        let _ = (center, half_height, radius);
        false
    }

    /// Returns all rigid bodies whose collider overlaps the given sphere.
    fn overlap_sphere(&self, center: Vec3, radius: f32) -> Vec<BodyId>;

    /// Returns the number of live rigid bodies.
    fn body_count(&self) -> usize;

    /// Returns current world counters.
    fn stats(&self) -> WorldStats;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_validation_rejects_bad_input() {
        assert!(ColliderShape::capsule(0.5, 0.3).validate().is_ok());
        assert!(ColliderShape::capsule(-1.0, 0.3).validate().is_err());
        assert!(ColliderShape::capsule(0.5, 0.0).validate().is_err());
        assert!(ColliderShape::sphere(f32::NAN).validate().is_err());
        assert!(ColliderShape::cuboid(1.0, 0.0, 1.0).validate().is_err());
        assert!(ColliderShape::trimesh(vec![], vec![]).validate().is_err());
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![[0, 1, 5]]
        )
        .validate()
        .is_err());
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![[0, 1, 2]]
        )
        .validate()
        .is_ok());
        // Plan 55 G3: degenerate triangles are rejected, not only bad indices.
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::new(2.0, 0.0, 0.0)],
            vec![[0, 1, 2]]
        )
        .validate()
        .is_err());
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![[0, 1, 1]]
        )
        .validate()
        .is_err());
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::new(1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0)],
            vec![[0, 1, 2]]
        )
        .validate()
        .is_err());
        // A valid triangle next to a degenerate one is still rejected.
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(2.0, 0.0, 0.0)],
            vec![[0, 1, 2], [0, 1, 3]]
        )
        .validate()
        .is_err());
        // Thin but valid slivers stay accepted (scale-aware threshold).
        assert!(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::new(100.0, 0.0, 0.0), Vec3::new(0.0, 1.0e-9, 0.0)],
            vec![[0, 1, 2]]
        )
        .validate()
        .is_ok());
    }

    #[test]
    fn degenerate_triangle_predicate_is_scale_aware() {
        assert!(triangle_is_degenerate(Vec3::ZERO, Vec3::X, Vec3::new(2.0, 0.0, 0.0)));
        assert!(triangle_is_degenerate(Vec3::ZERO, Vec3::ZERO, Vec3::Y));
        assert!(!triangle_is_degenerate(Vec3::ZERO, Vec3::X, Vec3::Y));
        assert!(!triangle_is_degenerate(
            Vec3::ZERO,
            Vec3::new(100.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0e-9, 0.0)
        ));
        assert!(!triangle_is_degenerate(
            Vec3::ZERO,
            Vec3::new(1.0e-6, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0e-6)
        ));
        assert!(!triangle_is_degenerate(
            Vec3::ZERO,
            Vec3::new(f32::NAN, 0.0, 0.0),
            Vec3::Y
        ));
    }

    #[test]
    fn body_desc_builders_set_fields() {
        let d = BodyDesc::dynamic(ColliderShape::capsule(0.5, 0.3))
            .at(Vec3::new(1.0, 2.0, 3.0))
            .with_rotation(Quat::from_rotation_z(0.5))
            .with_mass(75.0)
            .with_material(0.8, 0.1)
            .with_damping(0.1, 0.2)
            .with_gravity_scale(0.5)
            .with_ccd();
        assert_eq!(d.kind, BodyKind::Dynamic);
        assert_eq!(d.position, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(d.mass, Some(75.0));
        assert_eq!(d.friction, 0.8);
        assert_eq!(d.restitution, 0.1);
        assert!(d.ccd);
        assert!(d.validate().is_ok());
    }

    #[test]
    fn body_desc_validation() {
        let mut d = BodyDesc::dynamic(ColliderShape::sphere(1.0));
        d.restitution = 1.5;
        assert!(matches!(d.validate(), Err(PhysicsError::InvalidArgument(_))));
        let mut d = BodyDesc::dynamic(ColliderShape::sphere(1.0));
        d.mass = Some(0.0);
        assert!(d.validate().is_err());
        let mut d = BodyDesc::dynamic(ColliderShape::sphere(1.0));
        d.position = Vec3::new(f32::INFINITY, 0.0, 0.0);
        assert!(d.validate().is_err());
        assert!(BodyDesc::dynamic(ColliderShape::sphere(1.0)).with_sensor().validate().is_err());
        assert!(BodyDesc::static_body(ColliderShape::sphere(1.0)).with_sensor().validate().is_ok());
    }

    #[test]
    fn character_desc_defaults_are_valid() {
        let d = CharacterControllerDesc::human(Vec3::new(0.0, 1.0, 0.0));
        assert!(d.validate().is_ok());
        assert!((d.total_height() - 1.8).abs() < 1e-5);
        let bad = d.clone().with_slopes(2.0, 0.5);
        assert!(bad.validate().is_err());
        let bad = d.clone().with_offset(0.0);
        assert!(bad.validate().is_err());
        let bad = CharacterControllerDesc { up: Vec3::ZERO, ..d.clone() };
        assert!(bad.validate().is_err());
        assert!(d.clone().with_step(0.4, 0.1).validate().is_ok());
        assert!(d.clone().with_snap_to_ground(0.0).validate().is_ok());
        assert!(d.with_jump_speed(0.0).validate().is_ok());
    }

    #[test]
    fn error_display_is_somewhat_informative() {
        assert!(format!("{}", PhysicsError::InvalidBody(BodyId(7))).contains('7'));
        assert!(format!("{}", PhysicsError::InvalidCharacter(CharacterId(3))).contains('3'));
        assert!(format!("{}", PhysicsError::InvalidShape("x")).contains("x"));
        assert!(format!("{}", PhysicsError::Unsupported("y")).contains("y"));
    }
}
