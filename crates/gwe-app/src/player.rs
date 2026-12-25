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
//! Movement model: the horizontal (XZ) velocity is a state kept in
//! [`Player::horizontal_velocity`]. On the ground it is accelerated toward the
//! input (`ground_accel`, m/s^2) and slowed by `ground_friction` when there is
//! no input; in the air there is no friction, so a jump keeps the horizontal
//! momentum and the input only steers it with a fraction of the acceleration
//! (`air_control`). After each move the state is reconciled with the
//! displacement the controller actually applied, so sliding along a wall keeps
//! the tangential speed and running straight into it does not accumulate speed
//! into the obstacle.
//!
//! Coordinate convention: `yaw = 0` looks down `-Z`, `yaw` grows counter-clockwise
//! around `+Y` (so `yaw = +90 deg` looks down `-X`); `pitch > 0` looks up.

use std::f32::consts::PI;
use std::path::Path;

use glam::Vec3;
use gwe_assets::AssetRoot;
use gwe_assets_xray::CformMesh;
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, CharacterState, ColliderShape, ControllerMode,
    PhysicsWorld, Vec3 as PVec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::{RenderView, ViewFocus, ViewId};

use crate::player_clock::FixedClock;
use crate::player_step::{self, StepQuery};

/// Baseline walking speed of the actor (m/s). `actor.ltx` stores only the
/// relative multipliers (`run_coef`, `sprint_koef`, ...) and the acceleration
/// (`walk_accel`), not absolute speeds, so the walk speed is GWE's constant and
/// the run/sprint speeds are derived from it with the `actor.ltx` coefficients.
pub const ACTOR_BASE_WALK_SPEED: f32 = 3.5;
/// X-Ray world gravity magnitude (m/s^2): `xrPhysics/Physics.cpp`
/// `default_world_gravity = 2 * 9.81`. Used for the player in both the
/// standalone player world and the shared `--sim` world (whose own gravity is
/// 9.81; the player controller scales it to this value).
pub const XRAY_GRAVITY: f32 = 19.62;
/// X-Ray actor jump take-off velocity (m/s): `actor.ltx` `jump_speed = 6`.
/// With [`XRAY_GRAVITY`] this gives a 0.92 m apex and 0.61 s of airtime.
pub const XRAY_JUMP_SPEED: f32 = 6.0;
/// Jump input buffer / coyote window (s): a jump pressed shortly before landing
/// fires on the first grounded tick instead of being swallowed.
pub const JUMP_BUFFER_SECS: f32 = 0.15;
/// Default vertical speed cap of the step assist (m/s): climbing and stepping
/// down keep the capsule's vertical motion within this rate (`3.4 / 60` =
/// 0.057 m per 60 Hz tick), so the eye rises/descends smoothly instead of
/// popping onto a curb in one frame — and the horizontal speed is never held
/// back for the rise (see `crate::player_step`).
pub const DEFAULT_STEP_RISE_SPEED: f32 = 3.4;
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

/// Skin gap kept by the kinematic character controller between the capsule and
/// obstacles (m): Rapier stops the capsule this far from walls/floors, so the
/// player rests `radius + offset` away from a wall and does not stick to
/// trimesh seams.
pub const PLAYER_CONTROLLER_OFFSET: f32 = 0.02;

