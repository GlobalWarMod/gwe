//! First-person player: input math, capsule physics (Rapier character controller)
//! and the player camera views.
//!
//! The movement math lives in free functions and [`PlayerController::apply`] takes
//! a [`PlayerPhysics`] backend, so everything (WASD relative to yaw, jump/gravity,
//! pitch clamp, view placement) is unit-testable without a GPU or a level. The
//! real backend is [`RapierPhysicsWorld`] over the level `level.cform` trimesh with
//! a [`ControllerMode::Full`] kinematic character controller (shape casts, wall
//! sliding, slope climbing, autostep, ground snapping).
//!
//! Coordinate convention: `yaw = 0` looks down `-Z`, `yaw` grows counter-clockwise
//! around `+Y` (so `yaw = +90 deg` looks down `-X`); `pitch > 0` looks up.

use std::f32::consts::PI;

use glam::Vec3;
use gwe_assets::AssetRoot;
use gwe_assets_xray::CformMesh;
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, ColliderShape, ControllerMode, PhysicsWorld,
    Vec3 as PVec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::{RenderView, ViewFocus, ViewId};

/// Height of the eyes above the feet (m).
pub const EYE_HEIGHT: f32 = 1.7;
/// Capsule half height (cylinder half length, without caps), m.
pub const CAPSULE_HALF_HEIGHT: f32 = 0.55;
/// Capsule radius (m).
pub const CAPSULE_RADIUS: f32 = 0.35;
/// Capsule-center height above the feet (`half_height + radius` = 0.90 m for the
/// human capsule; the same offset `gwe-headless::sim` uses for its agents).
pub const CAPSULE_CENTER: f32 = CAPSULE_HALF_HEIGHT + CAPSULE_RADIUS;
/// Far plane of the first-person play cameras (m): 700 m keeps the whole
/// visible part of a level while `R-1` culling cuts distant visuals; the
/// orbit camera (`animate_views`) keeps its `r * 12` far plane unless
/// `--view-far` overrides both.
pub const PLAY_VIEW_FAR_M: f32 = 700.0;

/// Tuning of the player controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerConfig {
    /// Walking speed (m/s).
    pub walk_speed: f32,
    /// Running speed while Shift is held (m/s).
    pub run_speed: f32,
    /// Downward gravity acceleration (negative, m/s^2).
    pub gravity: f32,
    /// Initial upward velocity of a jump (m/s).
    pub jump_speed: f32,
    /// Eye height above the feet (m).
    pub eye_height: f32,
    /// Capsule half height (m).
    pub capsule_half_height: f32,
    /// Capsule radius (m).
    pub capsule_radius: f32,
    /// Maximum climbable slope angle (degrees from horizontal).
    pub max_slope_deg: f32,
    /// Maximum ledge height stepped over automatically (m).
    pub max_step_height: f32,
    /// Ground-snap distance of the controller (m).
    pub snap_to_ground: f32,
    /// Mouse look sensitivity (radians per raw mouse unit).
    pub mouse_sensitivity: f32,
    /// Maximum absolute pitch (radians).
    pub max_pitch: f32,
    /// Vertical field of view of the first-person Primary view (degrees).
    pub fov_y_deg: f32,
    /// Initial yaw (radians).
    pub start_yaw: f32,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            walk_speed: 3.5,
            run_speed: 5.5,
            gravity: -14.0,
            jump_speed: 5.2,
            eye_height: EYE_HEIGHT,
            capsule_half_height: CAPSULE_HALF_HEIGHT,
            capsule_radius: CAPSULE_RADIUS,
            max_slope_deg: 48.0,
            max_step_height: 0.35,
            snap_to_ground: 0.35,
            mouse_sensitivity: 0.002,
            max_pitch: 85.0_f32.to_radians(),
            fov_y_deg: 68.0,
            start_yaw: 0.0,
        }
    }
}

impl PlayerConfig {
    /// Capsule-center height above the feet (`half_height + radius`).
    pub fn capsule_center_offset(&self) -> f32 {
        self.capsule_half_height + self.capsule_radius
    }
}

/// Player input of one frame: local movement axes (`forward`/`strafe` in `-1..=1`),
/// run modifier and jump requested this frame (edge-triggered by the app).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerInput {
    /// `+1` = forward (W), `-1` = backward (S).
    pub forward: f32,
    /// `+1` = right (D), `-1` = left (A).
    pub strafe: f32,
    /// Shift held: run speed.
    pub run: bool,
    /// Space pressed this frame.
    pub jump: bool,
}

impl PlayerInput {
    /// Builds the input from the held-key predicate (WASD + Shift) and the
    /// edge-triggered jump flag.
    pub fn from_state(held: impl Fn(gwe_platform::Key) -> bool, jump: bool) -> Self {
        use gwe_platform::Key;
        let axis = |positive: Key, negative: Key| -> f32 {
            (if held(positive) { 1.0 } else { 0.0 }) - (if held(negative) { 1.0 } else { 0.0 })
        };
        Self {
            forward: axis(Key::KeyW, Key::KeyS),
            strafe: axis(Key::KeyD, Key::KeyA),
            run: held(Key::ShiftLeft) || held(Key::ShiftRight),
            jump,
        }
    }
}