/// Tuning of the player controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerConfig {
    /// Walking speed (m/s).
    pub walk_speed: f32,
    /// Running speed while the run modifier is held (m/s): X-Ray
    /// `walk_speed * run_coef` (`actor.ltx` `run_coef = 1.9`).
    pub run_speed: f32,
    /// Sprint speed (m/s): X-Ray `walk_speed * sprint_koef`
    /// (`actor.ltx` `sprint_koef = 2.2`). Parsed and stored for the sprint
    /// modifier; the input map currently binds Shift to the run speed.
    pub sprint_speed: f32,
    /// Ground acceleration toward the wish velocity (m/s^2): `actor.ltx`
    /// `walk_accel = 18` / default 45.
    pub ground_accel: f32,
    /// Ground friction (deceleration without input, m/s^2).
    pub ground_friction: f32,
    /// Air control as a fraction of [`Self::ground_accel`]: how much the
    /// horizontal velocity can still be steered while airborne
    /// (`actor.ltx` `air_control_param = 0.02`).
    pub air_control: f32,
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
    /// Vertical speed cap of the step assist (m/s): climbing lifts the capsule
    /// by at most `step_rise_speed * dt` per tick and stepping down descends
    /// at the same rate, so the eye rises/descends smoothly onto curbs and
    /// stairs instead of popping up in one frame.
    pub step_rise_speed: f32,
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
            // Fallback values used when `actor.ltx` is missing: GWE's previous
            // movement tuning plus the X-Ray engine constants (gravity 19.62,
            // jump speed 6); `from_actor_ltx` overrides the actor values.
            walk_speed: ACTOR_BASE_WALK_SPEED,
            run_speed: 5.5,
            sprint_speed: 5.5,
            ground_accel: 45.0,
            ground_friction: 35.0,
            air_control: 0.2,
            gravity: -XRAY_GRAVITY,
            jump_speed: XRAY_JUMP_SPEED,
            eye_height: EYE_HEIGHT,
            capsule_half_height: CAPSULE_HALF_HEIGHT,
            capsule_radius: CAPSULE_RADIUS,
            max_slope_deg: 48.0,
            max_step_height: 0.35,
            step_rise_speed: DEFAULT_STEP_RISE_SPEED,
            snap_to_ground: 0.25,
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

    /// Builds the player tuning from a `gamedata/configs/creatures/actor.ltx`
    /// text ([`Self::from_actor_ltx`]) found under `root`; falls back to
    /// [`Self::default`] when the file is missing.
    pub fn from_root(root: &str) -> Self {
        let path = Path::new(root)
            .join("gamedata")
            .join("configs")
            .join("creatures")
            .join("actor.ltx");
        match std::fs::read(&path) {
            Ok(bytes) => Self::from_actor_ltx(&String::from_utf8_lossy(&bytes)),
            Err(_) => Self::default(),
        }
    }

    /// Parses the `[actor]` section of `actor.ltx` into the tuning.
    ///
    /// Read values:
    /// * `jump_speed` -> [`Self::jump_speed`] (6 m/s);
    /// * `walk_accel` -> [`Self::ground_accel`] (18 m/s^2);
    /// * `air_control_param` -> [`Self::air_control`] (0.02);
    /// * `run_coef` -> [`Self::run_speed`] = `walk_speed * run_coef` (1.9);
    /// * `sprint_koef` -> [`Self::sprint_speed`] = `walk_speed * sprint_koef` (2.2).
    ///
    /// Gravity is not in `actor.ltx`: it is the X-Ray engine constant
    /// [`XRAY_GRAVITY`] (19.62 m/s^2) kept by [`Self::default`]. Keys that are
    /// missing or malformed keep their default.
    pub fn from_actor_ltx(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut in_actor = false;
        let mut run_coef: Option<f32> = None;
        let mut sprint_koef: Option<f32> = None;
        for raw in text.lines() {
            let line = raw.split(';').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                let name = line
                    .trim_start_matches('[')
                    .split(']')
                    .next()
                    .unwrap_or("")
                    .trim();
                in_actor = name.eq_ignore_ascii_case("actor");
                continue;
            }
            if !in_actor {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.split(',').next().unwrap_or("").trim();
            let Ok(num) = value.parse::<f32>() else {
                continue;
            };
            if !num.is_finite() {
                continue;
            }
            match key.as_str() {
                "jump_speed" if num > 0.0 => cfg.jump_speed = num,
                "walk_accel" if num > 0.0 => cfg.ground_accel = num,
                "air_control_param" if num >= 0.0 => cfg.air_control = num,
                "run_coef" if num > 0.0 => run_coef = Some(num),
                "sprint_koef" if num > 0.0 => sprint_koef = Some(num),
                _ => {}
            }
        }
        if let Some(k) = run_coef {
            cfg.run_speed = cfg.walk_speed * k;
        }
        if let Some(k) = sprint_koef {
            cfg.sprint_speed = cfg.walk_speed * k;
        }
        cfg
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
    /// edge-triggered jump flag (used by the movement unit tests; the app
    /// itself builds `PlayerInput` from `gwe-input` action state).
    #[allow(dead_code)]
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
    /// Horizontal (XZ, `y == 0`) velocity state (m/s). It is accelerated toward
    /// the wish velocity on the ground, kept across a jump (air control only
    /// steers it slightly) and reconciled with the displacement the physics
    /// backend actually applied (wall sliding, ceiling, floor).
    pub horizontal_velocity: Vec3,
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

/// Horizontal (XZ) part of `v` (`y` is zeroed).
pub fn horizontal_part(v: Vec3) -> Vec3 {
    Vec3::new(v.x, 0.0, v.z)
}

/// Accelerates the horizontal velocity `vel` toward `wish` at `accel` m/s^2
/// without ever overshooting `wish` (ground acceleration / turning).
pub fn accelerate_toward(vel: Vec3, wish: Vec3, accel: f32, dt: f32) -> Vec3 {
    let delta = wish - vel;
    let step = (accel * dt).max(0.0);
    let len = delta.length();
    if len <= step || len <= 1.0e-6 {
        wish
    } else {
        vel + delta * (step / len)
    }
}

/// Ground friction: linear speed loss of `friction` m/s^2, never reversing.
pub fn apply_friction(vel: Vec3, friction: f32, dt: f32) -> Vec3 {
    let speed = vel.length();
    let drop = (friction * dt).max(0.0);
    if speed <= drop || speed <= 1.0e-6 {
        Vec3::ZERO
    } else {
        vel * ((speed - drop) / speed)
    }
}

/// Air control: adds at most `air_accel * dt` along the wish direction per
/// step, only while the velocity along it is below the wish speed. Existing
/// horizontal momentum is never reduced (there is no air friction), so
/// releasing the keys in mid-air keeps the horizontal velocity.
pub fn accelerate_air(vel: Vec3, wish: Vec3, air_accel: f32, dt: f32) -> Vec3 {
    let wish_speed = wish.length();
    if wish_speed <= 1.0e-6 || air_accel <= 0.0 || dt <= 0.0 {
        return vel;
    }
    let dir = wish / wish_speed;
    let add = wish_speed - vel.dot(dir);
    if add <= 0.0 {
        return vel;
    }
    let step = (air_accel * dt).min(add);
    vel + dir * step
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

    /// Vertical downward probe (world geometry only, other character capsules
    /// ignored): height of the highest surface at or below `origin` within
    /// `max_distance`, `None` when nothing is hit. Used by the step assist;
    /// backends without ray queries keep the default `None` (no step assist).
    fn surface_below(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
        let _ = (origin, max_distance);
        None
    }

    /// Vertical upward probe from `origin` (world geometry only): distance to
    /// the first obstacle within `max_distance`, `None` when clear.
    fn obstacle_above(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
        let _ = (origin, max_distance);
        None
    }

    /// Repositions the capsule centre directly (step assist): the next move
    /// starts from `center` with the character grounded. Backends without
    /// support return an error and the step assist is skipped.
    fn place_center(&mut self, center: Vec3, grounded: bool) -> Result<(), String> {
        let _ = (center, grounded);
        Err("step assist is not supported by this physics backend".to_string())
    }
}

/// Pure player controller: holds the player state and the tuning, applies
/// input each step through a [`PlayerPhysics`] backend.
#[derive(Clone, Debug)]
pub struct PlayerController {
    pub player: Player,
    pub cfg: PlayerConfig,
    /// Feet position before the last [`Self::apply`] step: the render camera
    /// interpolates between this and [`Player::position`].
    pub prev_position: Vec3,
    /// Remaining jump buffer time (s): a jump pressed while airborne (or while
    /// the grounded flag flickered) fires on the first grounded tick.
    jump_buffer: f32,
}

impl PlayerController {
    /// Creates a controller with the player standing at `spawn_feet`.
    pub fn new(spawn_feet: Vec3, cfg: PlayerConfig) -> Self {
        Self {
            player: Player {
                position: spawn_feet,
                velocity: Vec3::ZERO,
                horizontal_velocity: Vec3::ZERO,
                yaw: cfg.start_yaw,
                pitch: 0.0,
                grounded: false,
                spawn: spawn_feet,
            },
            cfg,
            prev_position: spawn_feet,
            jump_buffer: 0.0,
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

    /// Eye position of the first-person camera (physics state).
    pub fn eye(&self) -> Vec3 {
        self.player.position + Vec3::new(0.0, self.cfg.eye_height, 0.0)
    }

    /// Eye position of the render camera: the step start and end feet
    /// positions interpolated with `alpha` (`0..=1`, from
    /// [`crate::player_clock::FixedClock::alpha`]), so the 60 Hz physics state
    /// renders smoothly at any frame rate instead of juddering at 400+ FPS.
    pub fn interpolated_eye(&self, alpha: f32) -> Vec3 {
        let a = alpha.clamp(0.0, 1.0);
        self.prev_position.lerp(self.player.position, a)
            + Vec3::new(0.0, self.cfg.eye_height, 0.0)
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

    /// Advances the player by one fixed step: the stored horizontal velocity
    /// is accelerated toward the input (on the ground), kept with limited air
    /// control (in the air) or slowed by friction (no input on the ground),
    /// then the jump request, gravity and collision resolution are delegated to
    /// the physics backend. The stored horizontal velocity is reconciled with
    /// the displacement actually applied, so running into a wall does not
    /// accumulate speed into it while sliding along it keeps the tangential
    /// speed.
    ///
    /// A jump pressed slightly before landing is buffered for
    /// [`JUMP_BUFFER_SECS`] instead of being swallowed by an airborne tick.
    /// While walking on the ground, the step assist ([`crate::player_step`])
    /// pre-lifts the capsule ahead of a low curb or stair within the per-tick
    /// vertical budget (`step_rise_speed * dt`), so the controller move is not
    /// blocked and the horizontal speed is kept; a blocked move still gets the
    /// corner-arc fallback, and a step-down (the controller's single-tick
    /// ground snap) is rate-limited to the same budget.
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
        let was_grounded = self.player.grounded;
        let wish = horizontal_part(wish_velocity(self.player.yaw, input, &self.cfg));
        let mut hv = horizontal_part(self.player.horizontal_velocity);
        if was_grounded {
            hv = if wish.length_squared() > 1.0e-8 {
                accelerate_toward(hv, wish, self.cfg.ground_accel, dt)
            } else {
                apply_friction(hv, self.cfg.ground_friction, dt)
            };
        } else {
            let air_accel = self.cfg.air_control * self.cfg.ground_accel;
            hv = accelerate_air(hv, wish, air_accel, dt);
        }
        // Jump with a short input buffer: the request is remembered for
        // `JUMP_BUFFER_SECS` and tried on every tick, so a press on a
        // non-grounded frame (or one tick before landing) still jumps; the
        // backend refuses an airborne jump, so there is no double jump.
        if input.jump {
            self.jump_buffer = JUMP_BUFFER_SECS;
        }
        let mut jumped = false;
        if self.jump_buffer > 0.0 {
            if physics.jump()? {
                self.jump_buffer = 0.0;
                jumped = true;
            } else {
                self.jump_buffer = (self.jump_buffer - dt).max(0.0);
            }
        }
        let offset = self.cfg.capsule_center_offset();
        self.prev_position = self.player.position;
        let before_center = self.player.position + Vec3::new(0.0, offset, 0.0);
        let adv = hv.length() * dt;
        let dir = hv.normalize_or_zero();
        let rise_budget = (self.cfg.step_rise_speed * dt).max(0.0);
        let assist_on = was_grounded
            && !jumped
            && self.cfg.max_step_height > 0.0
            && adv > 1.0e-4
            && rise_budget > 0.0;
        // ---- step assist: latest-start lift ahead of a curb / stair ----------
        // The capsule is raised *before* the controller move so the controller
        // never meets the riser: the horizontal advance is kept while the
        // capsule rises onto the step. The same probe reports how far the
        // capsule may descend this tick without cutting into a step edge
        // behind it (rolling off the curb on the bottom-sphere arc).
        let mut start_center = before_center;
        let mut pre_lift = 0.0f32;
        let mut max_drop = f32::INFINITY;
        let mut supported = false;
        let mut step_ahead = false;
        if assist_on {
            let query = StepQuery {
                center: before_center,
                dir,
                advance: adv,
                plan_advance: adv.max(wish.length() * dt),
                half_height: self.cfg.capsule_half_height,
                radius: self.cfg.capsule_radius,
                feet_y: self.player.position.y,
                max_step_height: self.cfg.max_step_height,
                max_rise: rise_budget,
                clearance: PLAYER_CONTROLLER_OFFSET,
            };
            if let Some(a) = player_step::step_assist(physics, &query) {
                max_drop = a.max_drop;
                supported = a.supported;
                step_ahead = a.step;
                if a.lift > 1.0e-4 {
                    let lifted = before_center + Vec3::new(0.0, a.lift, 0.0);
                    if physics.place_center(lifted, true).is_ok() {
                        pre_lift = a.lift;
                        start_center = lifted;
                    }
                }
            }
        }
        let mut outcome = physics.move_character(hv, dt)?;
        // ---- step assist over curbs and stairs (controller was blocked) ------
        let mut stepped = false;
        if assist_on {
            let applied_along = horizontal_part(outcome.position - start_center).dot(dir);
            if applied_along < 0.8 * adv {
                let center_after = outcome.position;
                let remaining = adv - applied_along.clamp(0.0, adv);
                // The smoothness budget is the *total* rise of this tick: the
                // capsule controller may already have lifted the capsule along
                // a climbable corner arc before the assist adds its part.
                let kcc_rise = (center_after.y - start_center.y).max(0.0);
                let max_rise = (rise_budget - pre_lift - kcc_rise).max(0.0);
                let query = StepQuery {
                    center: center_after,
                    dir,
                    advance: remaining,
                    plan_advance: remaining,
                    half_height: self.cfg.capsule_half_height,
                    radius: self.cfg.capsule_radius,
                    feet_y: center_after.y - offset,
                    max_step_height: self.cfg.max_step_height,
                    max_rise,
                    clearance: PLAYER_CONTROLLER_OFFSET,
                };
                if let Some(move_vec) = player_step::step_translation(physics, &query) {
                    let center_new = center_after + move_vec;
                    if physics.place_center(center_new, true).is_ok() {
                        outcome = MoveOutcome {
                            position: center_new,
                            velocity: (center_new - before_center) / dt,
                            grounded: true,
                        };
                        stepped = true;
                    }
                }
            }
        }
        // ---- keep the rise within the per-tick vertical budget ----------------
        // The controller may add its own corner slide on top of the pre-lift.
        if assist_on
            && (pre_lift > 0.0 || step_ahead)
            && outcome.position.y - before_center.y > rise_budget
        {
            let mut c = outcome.position;
            c.y = before_center.y + rise_budget;
            if physics.place_center(c, true).is_ok() {
                outcome = MoveOutcome {
                    position: c,
                    velocity: (c - before_center) / dt,
                    grounded: outcome.grounded,
                };
            }
        }
        // ---- smooth step-down ------------------------------------------------
        // The controller snaps the capsule down in a single tick off a curb or
        // stair (up to `snap_to_ground`); limit that drop to the same per-tick
        // vertical budget as the climb and keep rolling down the bottom-sphere
        // arc behind a step edge, so stepping off is as smooth as stepping up.
        if assist_on && pre_lift <= 0.0 && !stepped {
            let down = start_center.y - outcome.position.y;
            let limit = rise_budget.min(max_drop).max(0.0);
            let mut center = outcome.position;
            let mut moved = false;
            let used_down;
            if down > limit + 1.0e-5 {
                center.y = start_center.y - limit;
                moved = true;
                used_down = limit;
            } else {
                used_down = down.max(0.0);
            }
            let left = (limit - used_down).max(0.0);
            if left > 1.0e-4 {
                // Floating above the ground (the controller did not snap):
                // follow the ground down at the remaining descent budget.
                let feet = center.y - offset;
                let follow = self.cfg.max_step_height + self.cfg.snap_to_ground;
                if let Some(ground) = physics.surface_below(center, offset + follow + 0.05) {
                    let gap = feet - (ground + offset);
                    if gap > 1.0e-3 && gap <= follow {
                        let drop = gap.min(left);
                        if drop > 1.0e-4 {
                            center.y -= drop;
                            moved = true;
                        }
                    }
                }
            }
            if moved {
                if physics.place_center(center, true).is_ok() {
                    outcome = MoveOutcome {
                        position: center,
                        velocity: (center - before_center) / dt,
                        grounded: true,
                    };
                }
            }
        }
        if pre_lift > 0.0 || (assist_on && supported && !stepped) {
            // The assist holds the capsule at the step height (or on the edge
            // arc): keep treating it as grounded while the controller has no
            // contact yet.
            outcome.grounded = true;
        }
        self.player.position =
            Vec3::new(outcome.position.x, outcome.position.y - offset, outcome.position.z);
        self.player.velocity = outcome.velocity;
        self.player.grounded = outcome.grounded;
        if stepped {
            // The step assist carried the capsule over the ledge: keep the
            // intended horizontal speed instead of the blocked controller's.
            self.player.horizontal_velocity = hv;
        } else {
            // Reconcile the state with what the controller actually did: a wall
            // removes the into-wall component, a slope or a slide keeps the
            // tangential part, free flight reproduces `hv` exactly.
            let applied = (outcome.position - before_center) / dt;
            self.player.horizontal_velocity = horizontal_part(applied);
        }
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

    fn surface_below(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
        // `cast_ray_world` ignores the character capsules so a nearby NPC never
        // hides the terrain under a step probe.
        let hit = self
            .world
            .cast_ray_world(to_p(origin), PVec3::new(0.0, -1.0, 0.0), max_distance);
        hit.hit.then_some(hit.point.y)
    }

    fn obstacle_above(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
        let hit = self
            .world
            .cast_ray_world(to_p(origin), PVec3::new(0.0, 1.0, 0.0), max_distance);
        hit.hit.then_some(hit.distance)
    }

    fn place_center(&mut self, center: Vec3, grounded: bool) -> Result<(), String> {
        let state = CharacterState {
            position: to_p(center),
            vertical_velocity: 0.0,
            grounded,
        };
        self.world
            .set_character_state(self.character, &state)
            .map_err(|e| format!("set_character_state: {e}"))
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
    /// Fixed 60 Hz accumulator of the player step.
    clock: FixedClock,
    /// Render interpolation factor (`0..=1`) between the previous and the
    /// current physics position.
    alpha: f32,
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

    /// Advances the player by exactly one physics step; `shared` is the
    /// `WorldSim` physics world when the player does not own its world. A
    /// single step renders without interpolation (`alpha = 1`).
    pub fn apply(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<MoveOutcome, String> {
        let out = self.apply_once(input, dt, shared)?;
        self.clock.reset();
        self.alpha = 1.0;
        Ok(out)
    }

    /// Windowed frame: feeds `frame_dt` real seconds into the fixed-step clock
    /// and runs one `1/60 s` physics step per due step (at most
    /// [`crate::player_clock::MAX_STEPS_PER_FRAME`]; surplus time of a hitch is
    /// dropped), then stores the render interpolation factor for
    /// [`Self::apply_views`].
    ///
    /// The edge-triggered jump flag belongs to the frame, so only the first
    /// step of the frame sees it. While `paused` nothing is stepped and the
    /// interpolation factor stays frozen. Returns the number of steps run.
    pub fn apply_frame(
        &mut self,
        input: &PlayerInput,
        frame_dt: f32,
        paused: bool,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<usize, String> {
        let steps = self.clock.advance(frame_dt, paused);
        for i in 0..steps {
            let step_input = if i == 0 {
                *input
            } else {
                PlayerInput {
                    jump: false,
                    ..*input
                }
            };
            self.apply_once(&step_input, crate::player_clock::FIXED_DT, shared.as_deref_mut())?;
        }
        if !paused {
            self.alpha = self.clock.alpha();
        }
        Ok(steps as usize)
    }

    /// Render interpolation factor between the previous and the current
    /// physics positions (`0..1`).
    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Eye position of the render camera: the last two fixed physics positions
    /// interpolated with [`Self::alpha`], so the 60 Hz physics state renders
    /// smoothly at any frame rate.
    pub fn render_eye(&self) -> Vec3 {
        self.controller.interpolated_eye(self.alpha())
    }

    /// One physics step of `dt` seconds (see [`PlayerController::apply`]).
    fn apply_once(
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

    /// Places the render views from the player camera (interpolated eye).
    pub fn apply_views(&self, views: &mut [RenderView], _focus: ViewFocus) {
        // Fixed small near plane (X-Ray uses 0.05 m). Scaling it with the view
        // focus radius (was `max(r*0.002, 0.05)` -> ~0.6-0.9 m on 600 m levels)
        // clipped walls/objects closer than that, so geometry visibly
        // "intersected the camera".
        let near = 0.05;
        let far = PLAY_VIEW_FAR_M;
        let p = &self.controller.player;
        apply_player_views(
            views,
            self.render_eye(),
            p.yaw,
            p.pitch,
            self.controller.cfg.fov_y_deg,
            near,
            far,
        );
    }
}

/// Builds the player character-controller descriptor from the tuning.
///
/// `center` is the **capsule center** in world space (feet +
/// [`PlayerConfig::capsule_center_offset`]); the controller, the shape casts and
/// the reported positions all work in capsule-center coordinates, while
/// [`Player::position`] stays on the feet.
///
/// KCC parameters (Rapier `KinematicCharacterController`):
/// * `offset = 0.02` m skin gap: the capsule rests/stopped `radius + offset`
///   away from walls and floors without sticking to trimesh seams;
/// * `snap_to_ground` from `cfg` (0.25 m): keeps the capsule glued to stairs
///   and slopes while walking down (a 0.25 m riser at run speed would drop
///   ~0.2 m in one 60 Hz tick; [`PlayerController::apply`] rate-limits that
///   drop to the step vertical budget), disabled while rising (jump);
/// * Rapier's autostep is **disabled** (`max_step_height = 0`, autostep off):
///   it lifts the capsule in one move and advances it horizontally by at most
///   one tick's movement (0.06 m) while the landing probe needs `min_width`
///   ~ capsule radius, so it lifted and dropped the capsule in front of every
///   curb and rejected stair treads. The step-up is done by the terrain-profile
///   assist in [`crate::player_step`] instead;
/// * slopes: climb up to `max_slope_deg` (48 deg), slide down above
///   `max_slope_deg + 2` deg;
/// * `slide` on (wall sliding), `up = +Y`; `gravity_scale` is set by
///   [`spawn_player`] so the character always falls with [`XRAY_GRAVITY`]
///   even in the shared `--sim` world (whose gravity is 9.81 m/s^2).
pub fn player_character_desc(cfg: &PlayerConfig, center: PVec3) -> CharacterControllerDesc {
    let mut desc = CharacterControllerDesc::human(center);
    desc.half_height = cfg.capsule_half_height;
    desc.radius = cfg.capsule_radius;
    desc.max_slope_climb_angle = cfg.max_slope_deg.to_radians();
    desc.min_slope_slide_angle = (cfg.max_slope_deg + 2.0).min(89.0).to_radians();
    // Rapier autostep off (see the doc comment above): `crate::player_step`
    // climbs steps smoothly instead.
    desc.max_step_height = 0.0;
    desc.min_step_width = 0.0;
    desc.snap_to_ground = cfg.snap_to_ground;
    desc.offset = PLAYER_CONTROLLER_OFFSET;
    desc.slide = true;
    desc.step_on_dynamic = false;
    desc.jump_speed = cfg.jump_speed;
    desc.gravity_scale = 1.0;
    desc.mode = ControllerMode::Full;
    desc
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
    let mut desc = player_character_desc(cfg, center);
    // The player always falls with the X-Ray gravity (19.62 m/s^2): in the
    // shared `--sim` world the world gravity is 9.81 (NPC simulation), so scale
    // it up for the player character.
    let world_g = world.gravity().y;
    if world_g < -1.0e-3 {
        desc.gravity_scale = cfg.gravity / world_g;
    }
    let character = world
        .create_character(&desc)
        .map_err(|e| format!("create player character: {e}"))?;
    let offset = cfg.capsule_center_offset();
    let feet = Vec3::new(center.x, center.y - offset, center.z);
    Ok(PlayerSystem {
        controller: PlayerController::new(feet, *cfg),
        character,
        own_world: None,
        clock: FixedClock::new(),
        alpha: 1.0,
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
        let dt = 1.0 / 60.0;
        let input = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        // Ground acceleration: the first frame is one acceleration step, and
        // the walk speed is held after the ramp.
        let (mut ctrl, mut phys) = settled_controller(cfg);
        ctrl.apply(&input, dt, &mut phys).unwrap();
        let first = ctrl.player.velocity.length();
        assert!(
            approx(first, cfg.ground_accel * dt, 0.05),
            "first frame speed {first} (expected one accel step {})",
            cfg.ground_accel * dt
        );
        for _ in 1..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        assert!(
            approx(ctrl.player.velocity.length(), cfg.walk_speed, 0.02),
            "walk speed after 1 s: {}",
            ctrl.player.velocity.length()
        );
        // Cruise at yaw 0 -> -Z: one second moves exactly `walk_speed`.
        let cruise_start = ctrl.player.position;
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        assert!(
            approx(ctrl.player.position.z - cruise_start.z, -cfg.walk_speed, 0.02),
            "z {}",
            ctrl.player.position.z - cruise_start.z
        );
        assert!(approx(ctrl.player.position.x, 0.0, 1e-5));
        assert!(approx(ctrl.player.position.y, 0.0, 1e-4), "feet y {}", ctrl.player.position.y);
        assert!(ctrl.player.grounded);
        // Two seconds of walking: 2 v - v^2 / (2 a) (the acceleration ramp).
        let expected = 2.0 * cfg.walk_speed
            - cfg.walk_speed * cfg.walk_speed / (2.0 * cfg.ground_accel);
        assert!(
            approx(ctrl.distance_from_spawn(), expected, 0.1),
            "distance {} vs expected {expected}",
            ctrl.distance_from_spawn()
        );

        // Turn to yaw +90 deg: forward now walks toward -X.
        let (mut ctrl, mut phys) = settled_controller(cfg);
        ctrl.player.yaw = std::f32::consts::FRAC_PI_2;
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        let cruise_start = ctrl.player.position;
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        assert!(
            approx(ctrl.player.position.x - cruise_start.x, -cfg.walk_speed, 0.02),
            "x {}",
            ctrl.player.position.x - cruise_start.x
        );
        assert!(approx(ctrl.player.position.z - cruise_start.z, 0.0, 0.02));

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
        assert!(
            approx(ctrl.player.velocity.length(), cfg.run_speed, 0.02),
            "run speed after 1 s: {}",
            ctrl.player.velocity.length()
        );
        let cruise_start = ctrl.player.position;
        for _ in 0..60 {
            ctrl.apply(&strafe_run, dt, &mut phys).unwrap();
        }
        assert!(
            approx(ctrl.player.position.x - cruise_start.x, cfg.run_speed, 0.02),
            "x {}",
            ctrl.player.position.x - cruise_start.x
        );
        assert!(approx(ctrl.player.position.z - cruise_start.z, 0.0, 1e-4));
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

    // -----------------------------------------------------------------------
    // Rapier-backed movement tests (synthetic geometry, no GPU, no level)
    // -----------------------------------------------------------------------

    const FIXED_DT: f32 = 1.0 / 60.0;

    /// Flat quad trimesh on the y = 0 plane covering [-50, 50]^2.
    fn flat_ground_shape() -> ColliderShape {
        let v = vec![
            PVec3::new(-50.0, 0.0, -50.0),
            PVec3::new(50.0, 0.0, -50.0),
            PVec3::new(-50.0, 0.0, 50.0),
            PVec3::new(50.0, 0.0, 50.0),
        ];
        ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]])
    }

    /// Ramp rising along +X from the origin (`angle_deg` from horizontal),
    /// z in [-5, 5], x in [0, 20].
    fn ramp_shape(angle_deg: f32) -> ColliderShape {
        let slope = angle_deg.to_radians().tan();
        let v = vec![
            PVec3::new(0.0, 0.0, -5.0),
            PVec3::new(20.0, 20.0 * slope, -5.0),
            PVec3::new(0.0, 0.0, 5.0),
            PVec3::new(20.0, 20.0 * slope, 5.0),
        ];
        ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]])
    }

    /// Physics world with the player gravity and a flat trimesh floor, stepped
    /// once so the broad phase sees the floor.
    fn test_world() -> RapierPhysicsWorld {
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(&BodyDesc::static_body(flat_ground_shape()).with_material(0.9, 0.0))
            .unwrap();
        world.step(FIXED_DT);
        world
    }

    /// Adds a static box (`center` = box center, `half` = half extents) and steps once.
    fn add_static_box(world: &mut RapierPhysicsWorld, center: Vec3, half: Vec3) {
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                    .at(PVec3::new(center.x, center.y, center.z))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(FIXED_DT);
    }

    /// Creates the production player character capsule centered at `center`.
    fn test_player(
        world: &mut RapierPhysicsWorld,
        center: Vec3,
    ) -> (PlayerController, CharacterId) {
        let cfg = PlayerConfig::default();
        let desc = player_character_desc(&cfg, PVec3::new(center.x, center.y, center.z));
        let character = world.create_character(&desc).unwrap();
        let feet = center - Vec3::new(0.0, cfg.capsule_center_offset(), 0.0);
        (PlayerController::new(feet, cfg), character)
    }

    /// One fixed tick: player move through the Rapier backend, then a physics step.
    fn tick(
        ctrl: &mut PlayerController,
        world: &mut RapierPhysicsWorld,
        character: CharacterId,
        input: &PlayerInput,
    ) -> MoveOutcome {
        let outcome = {
            let mut back = RapierPlayerPhysics {
                world: &mut *world,
                character,
            };
            ctrl.apply(input, FIXED_DT, &mut back).unwrap()
        };
        world.step(FIXED_DT);
        outcome
    }

    /// Runs idle ticks so the capsule settles onto whatever is below it.
    fn settle(ctrl: &mut PlayerController, world: &mut RapierPhysicsWorld, character: CharacterId) {
        for _ in 0..30 {
            tick(ctrl, world, character, &PlayerInput::default());
        }
    }

    /// [`settle`] and require that the player ends up grounded.
    fn stand(ctrl: &mut PlayerController, world: &mut RapierPhysicsWorld, character: CharacterId) {
        settle(ctrl, world, character);
        assert!(ctrl.player.grounded, "player must settle on the floor");
    }

    fn xz_dist(a: Vec3, b: Vec3) -> f32 {
        ((a.x - b.x).powi(2) + (a.z - b.z).powi(2)).sqrt()
    }

    fn capsule_center(ctrl: &PlayerController) -> Vec3 {
        ctrl.player.position + Vec3::new(0.0, ctrl.cfg.capsule_center_offset(), 0.0)
    }

    #[test]
    fn rapier_ground_acceleration_and_friction() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        // First tick accelerates by one `ground_accel` step, not to full speed.
        tick(&mut ctrl, &mut world, ch, &walk);
        let first = ctrl.player.horizontal_velocity.length();
        assert!(
            approx(first, cfg.ground_accel * FIXED_DT, 0.08),
            "first tick speed {first} (expected {})",
            cfg.ground_accel * FIXED_DT
        );
        // Walk speed is reached within 10 ticks (1/6 s) and held.
        let mut reached = None;
        for i in 2..=30 {
            tick(&mut ctrl, &mut world, ch, &walk);
            if reached.is_none() && approx(ctrl.player.horizontal_velocity.length(), cfg.walk_speed, 0.05) {
                reached = Some(i);
            }
        }
        assert!(reached.unwrap_or(99) <= 10, "walk speed reached after {reached:?} ticks");
        assert!(ctrl.player.grounded);
        assert!(
            approx(ctrl.player.horizontal_velocity.length(), cfg.walk_speed, 0.05),
            "cruise speed {}",
            ctrl.player.horizontal_velocity.length()
        );
        // Cruise displacement (0.5 s) is `walk_speed * 0.5` along -Z.
        let cruise = ctrl.player.position;
        for _ in 0..30 {
            tick(&mut ctrl, &mut world, ch, &walk);
        }
        let moved = xz_dist(cruise, ctrl.player.position);
        assert!(
            approx(moved, cfg.walk_speed * 0.5, 0.03),
            "cruise moved {moved} m in 0.5 s"
        );
        assert!(approx(ctrl.player.position.z - cruise.z, -cfg.walk_speed * 0.5, 0.03));
        assert!(approx(ctrl.player.position.x, 0.0, 0.01));
        // The whole 1 s of walking includes the ramp: v - v^2/(2 a).
        let expected = cfg.walk_speed
            - cfg.walk_speed * cfg.walk_speed / (2.0 * cfg.ground_accel);
        assert!(
            approx(xz_dist(start, ctrl.player.position), expected, 0.1),
            "1 s walk {} vs expected {expected}",
            xz_dist(start, ctrl.player.position)
        );

        // Release the keys: friction stops the player in a short slide.
        let release = ctrl.player.position;
        let idle = PlayerInput::default();
        let mut stop_ticks = None;
        for i in 1..=30 {
            tick(&mut ctrl, &mut world, ch, &idle);
            if ctrl.player.horizontal_velocity.length() < 0.02 {
                stop_ticks = Some(i);
                break;
            }
        }
        let stop_ticks = stop_ticks.expect("player must stop after releasing the keys");
        assert!(stop_ticks <= 12, "stopping took {stop_ticks} ticks");
        let slide = xz_dist(release, ctrl.player.position);
        let expected_slide = cfg.walk_speed * cfg.walk_speed / (2.0 * cfg.ground_friction);
        assert!(
            approx(slide, expected_slide, 0.06),
            "friction slide {slide} m vs {expected_slide} m"
        );
        // No creep afterwards, still grounded at the skin offset above the floor.
        let rest = ctrl.player.position;
        for _ in 0..15 {
            tick(&mut ctrl, &mut world, ch, &idle);
        }
        assert!(xz_dist(rest, ctrl.player.position) < 1.0e-3, "player drifts at rest");
        assert!(ctrl.player.horizontal_velocity.length() < 0.02);
        assert!(ctrl.player.grounded);
        assert!(
            approx(ctrl.player.position.y, PLAYER_CONTROLLER_OFFSET, 0.03),
            "feet rest at {}",
            ctrl.player.position.y
        );
        println!(
            "ground: ticks_to_walk={reached:?} cruise={moved:.3} m/0.5s slide={slide:.3} m stop_ticks={stop_ticks} rest_feet={:.3} m",
            ctrl.player.position.y
        );
    }

    #[test]
    fn rapier_jump_keeps_horizontal_momentum() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let run = PlayerInput {
            forward: 1.0,
            run: true,
            ..Default::default()
        };
        for _ in 0..60 {
            tick(&mut ctrl, &mut world, ch, &run);
        }
        assert!(approx(ctrl.player.horizontal_velocity.length(), cfg.run_speed, 0.05));
        let takeoff = ctrl.player.position;
        // Jump while running, then release every key in mid-air.
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                forward: 1.0,
                run: true,
                jump: true,
                ..Default::default()
            },
        );
        assert!(!ctrl.player.grounded, "must leave the ground on jump");
        let idle = PlayerInput::default();
        let mut air_ticks = 0;
        let mut min_h = f32::MAX;
        let mut peak = 0.0f32;
        let mut landed = false;
        for _ in 0..120 {
            let out = tick(&mut ctrl, &mut world, ch, &idle);
            if out.grounded {
                landed = true;
                break;
            }
            air_ticks += 1;
            min_h = min_h.min(ctrl.player.horizontal_velocity.length());
            peak = peak.max(ctrl.player.position.y - takeoff.y);
        }
        assert!(landed && ctrl.player.grounded, "must land after the jump");
        let airtime = (air_ticks + 1) as f32 * FIXED_DT;
        let carried = xz_dist(takeoff, ctrl.player.position);
        let expected_carry = cfg.run_speed * 2.0 * cfg.jump_speed / cfg.gravity.abs();
        assert!(
            approx(airtime, 2.0 * cfg.jump_speed / cfg.gravity.abs(), 0.08),
            "airtime {airtime} s"
        );
        // Released W in the air: the player keeps flying forward, never drops to
        // a vertical fall, and covers the run speed times the airtime.
        assert!(
            carried > 0.5 && carried > expected_carry * 0.85,
            "jump carried only {carried} m horizontally (expected ~{expected_carry} m, airtime {airtime} s)"
        );
        assert!(
            min_h > cfg.run_speed * 0.9,
            "horizontal speed dropped to {min_h} m/s in mid-air"
        );
        assert!(peak > 0.7 && peak < 1.3, "jump apex {peak} m");
        // Direction kept (yaw 0 -> -Z), no sideways drift.
        assert!(takeoff.z - ctrl.player.position.z > 3.0);
        assert!(approx(ctrl.player.position.x, takeoff.x, 0.01));
        println!(
            "jump: airtime={airtime:.3} s carried={carried:.2} m min_h={min_h:.2} m/s apex={peak:.2} m"
        );
    }

    #[test]
    fn rapier_air_control_is_limited() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let run = PlayerInput {
            forward: 1.0,
            run: true,
            ..Default::default()
        };
        for _ in 0..60 {
            tick(&mut ctrl, &mut world, ch, &run);
        }
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                forward: 1.0,
                run: true,
                jump: true,
                ..Default::default()
            },
        );
        assert!(!ctrl.player.grounded);
        // 0.3 s of perpendicular input in the air (the jump lasts ~0.74 s).
        let strafe = PlayerInput {
            strafe: 1.0,
            run: true,
            ..Default::default()
        };
        let air_ticks = 18;
        for _ in 0..air_ticks {
            tick(&mut ctrl, &mut world, ch, &strafe);
        }
        assert!(!ctrl.player.grounded, "must still be airborne");
        let v = ctrl.player.horizontal_velocity;
        let forward_speed = -v.z;
        let lateral_speed = v.x;
        assert!(
            forward_speed > cfg.run_speed * 0.85,
            "forward momentum lost in the air: {forward_speed}"
        );
        assert!(lateral_speed > 0.2, "no air steering at all: {lateral_speed}");
        let air_accel = lateral_speed / (air_ticks as f32 * FIXED_DT);
        let limit = cfg.air_control * cfg.ground_accel;
        assert!(
            air_accel <= limit + 0.3,
            "air acceleration {air_accel} m/s^2 exceeds the limit {limit} m/s^2"
        );
        assert!(
            lateral_speed < cfg.run_speed * 0.6,
            "air control too strong: lateral {lateral_speed} m/s"
        );
        // On the floor the same 0.3 s of strafe reaches the full run speed.
        let mut ground = test_world();
        let (mut gctrl, gch) = test_player(&mut ground, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut gctrl, &mut ground, gch);
        for _ in 0..air_ticks {
            tick(&mut gctrl, &mut ground, gch, &strafe);
        }
        let ground_lateral = gctrl.player.horizontal_velocity.x;
        assert!(
            approx(ground_lateral, cfg.run_speed, 0.05),
            "ground strafe {ground_lateral}"
        );
        assert!(
            lateral_speed < ground_lateral * 0.6,
            "air lateral {lateral_speed} vs ground {ground_lateral}"
        );
        println!(
            "air control: air_lateral={lateral_speed:.2} m/s (forward={forward_speed:.2}) air_accel={air_accel:.2} m/s^2 ground_lateral={ground_lateral:.2} m/s"
        );
    }

    #[test]
    fn rapier_player_stops_at_wall_and_slides_along_it() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Wall box: x in [2.5, 3.5], y in [0, 4], z in [-5, 5] -> face at x = 2.5.
        add_static_box(&mut world, Vec3::new(3.0, 2.0, 0.0), Vec3::new(0.5, 2.0, 5.0));
        let face_x = 2.5f32;
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        // Run straight into the wall (strafe right at yaw 0 -> +X).
        let into = PlayerInput {
            strafe: 1.0,
            run: true,
            ..Default::default()
        };
        let mut min_gap = f32::MAX;
        for _ in 0..120 {
            tick(&mut ctrl, &mut world, ch, &into);
            let gap = face_x - (capsule_center(&ctrl).x + cfg.capsule_radius);
            min_gap = min_gap.min(gap);
            assert!(gap > -0.02, "penetrated the wall: gap {gap} m");
        }
        let distance = face_x - capsule_center(&ctrl).x;
        assert!(
            distance >= cfg.capsule_radius - 0.05,
            "stopped too close to the wall: capsule center {distance} m from the face"
        );
        assert!(
            distance <= cfg.capsule_radius + 0.05,
            "stopped too far from the wall: capsule center {distance} m from the face"
        );
        assert!(
            approx(distance, cfg.capsule_radius + PLAYER_CONTROLLER_OFFSET, 0.03),
            "expected radius + offset = {}, got {distance}",
            cfg.capsule_radius + PLAYER_CONTROLLER_OFFSET
        );
        assert!(min_gap > -0.02, "minimum wall gap {min_gap} m");
        // Pushing into the wall does not accumulate speed into it and does not
        // creep through it (Rapier keeps the skin gap with a sub-millimetre
        // normal nudge, so only a tiny jitter around the stopped position is
        // allowed).
        assert!(
            ctrl.player.horizontal_velocity.x < 0.2,
            "speed accumulated into the wall: {}",
            ctrl.player.horizontal_velocity.x
        );
        let pinned = ctrl.player.position;
        let mut pinned_min_gap = f32::MAX;
        for _ in 0..60 {
            tick(&mut ctrl, &mut world, ch, &into);
            pinned_min_gap = pinned_min_gap.min(
                face_x - (capsule_center(&ctrl).x + cfg.capsule_radius),
            );
        }
        assert!(
            xz_dist(pinned, ctrl.player.position) < 0.01,
            "crept while pushing into the wall: {} m",
            xz_dist(pinned, ctrl.player.position)
        );
        assert!(
            pinned_min_gap > -0.005,
            "crept into the wall while pushing: gap {pinned_min_gap} m"
        );
        // Diagonal input slides along the wall (-Z) while staying at the face.
        let diag = PlayerInput {
            forward: 1.0,
            strafe: 1.0,
            run: true,
            ..Default::default()
        };
        let before_slide = ctrl.player.position;
        for _ in 0..60 {
            tick(&mut ctrl, &mut world, ch, &diag);
        }
        let slid = before_slide.z - ctrl.player.position.z;
        assert!(slid > 2.0, "did not slide along the wall: dz {slid} m");
        let gap = face_x - (capsule_center(&ctrl).x + cfg.capsule_radius);
        assert!(
            gap > -0.02 && gap < 0.08,
            "sliding left the wall face: gap {gap} m"
        );
        println!(
            "wall: distance={distance:.3} m (radius+offset={:.3}) min_gap={min_gap:.3} pinned_gap={pinned_min_gap:.3} slide_dz={slid:.2} m wall_gap_after_slide={gap:.3}",
            cfg.capsule_radius + PLAYER_CONTROLLER_OFFSET
        );
    }

    #[test]
    fn rapier_player_stops_at_crate_without_penetrating() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Dynamic crate (1 m cube) resting on the floor: x in [1.5, 2.5], y in [0, 1].
        let crate_body = world
            .add_body(
                &BodyDesc::dynamic(ColliderShape::cuboid(0.5, 0.5, 0.5))
                    .at(PVec3::new(2.0, 0.5, 0.0))
                    .with_material(0.9, 0.0)
                    .with_locked_rotations(),
            )
            .unwrap();
        world.step(FIXED_DT);
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let face_x = 1.5f32;
        let into = PlayerInput {
            strafe: 1.0,
            run: true,
            ..Default::default()
        };
        let mut min_gap = f32::MAX;
        for _ in 0..90 {
            tick(&mut ctrl, &mut world, ch, &into);
            let gap = face_x - (capsule_center(&ctrl).x + cfg.capsule_radius);
            min_gap = min_gap.min(gap);
            assert!(gap > -0.02, "penetrated the crate: gap {gap} m");
        }
        let distance = face_x - capsule_center(&ctrl).x;
        assert!(
            distance >= cfg.capsule_radius - 0.05,
            "stopped too close to the crate: capsule center {distance} m from the face"
        );
        assert!(
            distance <= cfg.capsule_radius + 0.05,
            "stopped too far from the crate: capsule center {distance} m from the face"
        );
        assert!(min_gap > -0.02, "minimum crate gap {min_gap} m");
        // The crate stays put (the controller does not tunnel through or throw it).
        let t = world.body_transform(crate_body).unwrap();
        assert!(approx(t.position.x, 2.0, 0.05), "crate moved to x = {}", t.position.x);
        assert!(
            t.position.y > 0.4 && t.position.y < 0.6,
            "crate fell through the floor: y = {}",
            t.position.y
        );
        println!(
            "crate: distance={distance:.3} m min_gap={min_gap:.3} crate=({:.2}, {:.2}, {:.2})",
            t.position.x, t.position.y, t.position.z
        );
    }

    #[test]
    fn rapier_player_falls_lands_and_does_not_sink() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Spawn 1.5 m above the floor: falls, lands, stays on the floor.
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 2.4, 0.0));
        let idle = PlayerInput::default();
        let mut landed = false;
        let mut min_feet = f32::MAX;
        for _ in 0..180 {
            let out = tick(&mut ctrl, &mut world, ch, &idle);
            min_feet = min_feet.min(ctrl.player.position.y);
            if out.grounded {
                landed = true;
            }
        }
        assert!(landed && ctrl.player.grounded, "must land on the floor");
        assert!(min_feet > -0.05, "sank below the floor: feet y {min_feet}");
        let rest = ctrl.player.position.y;
        assert!(
            approx(rest, PLAYER_CONTROLLER_OFFSET, 0.03),
            "feet rest at {rest} m (expected the skin offset above the floor)"
        );
        assert!(
            ctrl.player.velocity.y.abs() < 0.05,
            "vertical velocity at rest: {}",
            ctrl.player.velocity.y
        );
        // Jump straight up: rises ~1 m and lands again at the same height.
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
        );
        assert!(!ctrl.player.grounded, "must leave the ground on jump");
        let mut peak = rest;
        let mut landed = false;
        for _ in 0..120 {
            let out = tick(&mut ctrl, &mut world, ch, &idle);
            peak = peak.max(ctrl.player.position.y);
            if out.grounded {
                landed = true;
                break;
            }
        }
        assert!(landed && ctrl.player.grounded, "must land after the jump");
        // The grounded flag flips while the capsule is still within the
        // controller's ground-prediction band; a few idle ticks settle it.
        for _ in 0..15 {
            tick(&mut ctrl, &mut world, ch, &idle);
        }
        let expected_apex = cfg.jump_speed * cfg.jump_speed / (2.0 * cfg.gravity.abs());
        assert!(
            approx(peak - rest, expected_apex, 0.15),
            "jump apex {} m vs expected {expected_apex} m",
            peak - rest
        );
        assert!(
            approx(ctrl.player.position.y, rest, 0.03),
            "feet after landing {} vs {rest}",
            ctrl.player.position.y
        );
        println!(
            "landing: rest_feet={rest:.3} min_feet={min_feet:.3} apex={:.2} m landed_feet={:.3}",
            peak - rest, ctrl.player.position.y
        );
    }

    #[test]
    fn rapier_jump_under_low_ceiling_does_not_stick() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Ceiling slab with its underside at y = 2.0 (standing capsule top is 1.82).
        add_static_box(&mut world, Vec3::new(0.0, 2.5, 0.0), Vec3::new(5.0, 0.5, 5.0));
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let rest_center = capsule_center(&ctrl).y;
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
        );
        assert!(!ctrl.player.grounded);
        let mut peak = rest_center;
        let mut landed_tick = None;
        for i in 1..=120 {
            let out = tick(&mut ctrl, &mut world, ch, &PlayerInput::default());
            peak = peak.max(capsule_center(&ctrl).y);
            if out.grounded {
                landed_tick = Some(i);
                break;
            }
        }
        let landed_tick = landed_tick.expect("must land under the low ceiling");
        // Let the capsule settle to its resting height on the skin offset.
        for _ in 0..10 {
            tick(&mut ctrl, &mut world, ch, &PlayerInput::default());
        }
        // Head blocked at center y = 2.0 - (half_height + radius) - offset = 1.08;
        // the rise speed is dropped on the bump, so the player falls back at once
        // instead of grinding against the ceiling for the rest of the jump.
        assert!(
            peak <= 2.0 - cfg.capsule_center_offset() - PLAYER_CONTROLLER_OFFSET + 0.02,
            "capsule center rose to {peak} through the ceiling"
        );
        assert!(
            landed_tick <= 25,
            "stuck under the ceiling: landed only after {landed_tick} ticks"
        );
        assert!(ctrl.player.grounded);
        assert!(
            approx(capsule_center(&ctrl).y, rest_center, 0.03),
            "not back on the floor after the ceiling bump: {} vs {rest_center}",
            capsule_center(&ctrl).y
        );
        println!(
            "ceiling: landed_after={landed_tick} ticks peak_center={peak:.3} m rest_center={rest_center:.3} final_center={:.3}",
            capsule_center(&ctrl).y
        );
    }

    #[test]
    fn rapier_player_climbs_gentle_slope_and_not_steep_slope() {
        let cfg = PlayerConfig::default();
        let up = PlayerInput {
            strafe: 1.0,
            ..Default::default()
        };

        // 20 deg ramp (below max_slope_deg = 48): walk up along +X.
        let mut world = test_world();
        world
            .add_body(&BodyDesc::static_body(ramp_shape(20.0)).with_material(0.9, 0.0))
            .unwrap();
        world.step(FIXED_DT);
        let slope = 20.0_f32.to_radians().tan();
        let start_x = 1.0f32;
        let (mut ctrl, ch) = test_player(
            &mut world,
            Vec3::new(start_x, start_x * slope + cfg.capsule_center_offset() + 0.05, 0.0),
        );
        stand(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        let mut grounded_ticks = 0;
        for _ in 0..120 {
            let out = tick(&mut ctrl, &mut world, ch, &up);
            if out.grounded {
                grounded_ticks += 1;
            }
        }
        let end = ctrl.player.position;
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        assert!(dx > 3.0, "did not climb the 20 deg ramp: dx {dx} m");
        assert!(dy > 0.8, "did not gain height on the 20 deg ramp: dy {dy} m");
        assert!(
            approx(dy, dx * slope, 0.3),
            "not following the ramp surface: dx {dx} m dy {dy} m"
        );
        assert!(grounded_ticks > 90, "grounded only {grounded_ticks}/120 ticks on the ramp");
        println!("slope20: dx={dx:.2} m dy={dy:.2} m grounded={grounded_ticks}/120");

        // 60 deg ramp (above max_slope_deg = 48): cannot be climbed.
        let mut world = test_world();
        world
            .add_body(&BodyDesc::static_body(ramp_shape(60.0)).with_material(0.9, 0.0))
            .unwrap();
        world.step(FIXED_DT);
        let slope = 60.0_f32.to_radians().tan();
        let start_x = 0.6f32;
        let (mut ctrl, ch) = test_player(
            &mut world,
            Vec3::new(start_x, start_x * slope + cfg.capsule_center_offset() + 0.05, 0.0),
        );
        // It slides down the steep face before the walk starts.
        settle(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        for _ in 0..120 {
            tick(&mut ctrl, &mut world, ch, &up);
        }
        let end = ctrl.player.position;
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        assert!(dx < 0.8, "climbed a 60 deg ramp: dx {dx} m");
        assert!(dy < 0.5, "gained height on a 60 deg ramp: dy {dy} m");
        assert!(
            end.y.is_finite() && end.y > -0.5,
            "fell through the world on the steep ramp: {end:?}"
        );
        println!("slope60: dx={dx:.2} m dy={dy:.2} m end={end:?}");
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
        println!("{level}: spawn_feet={start:?} best_1s_walk={moved_max:.2} m");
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
        real_level_player_stands_and_walks("factory", focus);
    }

    // -----------------------------------------------------------------------
    // actor.ltx tuning, jump metrics, jump buffer, fixed step
    // -----------------------------------------------------------------------

    #[test]
    fn player_config_reads_actor_ltx() {
        // Inline copy of the movement keys of the real `actor.ltx`; keys of
        // other sections and malformed values must be ignored.
        let text = "\
[actor]\n\
jump_speed = 6\n\
crouch_coef = 0.45\n\
run_coef = 1.9\n\
sprint_koef = 2.2\n\
run_back_coef = 1.4\n\
walk_back_coef = 0.8\n\
air_control_param = 0.02\n\
walk_accel = 18\n\
\n\
[other_section]\n\
walk_accel = 999\n\
jump_speed = 1\n";
        let cfg = PlayerConfig::from_actor_ltx(text);
        assert!(approx(cfg.walk_speed, ACTOR_BASE_WALK_SPEED, 1e-6));
        assert!(
            approx(cfg.run_speed, ACTOR_BASE_WALK_SPEED * 1.9, 1e-4),
            "run speed {} (expected walk * 1.9)",
            cfg.run_speed
        );
        assert!(
            approx(cfg.sprint_speed, ACTOR_BASE_WALK_SPEED * 2.2, 1e-4),
            "sprint speed {}",
            cfg.sprint_speed
        );
        assert!(approx(cfg.ground_accel, 18.0, 1e-6), "accel {}", cfg.ground_accel);
        assert!(approx(cfg.jump_speed, 6.0, 1e-6), "jump {}", cfg.jump_speed);
        assert!(approx(cfg.air_control, 0.02, 1e-6), "air {}", cfg.air_control);
        // Gravity is the X-Ray engine constant, not an actor.ltx key.
        assert!(approx(cfg.gravity, -19.62, 1e-5), "gravity {}", cfg.gravity);
        // Malformed / out-of-range values keep the defaults.
        let broken = PlayerConfig::from_actor_ltx("[actor]\nwalk_accel = abc\njump_speed = -3\n");
        assert_eq!(broken, PlayerConfig::default());
        assert_eq!(PlayerConfig::from_actor_ltx(""), PlayerConfig::default());
        println!(
            "actor.ltx (inline): walk {:.2} run {:.2} sprint {:.2} m/s accel {:.1} m/s^2 jump {:.1} m/s air {:.3} gravity {:.2} m/s^2",
            cfg.walk_speed, cfg.run_speed, cfg.sprint_speed, cfg.ground_accel, cfg.jump_speed, cfg.air_control, cfg.gravity
        );
        // Real install: parse the shipped `actor.ltx` when present.
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        let path = Path::new(ROOT).join("gamedata/configs/creatures/actor.ltx");
        if path.exists() {
            let real = PlayerConfig::from_root(ROOT);
            assert!(approx(real.jump_speed, 6.0, 1e-4), "real jump {}", real.jump_speed);
            assert!(approx(real.ground_accel, 18.0, 1e-4), "real accel {}", real.ground_accel);
            assert!(approx(real.run_speed, 3.5 * 1.9, 0.01), "real run {}", real.run_speed);
            assert!(approx(real.sprint_speed, 3.5 * 2.2, 0.01), "real sprint {}", real.sprint_speed);
            assert!(approx(real.air_control, 0.02, 1e-4), "real air {}", real.air_control);
            assert!(approx(real.gravity, -19.62, 1e-4));
            println!(
                "actor.ltx (real): walk {:.2} run {:.2} sprint {:.2} m/s accel {:.1} m/s^2 jump {:.1} m/s air {:.3} gravity {:.2}",
                real.walk_speed, real.run_speed, real.sprint_speed, real.ground_accel, real.jump_speed, real.air_control, real.gravity
            );
        } else {
            eprintln!("skip: {ROOT} actor.ltx not present");
        }
    }

    #[test]
    fn rapier_jump_apex_and_airtime_match_x_ray() {
        let cfg = PlayerConfig::default();
        // Expected X-Ray jump metrics from the tuning: apex v^2/(2g), airtime 2v/g.
        let expected_apex = cfg.jump_speed * cfg.jump_speed / (2.0 * cfg.gravity.abs());
        let expected_airtime = 2.0 * cfg.jump_speed / cfg.gravity.abs();
        assert!(approx(expected_apex, 0.917, 0.01), "cfg apex {expected_apex}");
        assert!(approx(expected_airtime, 0.612, 0.01), "cfg airtime {expected_airtime}");
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let rest = ctrl.player.position.y;
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
        );
        assert!(!ctrl.player.grounded, "must leave the ground on jump");
        let mut peak = rest;
        let mut air_ticks = 1u32;
        for _ in 0..120 {
            let out = tick(&mut ctrl, &mut world, ch, &PlayerInput::default());
            peak = peak.max(ctrl.player.position.y);
            if out.grounded {
                break;
            }
            air_ticks += 1;
        }
        let apex = peak - rest;
        let airtime = air_ticks as f32 * FIXED_DT;
        // Measured X-Ray jump metrics: apex ~0.92 m, airtime ~0.61 s.
        assert!(
            approx(apex, expected_apex, 0.08),
            "jump apex {apex:.3} m (expected {expected_apex:.3})"
        );
        assert!(
            approx(airtime, expected_airtime, 0.07),
            "jump airtime {airtime:.3} s (expected {expected_airtime:.3})"
        );
        let _ = cfg;
        println!("jump: apex={apex:.3} m airtime={airtime:.3} s ({air_ticks} ticks)");
    }

    #[test]
    fn buffered_jump_fires_near_landing_and_expires_early() {
        let cfg = PlayerConfig::default();
        let air = (2.0 * cfg.jump_speed / cfg.gravity.abs() / FIXED_DT).round() as i32;
        // (1) Jump pressed 6 ticks (~0.1 s) before landing: it fires on landing.
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
        );
        let press_at = air - 6;
        let mut fired_at: Option<i32> = None;
        let mut prev_vy = ctrl.player.velocity.y;
        for i in 0..(air + 40) {
            tick(
                &mut ctrl,
                &mut world,
                ch,
                &PlayerInput {
                    jump: i == press_at,
                    ..Default::default()
                },
            );
            let vy = ctrl.player.velocity.y;
            // Falling -> fast rise in one tick = the buffered jump took off.
            if fired_at.is_none() && i > 0 && prev_vy < -0.5 && vy > 3.0 {
                fired_at = Some(i);
            }
            prev_vy = vy;
        }
        let fired = fired_at.unwrap_or_else(|| panic!("buffered jump did not fire (press at {press_at})"));
        assert!(
            fired >= press_at && fired - press_at <= 10,
            "buffered jump fired {} ticks after the press (buffer is 0.15 s = 9 ticks)",
            fired - press_at
        );
        println!("jump buffer: pressed at tick {press_at}, fired at tick {fired}");

        // (2) The same press right after take-off (far from landing) expires:
        // the capsule lands and stays on the floor (no delayed jump, no double).
        let mut world = test_world();
        let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
        stand(&mut ctrl, &mut world, ch);
        let ground_y = ctrl.player.position.y;
        tick(
            &mut ctrl,
            &mut world,
            ch,
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
        );
        let mut prev_vy = ctrl.player.velocity.y;
        let mut fired_early = false;
        for i in 0..(air + 40) {
            let out = tick(
                &mut ctrl,
                &mut world,
                ch,
                &PlayerInput {
                    jump: i == 3,
                    ..Default::default()
                },
            );
            let vy = ctrl.player.velocity.y;
            if i > 0 && prev_vy < -0.5 && vy > 3.0 {
                fired_early = true;
            }
            prev_vy = vy;
            let _ = out;
        }
        assert!(!fired_early, "an airborne press far from landing must expire");
        assert!(ctrl.player.grounded, "capsule must rest on the floor at the end");
        assert!(
            approx(ctrl.player.position.y, ground_y, 0.03),
            "feet {} vs ground {ground_y}",
            ctrl.player.position.y
        );
    }

    #[test]
    fn fixed_step_distance_is_frame_rate_independent() {
        // 2 s of wall time delivered at 60 FPS, 429 FPS and 15 FPS: the same
        // walk input must cover the same distance (v*T - v^2/(2a)).
        let cfg = PlayerConfig::default();
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let expected = cfg.walk_speed * 2.0
            - cfg.walk_speed * cfg.walk_speed / (2.0 * cfg.ground_accel);
        let patterns: [(&str, Vec<f32>); 3] = [
            ("60fps", vec![1.0 / 60.0; 120]),
            ("429fps", vec![0.00233; 858]),
            ("15fps", vec![1.0 / 15.0; 30]),
        ];
        let mut moved_by_pattern = Vec::new();
        for (name, frames) in patterns {
            let mut clock = crate::player_clock::FixedClock::new();
            let (mut ctrl, mut phys) = settled_controller(cfg);
            let start = ctrl.player.position;
            let mut steps = 0u32;
            for ft in frames {
                let n = clock.advance(ft, false);
                for _ in 0..n {
                    ctrl.apply(&walk, FIXED_DT, &mut phys).unwrap();
                }
                steps += n;
                let alpha = clock.alpha();
                assert!((0.0..1.0).contains(&alpha), "{name}: alpha {alpha}");
            }
            let moved = (ctrl.player.position.z - start.z).abs();
            assert!(
                approx(moved, expected, 0.16),
                "{name}: moved {moved:.3} m in 2 s ({steps} steps, expected {expected:.3} m)"
            );
            moved_by_pattern.push((name, moved, steps));
        }
        let (_n0, first, _) = moved_by_pattern[0];
        for (name, moved, steps) in &moved_by_pattern {
            assert!(
                (moved - first).abs() < 0.16,
                "{name}: {moved:.3} m vs 60 FPS {first:.3} m ({steps} steps)"
            );
            println!("fixed step: {name} moved {moved:.3} m in {steps} steps");
        }
    }

    #[test]
    fn render_eye_interpolates_between_fixed_steps() {
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        // Run a few steps at full speed, then check the interpolation.
        for _ in 0..30 {
            ctrl.apply(&walk, FIXED_DT, &mut phys).unwrap();
        }
        let eye_before = ctrl.eye();
        ctrl.apply(&walk, FIXED_DT, &mut phys).unwrap();
        let eye_after = ctrl.eye();
        for alpha in [0.0f32, 0.25, 0.5, 0.75, 0.999] {
            let interp = ctrl.interpolated_eye(alpha);
            let expected = eye_before.lerp(eye_after, alpha);
            assert!(
                (interp - expected).length() < 1.0e-5,
                "alpha {alpha}: eye {interp:?} vs {expected:?}"
            );
        }
        // A full step (alpha = 1) is the physics eye; at 429 FPS the eye moves
        // in sub-step increments instead of a 60 Hz staircase.
        assert!((ctrl.interpolated_eye(1.0) - eye_after).length() < 1.0e-5);
        assert!((ctrl.interpolated_eye(0.0) - eye_before).length() < 1.0e-5);
    }

    #[test]
    fn rapier_player_in_shared_world_uses_x_ray_gravity() {
        let cfg = PlayerConfig::default();
        // The shared `--sim` world uses 9.81 m/s^2 for the NPC simulation; the
        // player must still fall and jump with X-Ray's 19.62 m/s^2.
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, -9.81, 0.0));
        world
            .add_body(&BodyDesc::static_body(flat_ground_shape()).with_material(0.9, 0.0))
            .unwrap();
        world.step(FIXED_DT);
        let focus = ViewFocus {
            center: Vec3::new(0.0, 0.5, 0.0),
            radius: 4.0,
        };
        let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
        for _ in 0..30 {
            sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world)).unwrap();
        }
        assert!(sys.controller.player.grounded, "player must settle in the shared world");
        let rest = sys.controller.player.position.y;
        sys.apply(
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
            FIXED_DT,
            Some(&mut world),
        )
        .unwrap();
        let mut peak = rest;
        let mut air_ticks = 1u32;
        for _ in 0..120 {
            let out = sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world)).unwrap();
            peak = peak.max(sys.controller.player.position.y);
            if out.grounded {
                break;
            }
            air_ticks += 1;
        }
        let apex = peak - rest;
        assert!(
            approx(apex, 0.917, 0.1),
            "shared-world jump apex {apex:.3} m (expected ~0.92 at gravity 19.62, not 1.38 at 9.81)"
        );
        let airtime = air_ticks as f32 * FIXED_DT;
        assert!(approx(airtime, 0.612, 0.08), "shared-world airtime {airtime:.3} s");
        println!("shared world (g=9.81): apex={apex:.3} m airtime={airtime:.3} s");
    }
}