/// Player state: feet position (capsule bottom), velocity, look angles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Player {
    /// Feet position (capsule bottom) in world space.
    pub position: Vec3,
    /// Last applied velocity of the capsule center (m/s).
    pub velocity: Vec3,
    /// Yaw around `+Y` (radians); `0` looks down `-Z`.
    pub yaw: f32,
    /// Pitch (radians); positive looks up.
    pub pitch: f32,
    /// Whether the capsule rests on walkable ground after the last move.
    pub grounded: bool,
    /// Feet position at spawn (diagnostics).
    pub spawn: Vec3,
}

// ---------------------------------------------------------------------------
// Pure input / movement math
// ---------------------------------------------------------------------------

/// Forward direction on the XZ plane for `yaw` (`yaw = 0` -> `-Z`).
pub fn forward_xz(yaw: f32) -> Vec3 {
    Vec3::new(-yaw.sin(), 0.0, -yaw.cos())
}

/// Right direction on the XZ plane for `yaw` (`yaw = 0` -> `+X`).
pub fn right_xz(yaw: f32) -> Vec3 {
    Vec3::new(yaw.cos(), 0.0, -yaw.sin())
}

/// Full look direction including `pitch` (positive looks up).
pub fn look_dir(yaw: f32, pitch: f32) -> Vec3 {
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    Vec3::new(-sy * cp, sp, -cy * cp)
}

/// Wraps an angle to `(-PI, PI]`.
pub fn wrap_angle(mut angle: f32) -> f32 {
    let tau = 2.0 * PI;
    angle %= tau;
    if angle > PI {
        angle -= tau;
    } else if angle <= -PI {
        angle += tau;
    }
    angle
}

/// Clamps `pitch` to `[-max_pitch, max_pitch]`.
pub fn clamp_pitch(pitch: f32, max_pitch: f32) -> f32 {
    pitch.clamp(-max_pitch, max_pitch)
}

/// Applies a mouse delta (raw device units) to the look angles:
/// moving the mouse right turns right (yaw decreases), moving it down looks
/// down (pitch decreases); pitch is clamped to `[-max_pitch, max_pitch]`.
pub fn apply_mouse_look(
    yaw: f32,
    pitch: f32,
    dx: f32,
    dy: f32,
    sensitivity: f32,
    max_pitch: f32,
) -> (f32, f32) {
    let yaw = wrap_angle(yaw - dx * sensitivity);
    let pitch = clamp_pitch(pitch - dy * sensitivity, max_pitch);
    (yaw, pitch)
}

/// Horizontal desired velocity (m/s) from the local movement input relative to
/// `yaw`: forward/back along [`forward_xz`], strafe along [`right_xz`].
/// Diagonal input is normalized to the configured speed.
pub fn wish_velocity(yaw: f32, input: &PlayerInput, cfg: &PlayerConfig) -> Vec3 {
    let f = input.forward.clamp(-1.0, 1.0);
    let s = input.strafe.clamp(-1.0, 1.0);
    let dir = forward_xz(yaw) * f + right_xz(yaw) * s;
    let speed = if input.run { cfg.run_speed } else { cfg.walk_speed };
    let len_sq = dir.length_squared();
    if len_sq > 1.0 {
        dir * (speed / len_sq.sqrt())
    } else {
        dir * speed
    }
}

// ---------------------------------------------------------------------------
// Physics backend abstraction
// ---------------------------------------------------------------------------

/// Result of one character move resolved by the physics backend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoveOutcome {
    /// New capsule-center position (world space).
    pub position: Vec3,
    /// Velocity implied by the applied displacement (m/s).
    pub velocity: Vec3,
    /// Whether the capsule rests on walkable ground after the move.
    pub grounded: bool,
}

/// Minimal physics interface used by [`PlayerController::apply`]; implemented
/// by the Rapier backend below and by a simple ground-plane mock in tests.
pub trait PlayerPhysics {
    /// Moves the capsule by `desired_velocity` (m/s, horizontal + optional
    /// upward) for `dt` seconds; gravity is integrated by the backend.
    fn move_character(&mut self, desired_velocity: Vec3, dt: f32) -> Result<MoveOutcome, String>;
    /// Requests a jump; returns `false` when the character is not grounded.
    fn jump(&mut self) -> Result<bool, String>;
}

/// Pure player controller: holds the player state and the tuning, applies
/// input each frame through a [`PlayerPhysics`] backend.
#[derive(Clone, Debug)]
pub struct PlayerController {
    pub player: Player,
    pub cfg: PlayerConfig,
}

impl PlayerController {
    /// Creates a controller with the player standing at `spawn_feet`.
    pub fn new(spawn_feet: Vec3, cfg: PlayerConfig) -> Self {
        Self {
            player: Player {
                position: spawn_feet,
                velocity: Vec3::ZERO,
                yaw: cfg.start_yaw,
                pitch: 0.0,
                grounded: false,
                spawn: spawn_feet,
            },
            cfg,
        }
    }

    /// Applies a mouse look delta (raw device units) to yaw/pitch.
    pub fn look(&mut self, dx: f32, dy: f32) {
        let (yaw, pitch) = apply_mouse_look(
            self.player.yaw,
            self.player.pitch,
            dx,
            dy,
            self.cfg.mouse_sensitivity,
            self.cfg.max_pitch,
        );
        self.player.yaw = yaw;
        self.player.pitch = pitch;
    }

    /// Eye position of the first-person camera.
    pub fn eye(&self) -> Vec3 {
        self.player.position + Vec3::new(0.0, self.cfg.eye_height, 0.0)
    }

    /// Turns the view (yaw) toward a world point at eye level, clearing pitch.
    pub fn face_point(&mut self, target: Vec3) {
        let d = target - self.eye();
        if d.x.is_finite() && d.z.is_finite() && d.x * d.x + d.z * d.z > 1e-4 {
            // forward_xz(yaw) = (-sin yaw, 0, -cos yaw) must point along (dx, dz).
            self.player.yaw = (-d.x).atan2(-d.z);
            self.player.pitch = 0.0;
        }
    }

    /// Horizontal distance walked from the spawn point (m).
    pub fn distance_from_spawn(&self) -> f32 {
        let d = self.player.position - self.player.spawn;
        (d.x * d.x + d.z * d.z).sqrt()
    }

    /// Advances the player by one step: horizontal velocity from the input
    /// relative to yaw, jump on request (only when grounded) and gravity via
    /// the physics backend.
    pub fn apply(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        physics: &mut dyn PlayerPhysics,
    ) -> Result<MoveOutcome, String> {
        let _z = gwe_profiler::zone!("player/move");
        if !dt.is_finite() || dt <= 0.0 {
            return Err(format!("invalid player dt {dt}"));
        }
        let wanted = wish_velocity(self.player.yaw, input, &self.cfg);
        if input.jump {
            // Physics only jumps when grounded; airborne presses are ignored.
            let _ = physics.jump()?;
        }
        let outcome = physics.move_character(wanted, dt)?;
        let offset = self.cfg.capsule_center_offset();
        self.player.position =
            Vec3::new(outcome.position.x, outcome.position.y - offset, outcome.position.z);
        self.player.velocity = outcome.velocity;
        self.player.grounded = outcome.grounded;
        Ok(outcome)
    }

    /// One-line diagnostics for the run summary.
    pub fn summary_line(&self) -> String {
        format!(
            "feet ({:.2}, {:.2}, {:.2}) | yaw {:.1} deg pitch {:.1} deg | grounded {} | speed {:.2} m/s | moved {:.2} m | walk/run {:.1}/{:.1} m/s gravity {:.1} m/s^2 jump {:.1} m/s eye {:.2} m capsule {:.2} m",
            self.player.position.x,
            self.player.position.y,
            self.player.position.z,
            self.player.yaw.to_degrees(),
            self.player.pitch.to_degrees(),
            self.player.grounded,
            Vec3::new(self.player.velocity.x, 0.0, self.player.velocity.z).length(),
            self.distance_from_spawn(),
            self.cfg.walk_speed,
            self.cfg.run_speed,
            self.cfg.gravity,
            self.cfg.jump_speed,
            self.cfg.eye_height,
            2.0 * self.cfg.capsule_center_offset(),
        )
    }
}

// ---------------------------------------------------------------------------
// Camera views
// ---------------------------------------------------------------------------

/// Places the render views from the first-person camera: `Primary` sits at
/// `eye` looking along `yaw`/`pitch`, `ScopeLens` is a narrow magnified view
/// aligned with it and `RearView` looks back from just behind the eye.
pub fn apply_player_views(
    views: &mut [RenderView],
    eye: Vec3,
    yaw: f32,
    pitch: f32,
    fov_y_deg: f32,
    near: f32,
    far: f32,
) {
    let _z = gwe_profiler::zone!("player/views");
    let dir = look_dir(yaw, pitch);
    let fwd = forward_xz(yaw);
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::PRIMARY) {
        v.camera.position = eye;
        v.camera.target = eye + dir;
        v.camera.up = Vec3::Y;
        v.camera.fov_y_deg = fov_y_deg;
        v.camera.near = near;
        v.camera.far = far;
    }
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::SCOPE_LENS) {
        v.camera.position = eye + fwd * 0.25 + Vec3::Y * 0.02;
        v.camera.target = eye + fwd * 0.25 + dir * 100.0;
        v.camera.up = Vec3::Y;
        v.camera.fov_y_deg = 24.0;
        v.camera.near = near;
        v.camera.far = far;
    }
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::REAR_VIEW) {
        v.camera.position = eye + Vec3::Y * 0.35 - fwd * 0.6;
        v.camera.target = eye - fwd * 10.0;
        v.camera.up = Vec3::Y;
        v.camera.fov_y_deg = 70.0;
        v.camera.near = near;
        v.camera.far = far;
    }
}

// ---------------------------------------------------------------------------
// Rapier backend
// ---------------------------------------------------------------------------

#[inline]
fn to_p(v: Vec3) -> PVec3 {
    PVec3::new(v.x, v.y, v.z)
}

#[inline]
fn from_p(v: PVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// [`PlayerPhysics`] over a shared [`RapierPhysicsWorld`] and the player's
/// character handle (created by [`spawn_player`]).
pub struct RapierPlayerPhysics<'a> {
    pub world: &'a mut RapierPhysicsWorld,
    pub character: CharacterId,
}

impl PlayerPhysics for RapierPlayerPhysics<'_> {
    fn move_character(&mut self, desired_velocity: Vec3, dt: f32) -> Result<MoveOutcome, String> {
        let before = self.world.character_position(self.character).unwrap_or(PVec3::ZERO);
        let res = self
            .world
            .move_character(self.character, to_p(desired_velocity), dt)
            .map_err(|e| format!("move_character: {e}"))?;
        let after = self.world.character_position(self.character).unwrap_or(PVec3::new(
            before.x + res.translation.x,
            before.y + res.translation.y,
            before.z + res.translation.z,
        ));
        Ok(MoveOutcome {
            position: from_p(after),
            velocity: from_p(res.velocity),
            grounded: res.grounded,
        })
    }

    fn jump(&mut self) -> Result<bool, String> {
        self.world
            .jump_character(self.character)
            .map_err(|e| format!("jump_character: {e}"))
    }
}

/// Builds the level physics world for the player: reads/parses `level.cform`,
/// creates the static trimesh body and steps once so the broad phase sees it.
pub fn load_level_physics(
    root_path: &str,
    level: &str,
    cfg: &PlayerConfig,
) -> Result<RapierPhysicsWorld, String> {
    let _z = gwe_profiler::zone!("player/load_level");
    let root = AssetRoot::open(root_path).map_err(|e| format!("asset root: {e}"))?;
    let vpath = format!("levels/{level}/level.cform");
    let data = root
        .read(&vpath)
        .map_err(|e| format!("read {vpath}: {e}"))?;
    let mesh = CformMesh::parse(&data).map_err(|e| format!("parse {vpath}: {e}"))?;
    if mesh.vertices.is_empty() || mesh.faces.is_empty() {
        return Err(format!("cform '{vpath}' has no geometry"));
    }
    let mut remap = vec![u32::MAX; mesh.vertices.len()];
    let mut verts: Vec<PVec3> = Vec::with_capacity(mesh.vertices.len());
    let mut indices: Vec<[u32; 3]> = Vec::with_capacity(mesh.faces.len());
    for face in &mesh.faces {
        let mut tri = [0u32; 3];
        let mut ok = true;
        for (k, &vi) in face.v.iter().enumerate() {
            let Some(src) = mesh.vertices.get(vi as usize) else {
                ok = false;
                break;
            };
            if !(src[0].is_finite() && src[1].is_finite() && src[2].is_finite()) {
                ok = false;
                break;
            }
            let slot = &mut remap[vi as usize];
            if *slot == u32::MAX {
                *slot = verts.len() as u32;
                verts.push(PVec3::new(src[0], src[1], src[2]));
            }
            tri[k] = *slot;
        }
        if ok {
            indices.push(tri);
        }
    }
    if indices.is_empty() {
        return Err(format!("cform '{vpath}': no valid triangles"));
    }
    let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::trimesh(verts, indices))
                .with_material(0.9, 0.0),
        )
        .map_err(|e| format!("trimesh body rejected: {e}"))?;
    world.step(1.0 / 60.0);
    Ok(world)
}

/// Free horizontal room around a candidate capsule (like the sim's spawn
/// clearance probe): 8 directions at three heights, `radius + 0.1 m` required.
fn spawn_clearance_ok(world: &RapierPhysicsWorld, center: PVec3, cfg: &PlayerConfig) -> bool {
    let clearance = cfg.capsule_radius + 0.1;
    let probe = clearance + 0.25;
    let off = cfg.capsule_center_offset();
    let dy = off - cfg.capsule_radius;
    for k in 0..8 {
        let angle = k as f32 * std::f32::consts::TAU / 8.0;
        let dx = angle.cos();
        let dz = angle.sin();
        for h in [-dy, 0.0, dy] {
            let origin = PVec3::new(center.x + dx * probe, center.y + h, center.z + dz * probe);
            let hit = world.cast_ray(origin, PVec3::new(-dx, 0.0, -dz), probe);
            if hit.hit && hit.distance > probe - clearance {
                return false;
            }
        }
    }
    true
}

/// Finds a walkable spawn capsule center near the level focus.
///
/// Downward rays are cast from several heights (`0..=1 * radius` around the
/// focus height) on a ring grid around the focus XZ position. Every walkable
/// floor hit (`normal.y >= 0.75`) with head clearance and free horizontal room
/// is scored by `horizontal distance + 2 * |height gap|` to the focus centre;
/// the best one wins, so a deep pit straight below the focus loses against a
/// real floor near it. Falls back to any downward hit when no candidate has
/// full clearance.
pub fn find_spawn_center(
    world: &RapierPhysicsWorld,
    focus: ViewFocus,
    cfg: &PlayerConfig,
) -> Option<PVec3> {
    let offset = cfg.capsule_center_offset();
    let r = focus.radius.max(1.0);
    let center = focus.center;
    let starts = [0.0f32, 0.25, 0.5, -0.25, 1.0];
    let max_down = r * 6.0 + 50.0;
    let radii = [0.0f32, 1.5, 3.0, 5.0, 8.0, 12.0, 16.0, 24.0];
    let mut best_clear: Option<(f32, PVec3)> = None;
    let mut best_any: Option<(f32, PVec3)> = None;
    for &rad in &radii {
        let steps = if rad == 0.0 { 1 } else { 12 };
        for s in 0..steps {
            let ang = s as f32 * std::f32::consts::TAU / steps as f32;
            let x = center.x + rad * ang.cos();
            let z = center.z + rad * ang.sin();
            for k in starts {
                let origin = PVec3::new(x, center.y + r * k, z);
                let hit = world.cast_ray(origin, PVec3::new(0.0, -1.0, 0.0), max_down);
                if !hit.hit || hit.normal.y < 0.75 {
                    continue;
                }
                let c = PVec3::new(hit.point.x, hit.point.y + offset + 0.05, hit.point.z);
                let dx = c.x - center.x;
                let dz = c.z - center.z;
                let dy = (hit.point.y - center.y).abs();
                let score = (dx * dx + dz * dz).sqrt() + 2.0 * dy;
                if best_any.map_or(true, |(b, _)| score < b) {
                    best_any = Some((score, c));
                }
                // Head clearance: the capsule top plus a small margin must be free.
                let head = world.cast_ray(
                    PVec3::new(c.x, c.y + cfg.capsule_half_height, c.z),
                    PVec3::new(0.0, 1.0, 0.0),
                    cfg.capsule_radius + 0.15,
                );
                if head.hit {
                    continue;
                }
                if !spawn_clearance_ok(world, c, cfg) {
                    continue;
                }
                if best_clear.map_or(true, |(b, _)| score < b) {
                    best_clear = Some((score, c));
                }
            }
        }
    }
    best_clear.or(best_any).map(|(_, c)| c)
}

/// Player character controller inside the physics world.
pub struct PlayerSystem {
    pub controller: PlayerController,
    /// Handle of the player's character controller in the physics world.
    pub character: CharacterId,
    /// Backend of the standalone player world (when no shared sim world is used).
    own_world: Option<RapierPhysicsWorld>,
}

impl PlayerSystem {
    /// Creates the player in a freshly built standalone level physics world
    /// (`level.cform`), spawning on the floor near `focus`.
    pub fn new_standalone(
        root_path: &str,
        level: &str,
        cfg: PlayerConfig,
        focus: ViewFocus,
    ) -> Result<Self, String> {
        let mut world = load_level_physics(root_path, level, &cfg)?;
        let mut sys = spawn_player(&mut world, &cfg, focus)?;
        sys.own_world = Some(world);
        Ok(sys)
    }

    /// Creates the player inside an existing physics world (the `WorldSim`
    /// physics world, so player and NPC capsules share one level trimesh).
    pub fn new_shared(
        world: &mut RapierPhysicsWorld,
        cfg: PlayerConfig,
        focus: ViewFocus,
    ) -> Result<Self, String> {
        spawn_player(world, &cfg, focus)
    }

    /// Advances the player one step; `shared` is the `WorldSim` physics world
    /// when the player does not own its world.
    pub fn apply(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<MoveOutcome, String> {
        let character = self.character;
        match shared {
            Some(world) => {
                let mut back = RapierPlayerPhysics { world, character };
                self.controller.apply(input, dt, &mut back)
            }
            None => {
                let world = self
                    .own_world
                    .as_mut()
                    .ok_or_else(|| "player has no physics world".to_string())?;
                let mut back = RapierPlayerPhysics { world, character };
                self.controller.apply(input, dt, &mut back)
            }
        }
    }

    /// Places the render views from the player camera.
    pub fn apply_views(&self, views: &mut [RenderView], focus: ViewFocus) {
        let r = focus.radius.max(1.0);
        let near = (r * 0.002).max(0.05);
        let far = PLAY_VIEW_FAR_M;
        let p = &self.controller.player;
        apply_player_views(
            views,
            self.controller.eye(),
            p.yaw,
            p.pitch,
            self.controller.cfg.fov_y_deg,
            near,
            far,
        );
    }
}

/// Raycasts the floor near `focus`, creates the Rapier character controller
/// (capsule, `ControllerMode::Full`, slope/step/snap from `cfg`) and returns
/// the [`PlayerSystem`] bound to it.
pub fn spawn_player(
    world: &mut RapierPhysicsWorld,
    cfg: &PlayerConfig,
    focus: ViewFocus,
) -> Result<PlayerSystem, String> {
    let _z = gwe_profiler::zone!("player/spawn");
    let center = find_spawn_center(world, focus, cfg)
        .ok_or_else(|| format!("no walkable floor found near ({:.1}, {:.1}, {:.1})", focus.center.x, focus.center.y, focus.center.z))?;
    let mut desc = CharacterControllerDesc::human(center);
    desc.half_height = cfg.capsule_half_height;
    desc.radius = cfg.capsule_radius;
    desc.max_slope_climb_angle = cfg.max_slope_deg.to_radians();
    desc.min_slope_slide_angle = (cfg.max_slope_deg + 2.0).min(89.0).to_radians();
    desc.max_step_height = cfg.max_step_height;
    desc.min_step_width = cfg.capsule_radius;
    desc.snap_to_ground = cfg.snap_to_ground;
    desc.jump_speed = cfg.jump_speed;
    desc.gravity_scale = 1.0;
    desc.mode = ControllerMode::Full;
    let character = world
        .create_character(&desc)
        .map_err(|e| format!("create player character: {e}"))?;
    let offset = cfg.capsule_center_offset();
    let feet = Vec3::new(center.x, center.y - offset, center.z);
    Ok(PlayerSystem {
        controller: PlayerController::new(feet, *cfg),
        character,
        own_world: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_platform::Key;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn yaw_basis_forward_and_right() {
        let f = forward_xz(0.0);
        let r = right_xz(0.0);
        assert!(approx(f.x, 0.0, 1e-6) && approx(f.y, 0.0, 1e-6) && approx(f.z, -1.0, 1e-6));
        assert!(approx(r.x, 1.0, 1e-6) && approx(r.z, 0.0, 1e-6));
        // yaw = +90 deg: forward -X, right -Z.
        let f = forward_xz(std::f32::consts::FRAC_PI_2);
        let r = right_xz(std::f32::consts::FRAC_PI_2);
        assert!(approx(f.x, -1.0, 1e-6) && approx(f.z, 0.0, 1e-6));
        assert!(approx(r.x, 0.0, 1e-6) && approx(r.z, -1.0, 1e-6));
        // right == forward x up
        for deg in [0.0f32, 33.0, -71.0, 180.0] {
            let yaw = deg.to_radians();
            let cross = forward_xz(yaw).cross(Vec3::Y);
            let r = right_xz(yaw);
            assert!((cross - r).length() < 1e-5, "yaw {deg}: {cross:?} vs {r:?}");
        }
    }

    #[test]
    fn wish_velocity_follows_yaw_and_speeds() {
        let cfg = PlayerConfig::default();
        // Forward at yaw 0 -> -Z at walk speed.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                forward: 1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.x, 0.0, 1e-6) && approx(v.z, -cfg.walk_speed, 1e-5));
        // Strafe right at yaw 0 -> +X.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                strafe: 1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.x, cfg.walk_speed, 1e-5) && approx(v.z, 0.0, 1e-6));
        // Strafe left at yaw 0 -> -X.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                strafe: -1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.x, -cfg.walk_speed, 1e-5));
        // Yaw 90 deg: forward -> -X, strafe right -> -Z.
        let v = wish_velocity(
            std::f32::consts::FRAC_PI_2,
            &PlayerInput {
                forward: 1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.x, -cfg.walk_speed, 1e-5) && approx(v.z, 0.0, 1e-6));
        let v = wish_velocity(
            std::f32::consts::FRAC_PI_2,
            &PlayerInput {
                strafe: 1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.x, 0.0, 1e-6) && approx(v.z, -cfg.walk_speed, 1e-5));
        // Run speed with Shift.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                forward: 1.0,
                run: true,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.z, -cfg.run_speed, 1e-5));
        // Diagonal input is normalized to the speed, not sqrt(2) times it.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                forward: 1.0,
                strafe: 1.0,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.length(), cfg.walk_speed, 1e-5), "len {}", v.length());
        assert!(v.x > 0.0 && v.z < 0.0);
        // Opposite inputs cancel out.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                forward: 1.0,
                strafe: 0.0,
                ..Default::default()
            },
            &PlayerConfig {
                walk_speed: 0.0,
                ..cfg
            },
        );
        assert_eq!(v, Vec3::ZERO);
    }

    #[test]
    fn mouse_look_turns_right_down_and_clamps_pitch() {
        let cfg = PlayerConfig::default();
        let (yaw, pitch) = apply_mouse_look(
            0.0,
            0.0,
            100.0,
            0.0,
            cfg.mouse_sensitivity,
            cfg.max_pitch,
        );
        // Mouse right -> yaw decreases (turn right); pitch unchanged.
        assert!(approx(yaw, -100.0 * cfg.mouse_sensitivity, 1e-6));
        assert!(approx(pitch, 0.0, 1e-6));
        // Mouse down -> pitch decreases (look down).
        let (_, pitch) = apply_mouse_look(0.0, 0.0, 0.0, 50.0, cfg.mouse_sensitivity, cfg.max_pitch);
        assert!(approx(pitch, -50.0 * cfg.mouse_sensitivity, 1e-6));
        // Pitch clamps at +/- max_pitch.
        let (_, up) = apply_mouse_look(0.0, 0.0, 0.0, -100_000.0, cfg.mouse_sensitivity, cfg.max_pitch);
        assert!(approx(up, cfg.max_pitch, 1e-6));
        let (_, down) = apply_mouse_look(0.0, 0.0, 0.0, 100_000.0, cfg.mouse_sensitivity, cfg.max_pitch);
        assert!(approx(down, -cfg.max_pitch, 1e-6));
        assert!(clamp_pitch(10.0, 1.5) == 1.5 && clamp_pitch(-10.0, 1.5) == -1.5);
        // Yaw wraps into (-PI, PI].
        let (yaw, _) = apply_mouse_look(3.0, 0.0, -1000.0, 0.0, cfg.mouse_sensitivity, cfg.max_pitch);
        assert!((-PI..=PI).contains(&yaw), "yaw {yaw}");
        assert!(approx(yaw, wrap_angle(3.0 + 2.0), 1e-6));
    }

    #[test]
    fn input_from_held_keys() {
        let held = |k: Key| matches!(k, Key::KeyW | Key::ShiftLeft | Key::KeyA);
        let input = PlayerInput::from_state(held, true);
        assert_eq!(input.forward, 1.0);
        assert_eq!(input.strafe, -1.0);
        assert!(input.run);
        assert!(input.jump);
        let none = PlayerInput::from_state(|_| false, false);
        assert_eq!(none, PlayerInput::default());
    }

    /// Ground-plane physics mock: capsule center rests at `floor + center_offset`,
    /// free fall with `gravity`, jump sets the vertical velocity.
    struct MockPhysics {
        pos: Vec3,
        vy: f32,
        grounded: bool,
        gravity: f32,
        jump_speed: f32,
        floor_center: f32,
    }

    impl MockPhysics {
        fn new(center_y: f32, cfg: &PlayerConfig) -> Self {
            Self {
                pos: Vec3::new(0.0, center_y, 0.0),
                vy: 0.0,
                grounded: false,
                gravity: cfg.gravity,
                jump_speed: cfg.jump_speed,
                floor_center: center_y,
            }
        }
    }

    impl PlayerPhysics for MockPhysics {
        fn move_character(&mut self, desired_velocity: Vec3, dt: f32) -> Result<MoveOutcome, String> {
            let x = self.pos.x + desired_velocity.x * dt;
            let z = self.pos.z + desired_velocity.z * dt;
            // Gravity: standing resets the fall speed, airborne accelerates.
            if self.grounded && self.vy <= 0.0 {
                self.vy = 0.0;
            }
            self.vy += self.gravity * dt;
            let mut y = self.pos.y + self.vy * dt;
            self.grounded = false;
            if y <= self.floor_center {
                y = self.floor_center;
                self.vy = 0.0;
                self.grounded = true;
            }
            self.pos = Vec3::new(x, y, z);
            Ok(MoveOutcome {
                position: self.pos,
                velocity: Vec3::new(desired_velocity.x, self.vy, desired_velocity.z),
                grounded: self.grounded,
            })
        }

        fn jump(&mut self) -> Result<bool, String> {
            if !self.grounded {
                return Ok(false);
            }
            self.vy = self.jump_speed;
            self.grounded = false;
            Ok(true)
        }
    }

    fn settled_controller(cfg: PlayerConfig) -> (PlayerController, MockPhysics) {
        let floor_center = cfg.capsule_center_offset();
        let mut phys = MockPhysics::new(floor_center, &cfg);
        let spawn_feet = Vec3::new(0.0, floor_center - cfg.capsule_center_offset(), 0.0);
        let mut ctrl = PlayerController::new(spawn_feet, cfg);
        let dt = 1.0 / 60.0;
        for _ in 0..3 {
            ctrl.apply(&PlayerInput::default(), dt, &mut phys).unwrap();
        }
        assert!(ctrl.player.grounded, "player should settle on the floor");
        (ctrl, phys)
    }

    #[test]
    fn walks_forward_and_strafes_relative_to_yaw() {
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let dt = 1.0 / 60.0;
        let input = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        // 60 frames = 1 s of walking forward at yaw 0 -> -Z by walk_speed.
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        assert!(approx(ctrl.player.position.z, -cfg.walk_speed, 0.02), "z {}", ctrl.player.position.z);
        assert!(approx(ctrl.player.position.x, 0.0, 1e-5));
        assert!(approx(ctrl.player.position.y, 0.0, 1e-4), "feet y {}", ctrl.player.position.y);
        assert!(ctrl.player.grounded);
        assert!(approx(ctrl.distance_from_spawn(), cfg.walk_speed, 0.02));

        // Turn to yaw +90 deg: forward now walks toward -X.
        let (mut ctrl, mut phys) = settled_controller(cfg);
        ctrl.player.yaw = std::f32::consts::FRAC_PI_2;
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        assert!(approx(ctrl.player.position.x, -cfg.walk_speed, 0.02), "x {}", ctrl.player.position.x);
        assert!(approx(ctrl.player.position.z, 0.0, 0.02), "z {}", ctrl.player.position.z);

        // Strafe right at yaw 0 -> +X; with Shift -> run speed.
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let strafe_run = PlayerInput {
            strafe: 1.0,
            run: true,
            ..Default::default()
        };
        for _ in 0..60 {
            ctrl.apply(&strafe_run, dt, &mut phys).unwrap();
        }
        assert!(approx(ctrl.player.position.x, cfg.run_speed, 0.02), "x {}", ctrl.player.position.x);
        assert!(approx(ctrl.player.position.z, 0.0, 1e-5));
    }

    #[test]
    fn jump_leaves_the_ground_and_gravity_brings_it_back() {
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let dt = 1.0 / 60.0;
        // Jump: leaves the ground and rises.
        ctrl.apply(
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
            dt,
            &mut phys,
        )
        .unwrap();
        assert!(!ctrl.player.grounded, "must leave the ground after jump");
        let mut peak = 0.0f32;
        for _ in 0..20 {
            ctrl.apply(&PlayerInput::default(), dt, &mut phys).unwrap();
            peak = peak.max(ctrl.player.position.y);
        }
        // v^2 / (2 g) = 5.2^2 / 28 ~= 0.97 m.
        let expected_peak = cfg.jump_speed * cfg.jump_speed / (2.0 * cfg.gravity.abs());
        assert!(
            approx(peak, expected_peak, 0.12),
            "peak {peak} vs expected {expected_peak}"
        );
        // Airborne jump request is ignored (no double jump): gravity keeps
        // pulling the vertical velocity down and the player stays airborne.
        assert!(!ctrl.player.grounded);
        let vy_before = ctrl.player.velocity.y;
        ctrl.apply(
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
            dt,
            &mut phys,
        )
        .unwrap();
        assert!(!ctrl.player.grounded, "no double jump in mid-air");
        assert!(
            ctrl.player.velocity.y < vy_before,
            "airborne jump must not reset vertical velocity ({vy_before} -> {})",
            ctrl.player.velocity.y
        );
        // Gravity brings the player back to the floor.
        for _ in 0..120 {
            ctrl.apply(&PlayerInput::default(), dt, &mut phys).unwrap();
        }
        assert!(ctrl.player.grounded);
        assert!(approx(ctrl.player.position.y, 0.0, 1e-4), "feet y {}", ctrl.player.position.y);
    }

    #[test]
    fn views_follow_the_player_camera() {
        use gwe_render::default_views;
        let mut views = default_views((1280, 720));
        let eye = Vec3::new(10.0, 2.0, -3.0);
        let yaw = 35.0_f32.to_radians();
        let pitch = -12.0_f32.to_radians();
        apply_player_views(&mut views, eye, yaw, pitch, 68.0, 0.05, 500.0);
        let primary = views.iter().find(|v| v.id == ViewId::PRIMARY).unwrap();
        assert!((primary.camera.position - eye).length() < 1e-5);
        let want_target = eye + look_dir(yaw, pitch);
        assert!((primary.camera.target - want_target).length() < 1e-4);
        assert_eq!(primary.camera.up, Vec3::Y);
        assert_eq!(primary.camera.fov_y_deg, 68.0);
        assert_eq!(primary.camera.near, 0.05);
        assert_eq!(primary.camera.far, 500.0);
        // Scope lens sits in front of the eye and magnifies; rear view looks back.
        let scope = views.iter().find(|v| v.id == ViewId::SCOPE_LENS).unwrap();
        let to_scope = scope.camera.position - eye;
        assert!(to_scope.dot(forward_xz(yaw)) > 0.0);
        assert_eq!(scope.camera.fov_y_deg, 24.0);
        let rear = views.iter().find(|v| v.id == ViewId::REAR_VIEW).unwrap();
        let rear_dir = (rear.camera.target - rear.camera.position).normalize();
        assert!(rear_dir.dot(forward_xz(yaw)) < -0.9, "rear looks back: {rear_dir:?}");
        // Pitch up: look direction points up.
        assert!(look_dir(0.0, 1.0).y > 0.8);
    }

    /// Real-level smoke test helper (skipped when the game data install is
    /// absent): the player spawns on the floor, settles, walks in some
    /// direction and never falls through the level.
    fn real_level_player_stands_and_walks(level: &str, focus: ViewFocus) {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let cfg = PlayerConfig::default();
        let mut sys = PlayerSystem::new_standalone(ROOT, level, cfg, focus)
            .unwrap_or_else(|e| panic!("spawn player on {level}: {e}"));
        let dt = 1.0 / 60.0;
        for _ in 0..30 {
            sys.apply(&PlayerInput::default(), dt, None).unwrap();
        }
        let start = sys.controller.player.position;
        assert!(
            sys.controller.player.grounded,
            "player must stand on {level} floor (feet {start:?})"
        );
        assert!(
            start.y.is_finite() && start.x.is_finite() && start.z.is_finite(),
            "non-finite spawn on {level}: {start:?}"
        );
        // Walk one second in up to four directions; some of them may face a
        // wall right at the spawn point, at least one must be open.
        let mut moved_max = 0.0f32;
        for k in 0..4 {
            sys.controller.player.yaw = k as f32 * std::f32::consts::FRAC_PI_2;
            let before = sys.controller.player.position;
            let walked = PlayerInput {
                forward: 1.0,
                ..Default::default()
            };
            for _ in 0..60 {
                sys.apply(&walked, dt, None).unwrap();
            }
            let after = sys.controller.player.position;
            assert!(after.y.is_finite(), "non-finite feet on {level}");
            assert!(
                after.y > start.y - 1.0,
                "player fell through on {level}: y {} -> {}",
                start.y,
                after.y
            );
            let moved = ((after.x - before.x).powi(2) + (after.z - before.z).powi(2)).sqrt();
            moved_max = moved_max.max(moved);
        }
        assert!(
            moved_max > 0.5,
            "player did not walk on {level} (best {moved_max} m in 1 s)"
        );
    }

    #[test]
    fn real_level_labx8_player_stands_and_walks() {
        // Level focus of labx8 (cform AABB centre, see the level load report).
        let focus = ViewFocus {
            center: Vec3::new(-81.4, -7.4, 85.8),
            radius: 60.3,
        };
        real_level_player_stands_and_walks("labx8", focus);
    }

    #[test]
    fn real_level_factory_player_stands_and_walks() {
        // Level focus of factory (cform AABB centre, see the level load report).
        let focus = ViewFocus {
            center: Vec3::new(-23.0, -11.4, 0.0),
            radius: 450.0,
        };
        real_level_player_stands_and_walks("factory", focus);
    }
}
