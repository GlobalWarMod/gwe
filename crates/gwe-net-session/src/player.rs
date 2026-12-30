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
use gwe_assets_xray::{
    build_cform_trimesh, classify_cform, parse_gamemtl_lenient, CformMesh, FoliageField,
    FOLIAGE_MARGIN,
};
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, CharacterState, ColliderShape, ControllerMode,
    PhysicsWorld, Vec3 as PVec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::{RenderView, ViewFocus, ViewId};

use crate::player_clock::FixedClock;
use crate::water_field::WaterField;
use crate::player_step::{self, StepQuery};

mod swim;

/// Baseline walking speed of the actor (m/s). `actor.ltx` stores only the
/// relative multipliers (`run_coef`, `sprint_koef`, ...) and the acceleration
/// (`walk_accel`), not absolute speeds. GWE's walking speed is 4.4 m/s (the
/// previous 3.5 m/s felt sluggish); the run/sprint tiers are anchored to
/// [`DEFAULT_RUN_SPEED`] / [`DEFAULT_SPRINT_SPEED`] at the stock X-Ray `actor.ltx`
/// coefficients.
pub const ACTOR_BASE_WALK_SPEED: f32 = 4.4;

/// Distance between successive (opposite foot) contacts at the base walking pace.
pub const DEFAULT_STEP_LENGTH: f32 = 1.10;
/// Stock X-Ray `actor.ltx` relative coefficients the run/sprint tiers are
/// anchored to.
pub const XRAY_RUN_COEF: f32 = 1.9;
/// Stock X-Ray `actor.ltx` sprint coefficient.
pub const XRAY_SPRINT_KOEF: f32 = 2.2;
/// Running speed (Shift held, m/s) at the stock `run_coef` (7.2 m/s).
pub const DEFAULT_RUN_SPEED: f32 = 7.2;
/// Sprint speed (Shift + Crouch/Ctrl held, m/s) at the stock `sprint_koef`
/// (8.5 m/s).
pub const DEFAULT_SPRINT_SPEED: f32 = 8.5;
/// Foliage / bush movement slowdown factor; `0.80` (a slight 20% slowdown
/// while the capsule pushes through bush and leaf cards, normal outside).
pub const FOLIAGE_SPEED_SCALE: f32 = 0.80;
/// Capsule height (m) sampled at knee/waist/chest inside the foliage volume.
pub const FOLIAGE_CAPSULE_HEIGHT: f32 = 1.82;
/// Ground friction / deceleration after releasing movement keys (m/s^2):
/// 30 m/s^2 gives a slight controllable glide (about 0.32 m when released
/// from walk, 0.86 m from run over ~0.24 s) and stops promptly without drift.
pub const DEFAULT_GROUND_FRICTION: f32 = 30.0;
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
/// Post-edge jump grace (s): after the capsule walks off a support without
/// jumping, a jump press is still accepted for this long (coyote time). A
/// separate timer on the controller — it never affects the grounded flag,
/// the acceleration or the network state (plan 55/C2).
pub const EDGE_GRACE_SECS: f32 = 0.10;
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

/// Minimum horizontal speed the previous tick actually applied (m/s) for the
/// step assist to pre-lift the capsule before the controller move. Below it the
/// capsule is pressed against an obstacle: a lift would be snapped straight
/// back down on the next tick (a per-tick vertical bob at the obstacle), and
/// the blocked-move fallback handles creeping up a step from a standstill.
pub const MIN_PRELIFT_SPEED: f32 = 0.05;

// ---- Validated profile ranges (plan 71 M1) --------------------------------

/// Smallest `step_rise_speed` (m/s) a profile may have: one 60 Hz tick must
/// be able to lift at least 0.02 m (the smallest obstacle the step assist
/// treats as a step, `player_step::MIN_STEP_RISE`), otherwise a low kerb can
/// never be climbed within the per-tick rise budget and the look-ahead
/// horizon saturates. Stock: 3.4 m/s.
pub const MIN_STEP_RISE_SPEED: f32 = 1.2;
/// Smallest ground acceleration (m/s^2) of a profile: a lower value cannot
/// move the capsule in a sane time and leaves the look-ahead acceleration
/// forecast meaningless. Stock: 18 m/s^2 (`actor.ltx` `walk_accel`).
pub const MIN_GROUND_ACCEL: f32 = 0.1;
/// Accepted capsule radius range (m): outside it the capsule no longer fits
/// the level geometry and the step profile's lateral lines do not cover its
/// footprint. Stock: 0.35 m.
pub const MIN_CAPSULE_RADIUS: f32 = 0.05;
pub const MAX_CAPSULE_RADIUS: f32 = 0.6;
/// Accepted capsule cylinder half-height range (m). Stock: 0.55 m.
pub const MIN_CAPSULE_HALF_HEIGHT: f32 = 0.1;
pub const MAX_CAPSULE_HALF_HEIGHT: f32 = 1.5;

/// Where a [`PlayerConfig`] came from when its one shared validation runs
/// (plan 71 M1): every rejection names the source and the violated field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileSource {
    /// `gamedata/configs/creatures/actor.ltx`, `[actor]` section.
    ActorLtx,
    /// `Player` section of a save file.
    Save,
    /// A profile of the running session (controller creation).
    Session,
}

impl ProfileSource {
    /// Source name printed in a validation error.
    pub fn label(self) -> &'static str {
        match self {
            Self::ActorLtx => "actor.ltx",
            Self::Save => "save",
            Self::Session => "session",
        }
    }
}

/// Field names of [`PlayerConfig`] in the order the save section writes them
/// (plan 70 B3): one list for diagnostics, so a rejected profile names the
/// field instead of only its index.
pub const PLAYER_CONFIG_FIELDS: [&str; 19] = [
    "walk_speed",
    "run_speed",
    "sprint_speed",
    "ground_accel",
    "ground_friction",
    "air_control",
    "gravity",
    "jump_speed",
    "eye_height",
    "capsule_half_height",
    "capsule_radius",
    "max_slope_deg",
    "max_step_height",
    "step_rise_speed",
    "snap_to_ground",
    "mouse_sensitivity",
    "max_pitch",
    "fov_y_deg",
    "start_yaw",
];

/// Tuning of the player controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerConfig {
    /// Walking speed (m/s).
    pub walk_speed: f32,
    /// Running speed (m/s) while the run modifier is held (Shift):
    /// [`DEFAULT_RUN_SPEED`] (7.2 m/s) at the stock `actor.ltx` `run_coef = 1.9`,
    /// scaled proportionally when a mod changes the coefficient.
    pub run_speed: f32,
    /// Sprint speed (m/s) while Shift + `Crouch` (Ctrl/C) is held:
    /// [`DEFAULT_SPRINT_SPEED`] (8.5 m/s) at the stock `actor.ltx`
    /// `sprint_koef = 2.2`, scaled proportionally with the coefficient.
    pub sprint_speed: f32,
    /// Ground acceleration toward the wish velocity (m/s^2): `actor.ltx`
    /// `walk_accel = 18` / default 45.
    pub ground_accel: f32,
    /// Ground friction (deceleration without input, m/s^2): 30 m/s^2 gives a
    /// slight glide after releasing the keys and stops promptly.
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
            run_speed: DEFAULT_RUN_SPEED,
            sprint_speed: DEFAULT_SPRINT_SPEED,
            ground_accel: 45.0,
            ground_friction: DEFAULT_GROUND_FRICTION,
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

    /// Validates the whole controller profile (plan 67 T3, extended by plan
    /// 71 M1): every value must be finite and inside the range the controller
    /// math is defined for. A profile accepted here is safe for `apply`,
    /// `look` and the save round-trip (one profile check for the live world
    /// and the reader). An inverted or negative `max_pitch` would invert the
    /// pitch clamp, a non-positive capsule/eye size or speed breaks the
    /// movement math; the capsule size, the speed tiers, the acceleration and
    /// the step height must also be consistent with each other so a profile
    /// written to a save always passes the reader.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_from(ProfileSource::Session)
    }

    /// [`Self::validate`] naming the source the values came from (`actor.ltx`,
    /// `save` or `session`) in front of the violated field (plan 71 M1).
    pub fn validate_from(&self, source: ProfileSource) -> Result<(), String> {
        self.check().map_err(|e| format!("{}: {e}", source.label()))
    }

    /// One constructor of a checked profile after every LTX, save and session
    /// coefficient has been applied (plan 71 M1): returns the profile only
    /// when [`Self::validate_from`] accepts it, otherwise an error naming the
    /// source and the violated field.
    pub fn validated(self, source: ProfileSource) -> Result<Self, String> {
        self.validate_from(source)?;
        Ok(self)
    }

    fn check(&self) -> Result<(), String> {
        let finite = |name: &str, v: f32| -> Result<f32, String> {
            if v.is_finite() {
                Ok(v)
            } else {
                Err(format!("Player config {name} is not finite ({v})"))
            }
        };
        let positive = |name: &str, v: f32| -> Result<(), String> {
            let v = finite(name, v)?;
            if v > 0.0 {
                Ok(())
            } else {
                Err(format!("Player config {name} must be positive ({v})"))
            }
        };
        let non_negative = |name: &str, v: f32| -> Result<(), String> {
            let v = finite(name, v)?;
            if v >= 0.0 {
                Ok(())
            } else {
                Err(format!("Player config {name} must not be negative ({v})"))
            }
        };
        let unit = |name: &str, v: f32| -> Result<(), String> {
            let v = finite(name, v)?;
            if (0.0..=1.0).contains(&v) {
                Ok(())
            } else {
                Err(format!("Player config {name} is outside 0..=1 ({v})"))
            }
        };
        positive("walk_speed", self.walk_speed)?;
        positive("run_speed", self.run_speed)?;
        positive("sprint_speed", self.sprint_speed)?;
        // Speed tiers: the run and sprint multipliers of `actor.ltx` must not
        // make the capsule slower than a walking start.
        if self.run_speed < self.walk_speed {
            return Err(format!(
                "Player config run_speed {} is below walk_speed {}",
                self.run_speed, self.walk_speed
            ));
        }
        if self.sprint_speed < self.walk_speed {
            return Err(format!(
                "Player config sprint_speed {} is below walk_speed {}",
                self.sprint_speed, self.walk_speed
            ));
        }
        positive("ground_accel", self.ground_accel)?;
        if self.ground_accel < MIN_GROUND_ACCEL {
            return Err(format!(
                "Player config ground_accel {} is below the minimum {MIN_GROUND_ACCEL} m/s^2",
                self.ground_accel
            ));
        }
        non_negative("ground_friction", self.ground_friction)?;
        unit("air_control", self.air_control)?;
        let gravity = finite("gravity", self.gravity)?;
        if gravity >= 0.0 {
            return Err(format!(
                "Player config gravity must be negative (downward), got {gravity}"
            ));
        }
        positive("jump_speed", self.jump_speed)?;
        positive("eye_height", self.eye_height)?;
        positive("capsule_half_height", self.capsule_half_height)?;
        positive("capsule_radius", self.capsule_radius)?;
        let half_height = finite("capsule_half_height", self.capsule_half_height)?;
        if !(MIN_CAPSULE_HALF_HEIGHT..=MAX_CAPSULE_HALF_HEIGHT).contains(&half_height) {
            return Err(format!(
                "Player config capsule_half_height {half_height} is outside \
                 {MIN_CAPSULE_HALF_HEIGHT}..={MAX_CAPSULE_HALF_HEIGHT} m"
            ));
        }
        let radius = finite("capsule_radius", self.capsule_radius)?;
        if !(MIN_CAPSULE_RADIUS..=MAX_CAPSULE_RADIUS).contains(&radius) {
            return Err(format!(
                "Player config capsule_radius {radius} is outside \
                 {MIN_CAPSULE_RADIUS}..={MAX_CAPSULE_RADIUS} m"
            ));
        }
        // Finite derived geometry: the capsule centre offset and the total
        // capsule height must stay representable, and the eye must sit inside
        // the capsule it belongs to.
        let center_offset = half_height + radius;
        if !center_offset.is_finite() || center_offset <= 0.0 {
            return Err(format!(
                "Player config capsule_half_height + capsule_radius offset is not finite ({center_offset})"
            ));
        }
        let capsule_height = 2.0 * center_offset;
        if !capsule_height.is_finite() {
            return Err(format!(
                "Player config capsule height from capsule_half_height + capsule_radius is not finite ({capsule_height})"
            ));
        }
        if self.eye_height > capsule_height {
            return Err(format!(
                "Player config eye_height {} is above the capsule height {capsule_height}",
                self.eye_height
            ));
        }
        let slope = finite("max_slope_deg", self.max_slope_deg)?;
        if !(0.0..=90.0).contains(&slope) {
            return Err(format!("Player config max_slope_deg is outside 0..=90 ({slope})"));
        }
        non_negative("max_step_height", self.max_step_height)?;
        // Step height consistency: the assist lifts the capsule by the step
        // height with the bottom-sphere arc, so the step cannot exceed the
        // capsule centre offset (stock 0.35 m of 0.90 m).
        if self.max_step_height > center_offset {
            return Err(format!(
                "Player config max_step_height {} exceeds the capsule centre offset {center_offset}",
                self.max_step_height
            ));
        }
        positive("step_rise_speed", self.step_rise_speed)?;
        if self.step_rise_speed < MIN_STEP_RISE_SPEED {
            return Err(format!(
                "Player config step_rise_speed {} is below the minimum {MIN_STEP_RISE_SPEED} m/s \
                 (a 60 Hz tick must lift at least 0.02 m)",
                self.step_rise_speed
            ));
        }
        non_negative("snap_to_ground", self.snap_to_ground)?;
        non_negative("mouse_sensitivity", self.mouse_sensitivity)?;
        let max_pitch = finite("max_pitch", self.max_pitch)?;
        if !(max_pitch > 0.0 && max_pitch <= std::f32::consts::FRAC_PI_2) {
            return Err(format!(
                "Player config max_pitch is outside (0, PI/2] ({max_pitch})"
            ));
        }
        let fov = finite("fov_y_deg", self.fov_y_deg)?;
        if !(fov > 0.0 && fov < 180.0) {
            return Err(format!("Player config fov_y_deg is outside (0, 180) ({fov})"));
        }
        finite("start_yaw", self.start_yaw)?;
        Ok(())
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
    /// * `run_coef` -> [`Self::run_speed`] scaled around the stock coefficient
    ///   (1.9): `DEFAULT_RUN_SPEED * run_coef / 1.9` (7.2 m/s stock);
    /// * `sprint_koef` -> [`Self::sprint_speed`] = `DEFAULT_SPRINT_SPEED *
    ///   sprint_koef / 2.2` (8.5 m/s stock).
    ///
    /// Gravity is not in `actor.ltx`: it is the X-Ray engine constant
    /// [`XRAY_GRAVITY`] (19.62 m/s^2) kept by [`Self::default`]. Keys that are
    /// missing, malformed or outside the accepted profile policy keep their
    /// default with a warning naming the source and the field (plan 71 M1):
    /// `air_control_param` outside `0..=1`, a scaled speed outside the
    /// controller policy (`run_speed`/`sprint_speed` below `walk_speed`), and
    /// the final profile always goes through the one shared
    /// [`Self::validated`] check, so a profile parsed here passes
    /// [`Self::validate`] and the save round-trip.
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
                // Plan 71 M1: the same 0..=1 policy the shared profile check
                // and the save reader enforce; an out-of-range value keeps the
                // default (like any malformed key) and is named in a warning
                // instead of producing a profile the reader would reject.
                "air_control_param" => {
                    if (0.0..=1.0).contains(&num) {
                        cfg.air_control = num;
                    } else {
                        log::warn!(
                            "actor.ltx: Player config air_control is outside 0..=1 ({num}); \
                             keeping the default {}",
                            cfg.air_control
                        );
                    }
                }
                "run_coef" if num > 0.0 => run_coef = Some(num),
                "sprint_koef" if num > 0.0 => sprint_koef = Some(num),
                _ => {}
            }
        }
        if let Some(k) = run_coef {
            let speed = DEFAULT_RUN_SPEED * (k / XRAY_RUN_COEF);
            if speed.is_finite() && speed >= cfg.walk_speed {
                cfg.run_speed = speed;
            } else {
                log::warn!(
                    "actor.ltx: Player config run_speed {} derived from run_coef = {k} is not \
                     accepted (finite and not below walk_speed {}); keeping the default {}",
                    speed,
                    cfg.walk_speed,
                    cfg.run_speed
                );
            }
        }
        if let Some(k) = sprint_koef {
            let speed = DEFAULT_SPRINT_SPEED * (k / XRAY_SPRINT_KOEF);
            if speed.is_finite() && speed >= cfg.walk_speed {
                cfg.sprint_speed = speed;
            } else {
                log::warn!(
                    "actor.ltx: Player config sprint_speed {} derived from sprint_koef = {k} is \
                     not accepted (finite and not below walk_speed {}); keeping the default {}",
                    speed,
                    cfg.walk_speed,
                    cfg.sprint_speed
                );
            }
        }
        // Plan 71 M1: one shared check of the final profile after every LTX
        // coefficient; a profile the controller/reader would refuse never
        // leaves this constructor (the defaults are used with a diagnostic).
        match cfg.validated(ProfileSource::ActorLtx) {
            Ok(valid) => valid,
            Err(e) => {
                log::warn!("{e}; using the default player profile");
                Self::default()
            }
        }
    }
}

/// Player input of one frame: local movement axes (`forward`/`strafe` in `-1..=1`),
/// run/sprint modifiers and the jump action (plan 96b §3, wave 96bM1).
///
/// Jump is delivered as an ordered press / hold / release triple instead of a
/// single edge, so the 60 Hz controller can measure the hold duration in full
/// input ticks (`crate::jump_input`):
/// * `jump` — Jump pressed this frame (edge; auto-repeat never sets it);
/// * `jump_held` — Jump is still down at this frame (not an edge);
/// * `jump_release` — Jump released this frame (edge).
///
/// A click shorter than one input tick carries both edges in the same frame
/// (`jump && jump_release`, `jump_held == false`); both are processed in
/// physical order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerInput {
    /// `+1` = forward (W), `-1` = backward (S).
    pub forward: f32,
    /// `+1` = right (D), `-1` = left (A).
    pub strafe: f32,
    /// Shift held: run speed (`run_speed`, 7.2 m/s).
    pub run: bool,
    /// Shift + Crouch (Ctrl/C) held: sprint tier (`sprint_speed`, 8.5 m/s).
    pub sprint: bool,
    /// Space pressed this frame (edge).
    pub jump: bool,
    /// Space still held at this frame (not an edge).
    pub jump_held: bool,
    /// Space released this frame (edge).
    pub jump_release: bool,
}

impl PlayerInput {
    /// Builds the input from the held-key predicate (WASD + Shift) and the
    /// edge-triggered jump flag (used by the movement unit tests; the app
    /// itself builds `PlayerInput` from `gwe-input` action state). A synthetic
    /// jump flag is a one-frame press: it is held for that frame and released
    /// by the next input without a release edge.
    #[allow(dead_code)]
    pub fn from_state(held: impl Fn(gwe_platform::Key) -> bool, jump: bool) -> Self {
        use gwe_platform::Key;
        let axis = |positive: Key, negative: Key| -> f32 {
            (if held(positive) { 1.0 } else { 0.0 }) - (if held(negative) { 1.0 } else { 0.0 })
        };
        let shift = held(Key::ShiftLeft) || held(Key::ShiftRight);
        let ctrl = held(Key::ControlLeft) || held(Key::ControlRight);
        Self {
            forward: axis(Key::KeyW, Key::KeyS),
            strafe: axis(Key::KeyD, Key::KeyA),
            run: shift,
            sprint: shift && ctrl,
            jump,
            jump_held: jump,
            jump_release: false,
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

/// Clamps `pitch` to `[-max_pitch, max_pitch]`. Plan 67 T3: the limit is the
/// absolute value of `max_pitch` (a negative or non-finite limit can never
/// invert or empty the clamp interval and panic `f32::clamp`), a non-finite
/// pitch collapses to level.
pub fn clamp_pitch(pitch: f32, max_pitch: f32) -> f32 {
    if !pitch.is_finite() {
        return 0.0;
    }
    let limit = if max_pitch.is_finite() {
        max_pitch.abs()
    } else {
        0.0
    };
    pitch.clamp(-limit, limit)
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
    wish_velocity_scaled(yaw, input, cfg, 1.0)
}

/// Like [`wish_velocity`] with an environment speed factor `speed_scale`
/// (foliage [`FOLIAGE_SPEED_SCALE`] and/or the water wade factor, which
/// multiply when the capsule is in both).
///
/// The raw input direction is normalized to at most unit length *before* the
/// factor is applied to the desired speed (plan 55/C4): a diagonal must keep
/// the medium slowdown (`0.72 * sqrt(2) > 1` used to clamp to full speed).
/// Analog partial input (`|dir| < 1`) and the direction are kept as they are.
pub fn wish_velocity_scaled(
    yaw: f32,
    input: &PlayerInput,
    cfg: &PlayerConfig,
    speed_scale: f32,
) -> Vec3 {
    let f = input.forward.clamp(-1.0, 1.0);
    let s = input.strafe.clamp(-1.0, 1.0);
    let mut dir = forward_xz(yaw) * f + right_xz(yaw) * s;
    let len_sq = dir.length_squared();
    if len_sq > 1.0 {
        dir = dir * (1.0 / len_sq.sqrt());
    }
    let speed = if input.sprint {
        cfg.sprint_speed
    } else if input.run {
        cfg.run_speed
    } else {
        cfg.walk_speed
    };
    let scale = if speed_scale.is_finite() {
        speed_scale.max(0.0)
    } else {
        1.0
    };
    dir * (speed * scale)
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

    /// Opt-in charged profile only. Existing backends retain instant jumps.
    fn jump_at_speed(&mut self, _speed: f32) -> Result<bool, String> {
        Err("charged jumps unsupported by player backend".into())
    }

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

    /// Full-volume clearance test of the player capsule (plan 55/C1): `true`
    /// when the upright capsule (`half_height`, `radius`) swept from `center`
    /// along `motion` touches no solid collider and no other character capsule,
    /// ignoring the player's own capsule. A zero `motion` is an overlap test at
    /// `center`.
    ///
    /// The step assist repositions the capsule without the kinematic
    /// controller, so it validates every segment it adds — the rise, the
    /// forward move, the descent and the final resting placement — with this
    /// query before accepting it. The default is conservative (`false`): a
    /// backend without a shape query refuses every step-assist placement
    /// instead of placing the capsule inside geometry; backends with a shape
    /// query override it.
    fn capsule_clear(&mut self, center: Vec3, motion: Vec3, half_height: f32, radius: f32) -> bool {
        let _ = (center, motion, half_height, radius);
        false
    }

    /// Updates only the backend's grounded flag of the character state (no
    /// position or velocity change). The controller uses it to keep the
    /// backend flag identical to [`Player::grounded`] — the single agreed
    /// support result of the tick that the next jump, the acceleration and
    /// the network state all read (plan 55/C2). Backends that store no flag
    /// keep the default no-op.
    fn set_grounded(&mut self, grounded: bool) {
        let _ = grounded;
    }
}

trait IceSurface {
    fn surface(&self, x: f32, z: f32) -> Option<f32>;
    fn contact(&self, feet: [f32; 3], down_speed: f32, dt: f32) -> Option<f32>;
}

impl IceSurface for gwe_render::snow_tracks::SnowTracks {
    fn surface(&self, x: f32, z: f32) -> Option<f32> {
        self.ice_surface(x, z)
    }

    fn contact(&self, feet: [f32; 3], down_speed: f32, dt: f32) -> Option<f32> {
        self.ice_contact(feet, down_speed, dt)
    }
}

struct IceMove<'a> {
    ice: &'a dyn IceSurface,
    vertical_speed: f32,
}

impl IceMove<'_> {
    fn resolve(
        &self,
        plan: &PreparedMove,
        outcome: &mut MoveOutcome,
        physics: &mut dyn PlayerPhysics,
        cfg: &PlayerConfig,
    ) {
        let offset = cfg.capsule_center_offset();
        let start = plan.start_center.y - offset;
        let feet = outcome.position - Vec3::Y * offset;
        let mut surface = None;
        let mut loaded = false;
        let mut support = None;
        let down_speed = if plan.was_grounded { 0. } else { (-self.vertical_speed).max(0.) };
        if !plan.jumped && (plan.was_grounded || self.vertical_speed <= 0.) {
            surface = self.ice.surface(feet.x, feet.z);
            if let Some(y) = surface {
                let top = y + PLAYER_CONTROLLER_OFFSET;
                let drop = if plan.was_grounded {
                    plan.rise_budget
                } else {
                    down_speed * plan.dt
                };
                let reachable = start - drop;
                // Ground snap can lower the capsule farther than this tick's
                // fall or step allowance. Check the allowance as well as the
                // pose after solid collision and step assistance.
                if start >= y && reachable <= top + 0.001 && feet.y <= top + 0.001 {
                    let mut center = outcome.position;
                    center.y = top + offset;
                    let shift = center - outcome.position;
                    if shift.length_squared() <= 1.0e-8
                        || physics.capsule_clear(outcome.position, shift, cfg.capsule_half_height, cfg.capsule_radius)
                    {
                        loaded = true;
                        if let Some(y) = self.ice.contact([feet.x, y, feet.z], down_speed, plan.dt) {
                            center.y = y + PLAYER_CONTROLLER_OFFSET + offset;
                            if physics.place_center(center, true).is_ok() {
                                outcome.position = center;
                                outcome.velocity = (center - plan.before_center) / plan.dt;
                                outcome.grounded = true;
                                support = Some(y);
                            }
                        }
                    }
                }
            }
        }
        if trace_ice_steps() {
            eprintln!(
                "ice step x={:.4} z={:.4} feet_before={:.4} feet_after={:.4} feet={:.4} down_speed={:.3} surface={surface:?} loaded={loaded} support={support:?} grounded={}",
                feet.x, feet.z, start, feet.y, outcome.position.y - offset, down_speed, outcome.grounded
            );
        }
    }
}

fn trace_ice_steps() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var("GWE_TRACE_STEPS").as_deref() == Ok("1"))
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
    // Completed locomotion cycles at the start and end of the last physics tick.
    // The local tuning never changes the capsule or resets the accumulated phase.
    pub(crate) gait_cycles: [f64; 2],
    step_length: f32,
    last_effort: MovementEffort,
    /// Remaining jump buffer time (s): a jump pressed while airborne (or while
    /// the grounded flag flickered) fires on the first grounded tick.
    jump_buffer: f32,
    /// Post-edge jump grace (s): time left in which a jump is still accepted
    /// after the capsule left a support without jumping (coyote time). Kept
    /// apart from [`Player::grounded`] on purpose: it is read only by the
    /// jump path, never by acceleration, friction or the network state.
    edge_grace: f32,
    /// Plan 96b §3 (M1): ordered press / hold / release accounting of the
    /// jump action over the 60 Hz input ticks (`h` full held ticks).
    jump_input: crate::jump_input::JumpInput,
    /// Result of the last 60 Hz input tick (a fresh press or a closed hold).
    jump_tick: crate::jump_input::JumpTick,
    /// Duration in full input ticks of the last closed jump hold (diagnostics
    /// and the one-shot jump decision of plan 96b §3; `None` before the first).
    last_jump_ticks: Option<u8>,
    charged: Option<ChargedJump>,
    swim: swim::SwimState,
}

/// Physical effort confirmed by the last controller step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MovementEffort {
    pub ground: Option<GroundEffort>,
    pub jumped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroundEffort {
    Stand,
    Walk,
    Run,
    Sprint,
}

// Only for rewind to a locally predicted ACK. Save/load, respawn and
// control changes must keep discarding the held key.
#[derive(Clone, Copy, Debug)]
pub(crate) struct JumpPrediction {
    input: crate::jump_input::JumpInput,
    tick: crate::jump_input::JumpTick,
    last: Option<u8>,
    charged: Option<ChargedJump>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ChargedJump {
    // Presentation only. Count the return on simulation ticks so a click
    // shorter than one render frame is still visible to the camera.
    release_age: u8,
    release_ticks: Option<u8>,
    in_flight: bool,
    recovery: u8,
}

fn jump_charge(ticks: u8) -> f32 {
    use crate::jump_input::{JUMP_CHARGE_TICKS, JUMP_SHORT_TICKS};
    let t = ticks.min(JUMP_CHARGE_TICKS).saturating_sub(JUMP_SHORT_TICKS) as f32
        / (JUMP_CHARGE_TICKS - JUMP_SHORT_TICKS) as f32;
    t * t * (3.0 - 2.0 * t)
}

fn takeoff_speed(max: f32, ticks: u8) -> f32 {
    let q = jump_charge(ticks);
    max * (0.64 + 0.36 * q).sqrt()
}

/// Between ordered step assistance and post-move correction. Only the
/// capsule solve itself is shared across peers, against one committed scene.
pub(crate) struct PreparedMove {
    pub(crate) hv: Vec3,
    before_center: Vec3,
    start_center: Vec3,
    dir: Vec3,
    adv: f32,
    dt: f32,
    rise_budget: f32,
    pre_lift: f32,
    max_drop: f32,
    supported: bool,
    step_ahead: bool,
    assist_on: bool,
    was_grounded: bool,
    jumped: bool,
    ground_effort: GroundEffort,
}

/// Persistent locomotion at a completed tick. Held input is deliberately
/// excluded: loading a save must not release a jump on behalf of the user.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionResume {
    pub gait: [f64; 2],
    pub charged: bool,
    pub in_flight: bool,
    pub recovery: u8,
}

impl MotionResume {
    pub fn valid(self) -> bool {
        let [a, b] = self.gait;
        a >= 0. && a <= b && b <= (1u64 << 48) as f64
            && self.recovery <= 18
            && (self.charged || (!self.in_flight && self.recovery == 0))
            && (!self.in_flight || self.recovery == 0)
    }
}

impl PlayerController {
    pub fn set_step_length(&mut self, metres: f32) {
        if metres.is_finite() && (1.0..=2.2).contains(&metres) {
            self.step_length = metres;
        }
    }

    fn cycle_distance(&self, speed: f32) -> f32 {
        // Extend the reach at a run and cap cadence at 4.5 contacts/sec.
        // Fixed-tick displacement, not desired speed, advances the phase.
        let extra = (speed - self.cfg.walk_speed).max(0.0);
        2.0 * (self.step_length + 0.18 * extra).max(speed / 4.5)
    }

    pub(crate) fn jump_prediction(&self) -> JumpPrediction {
        JumpPrediction {
            input: self.jump_input,
            tick: self.jump_tick,
            last: self.last_jump_ticks,
            charged: self.charged,
        }
    }

    pub(crate) fn rewind_jump(&mut self, snapshot: JumpPrediction) {
        if self.charged.is_some() == snapshot.charged.is_some() {
            self.jump_input = snapshot.input;
            self.jump_tick = snapshot.tick;
            self.last_jump_ticks = snapshot.last;
            self.charged = snapshot.charged;
        }
    }

    pub fn motion_resume(&self) -> MotionResume {
        MotionResume {
            gait: self.gait_cycles,
            charged: self.charged.is_some(),
            in_flight: self.charged.as_ref().is_some_and(|s| s.in_flight),
            recovery: self.charged.as_ref().map_or(0, |s| s.recovery),
        }
    }

    pub fn restore_motion(&mut self, data: MotionResume) -> Result<(), String> {
        if !data.valid() {
            return Err("invalid locomotion state".into());
        }
        self.reset_jump_hold();
        self.gait_cycles = data.gait;
        self.charged = data.charged.then_some(ChargedJump {
            in_flight: data.in_flight,
            recovery: data.recovery,
            ..Default::default()
        });
        Ok(())
    }


    /// Normalized visual anticipation. No collision, eye ray or aim offset.
    pub fn jump_preparation(&self) -> f32 {
        let Some(state) = &self.charged else { return 0. };
        let depth = |ticks| 0.375 + 0.625 * jump_charge(ticks);
        if self.jump_input.armed() {
            return depth(self.jump_input.ticks());
        }
        let Some(ticks) = state.release_ticks else { return 0. };
        let t = (state.release_age as f32 / 6.).min(1.);
        depth(ticks) * (1. - t * t * (3. - 2. * t))
    }

    /// Select once at local session start. Network commands lack hold edges.
    pub fn enable_charged_jump(&mut self) {
        self.charged.get_or_insert_with(Default::default);
    }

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
            gait_cycles: [0.0; 2],
            step_length: DEFAULT_STEP_LENGTH,
            last_effort: MovementEffort::default(),
            jump_buffer: 0.0,
            edge_grace: 0.0,
            jump_input: crate::jump_input::JumpInput::default(),
            jump_tick: crate::jump_input::JumpTick::default(),
            last_jump_ticks: None,
            charged: None,
            swim: swim::SwimState::default(),
        }
    }

    pub fn last_effort(&self) -> MovementEffort {
        self.last_effort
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
        self.player.position + Vec3::Y * (self.cfg.eye_height - self.swim.eye_drop[1])
    }

    /// Eye position of the render camera: the step start and end feet
    /// positions interpolated with `alpha` (`0..=1`, from
    /// [`crate::player_clock::FixedClock::alpha`]), so the 60 Hz physics state
    /// renders smoothly at any frame rate instead of juddering at 400+ FPS.
    pub fn interpolated_eye(&self, alpha: f32) -> Vec3 {
        let a = alpha.clamp(0.0, 1.0);
        let [before, after] = self.swim.eye_drop;
        self.prev_position.lerp(self.player.position, a)
            + Vec3::Y * (self.cfg.eye_height - (before + (after - before) * a))
    }
    /// Interpolated locomotion progress. Each full cycle has two foot contacts.
    pub fn gait_cycles_at(&self, alpha: f32) -> f64 {
        let [before, after] = self.gait_cycles;
        before + (after - before) * f64::from(alpha.clamp(0.0, 1.0))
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

    /// Remaining jump input buffer (seconds) — plan 44A save state accessor.
    pub fn jump_buffer(&self) -> f32 {
        self.jump_buffer
    }

    /// Restores the jump input buffer (seconds) from a save (sanitised:
    /// finite values are clamped to `0..=JUMP_BUFFER_SECS`, non-finite values
    /// become `0`). Plan 67 T3: the writer never emits a buffer outside the
    /// interval the reader accepts.
    pub fn set_jump_buffer(&mut self, seconds: f32) {
        self.jump_buffer = if seconds.is_finite() {
            seconds.clamp(0.0, JUMP_BUFFER_SECS)
        } else {
            0.0
        };
    }

    /// Remaining post-edge jump grace / coyote time (seconds). Plan 66 I4: the
    /// client prediction snapshots this timer into its command history so a
    /// restore + replay reproduces a jump pressed right after leaving a support.
    pub fn edge_grace(&self) -> f32 {
        self.edge_grace
    }

    /// Restores the post-edge jump grace (seconds, sanitised like the jump
    /// buffer) from a client prediction snapshot (plan 66 I4).
    pub fn set_edge_grace(&mut self, seconds: f32) {
        self.edge_grace = if seconds.is_finite() {
            seconds.clamp(0.0, EDGE_GRACE_SECS)
        } else {
            0.0
        };
    }

    /// Plan 96b §3 (M1): result of the last 60 Hz input tick — whether a new
    /// jump preparation started (`press`) and the duration in full held input
    /// ticks of a preparation closed by this tick (`release`).
    pub fn jump_tick(&self) -> crate::jump_input::JumpTick {
        self.jump_tick
    }

    /// Whether a jump preparation (press with support) is still open.
    pub fn jump_hold_armed(&self) -> bool {
        self.jump_input.armed()
    }

    /// Full 60 Hz input ticks the open jump preparation has been held (`h` of
    /// plan 96b §3; `0` when it is not armed).
    pub fn jump_hold_ticks(&self) -> u8 {
        self.jump_input.ticks()
    }

    /// Duration in full input ticks of the last closed jump hold (release, the
    /// 10-tick cap or a lost hold). Not persisted: the save/network state of
    /// the hold is plan 96b §5 (wave 96bM3).
    pub fn last_jump_ticks(&self) -> Option<u8> {
        self.last_jump_ticks
    }

    /// Drops an open jump preparation silently (pause, restore, teleport): the
    /// next jump needs a fresh press and the held key alone never re-arms.
    pub fn reset_jump_hold(&mut self) {
        if let Some(state) = self.charged.as_mut() {
            state.release_ticks = None;
        }
        self.jump_input.reset();
        self.jump_tick = crate::jump_input::JumpTick::default();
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
        self.apply_scaled(input, dt, physics, 1.0)
    }

    /// Like [`Self::apply`] with an environment speed factor `speed_scale`
    /// (foliage and water, which multiply). The factor scales the desired
    /// speed *after* the raw input direction is normalized, so a diagonal
    /// keeps the medium slowdown (plan 55/C4); network-replayed commands go
    /// through the same path and are never re-scaled.
    pub fn apply_scaled(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        physics: &mut dyn PlayerPhysics,
        speed_scale: f32,
    ) -> Result<MoveOutcome, String> {
        let _z = gwe_profiler::zone!("player/move");
        let plan = self.prepare_move(input, dt, physics, speed_scale)?;
        let outcome = physics.move_character(plan.hv, dt)?;
        Ok(self.finish_move(plan, outcome, physics, None))
    }

    fn apply_ice(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        scale: f32,
        world: &mut RapierPhysicsWorld,
        character: CharacterId,
        ice: Option<&dyn IceSurface>,
    ) -> Result<MoveOutcome, String> {
        let mut back = RapierPlayerPhysics { world, character };
        let Some(ice) = ice else {
            return self.apply_scaled(input, dt, &mut back, scale);
        };
        let _z = gwe_profiler::zone!("player/move");
        let plan = self.prepare_move(input, dt, &mut back, scale)?;
        let vertical_speed = back.world.character_state(character)
            .ok_or("missing player capsule")?.vertical_velocity + self.cfg.gravity * dt;
        let outcome = back.move_character(plan.hv, dt)?;
        Ok(self.finish_move(plan, outcome, &mut back, Some(IceMove { ice, vertical_speed })))
    }

    fn prepare_move(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        physics: &mut dyn PlayerPhysics,
        speed_scale: f32,
    ) -> Result<PreparedMove, String> {
        if !dt.is_finite() || dt <= 0.0 {
            return Err(format!("invalid player dt {dt}"));
        }
        let was_grounded = self.player.grounded;
        // Plan 96b §3 (M1): the ordered press / hold / release triple of the
        // jump action is accounted per 60 Hz input tick before the move; the
        // measured hold (`h` full ticks) is exposed to the impulse decision.
        let recovery = self.charged.as_ref().map_or(0, |state| state.recovery);
        if self.charged.is_some() && !was_grounded && self.jump_input.armed() {
            // Leaving support closes the preparation before another held tick.
            self.jump_tick = crate::jump_input::JumpTick {
                press: false,
                release: Some(self.jump_input.ticks()),
            };
            self.jump_input.reset();
        } else {
            self.jump_tick = self.jump_input.tick(input, was_grounded && recovery == 0);
        }
        if let Some(ticks) = self.jump_tick.release {
            self.last_jump_ticks = Some(ticks);
        }
        let wish = horizontal_part(wish_velocity_scaled(
            self.player.yaw,
            input,
            &self.cfg,
            speed_scale,
        ));
        let ground_effort = if wish.length_squared() <= 1.0e-8 {
            GroundEffort::Stand
        } else if input.sprint {
            GroundEffort::Sprint
        } else if input.run {
            GroundEffort::Run
        } else {
            GroundEffort::Walk
        };
        let mut hv = horizontal_part(self.player.horizontal_velocity);
        // Horizontal speed the previous tick actually applied: a capsule pressed
        // against an obstacle has (almost) none, and the step assist must not
        // pre-lift it then (the controller would snap it straight back down on
        // the next tick — a per-tick vertical bob at the obstacle).
        let applied_hv = hv.length();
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
        // The post-edge grace (`edge_grace`, coyote time) is a separate timer:
        // it only lets a jump through right after the capsule walked off a
        // support, and is cleared as soon as the player jumps.
        let charged = self.charged.is_some();
        let release = self.jump_tick.release;
        if charged && self.jump_tick.press {
            self.jump_buffer = 0.0;
        }
        if input.jump && (!charged || !was_grounded || recovery > 0) && recovery <= 3 {
            self.jump_buffer = JUMP_BUFFER_SECS;
        }
        let mut jumped = false;
        let ready = !charged || (recovery == 0 && (was_grounded || self.edge_grace > 0.0));
        if ready && (self.jump_buffer > 0.0 || (charged && release.is_some())) {
            let attempt = |backend: &mut dyn PlayerPhysics| {
                if charged {
                    backend.jump_at_speed(takeoff_speed(self.cfg.jump_speed, release.unwrap_or(0)))
                } else {
                    backend.jump()
                }
            };
            let mut ok = attempt(physics)?;
            if !ok && self.edge_grace > 0.0 {
                // The backend already reports airborne, but the capsule left
                // the support less than `edge_grace` ago: mark it supported
                // for this jump request and restore the flag if it refuses.
                physics.set_grounded(true);
                ok = attempt(physics)?;
                if !ok {
                    physics.set_grounded(false);
                }
            }
            if ok {
                self.jump_buffer = 0.0;
                jumped = true;
                self.edge_grace = 0.0;
                if charged {
                    self.jump_input.reset();
                }
            } else if charged {
                self.jump_buffer = 0.0;
            } else {
                self.jump_buffer = (self.jump_buffer - dt).max(0.0);
            }
        } else if charged && recovery == 0 {
            self.jump_buffer = (self.jump_buffer - dt).max(0.0);
        }
        let offset = self.cfg.capsule_center_offset();
        let half_height = self.cfg.capsule_half_height;
        let radius = self.cfg.capsule_radius;
        self.prev_position = self.player.position;
        let before_center = self.player.position + Vec3::new(0.0, offset, 0.0);
        let adv = hv.length() * dt;
        let dir = hv.normalize_or_zero();
        let rise_budget = (self.cfg.step_rise_speed * dt).max(0.0);
        // Plan 71 M1: the look-ahead plans the *reachable* advance, not the
        // wish speed. Over the look-ahead horizon the horizontal speed can
        // grow by at most `ground_accel * horizon`, so a profile with an
        // extreme speed/acceleration cannot ask for a grid of unbounded
        // length; `step_assist` bounds the rest with its sample/ray budget.
        let horizon_ticks = player_step::lookahead_ticks(self.cfg.max_step_height, rise_budget);
        let horizon = horizon_ticks as f32 * dt;
        let reachable_speed = (hv.length() + self.cfg.ground_accel * horizon).min(wish.length());
        let plan_advance = adv.max(reachable_speed * dt);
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
                plan_advance,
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
                // The pre-lift is only applied while the capsule is actually
                // advancing: pressed against an obstacle (the previous tick's
                // controller move was blocked) a lift would only be dropped
                // again on the next tick — a per-tick vertical bob at the
                // obstacle. The blocked-move fallback below still creeps the
                // capsule up a step from a standstill.
                if a.lift > 1.0e-4 && applied_hv > MIN_PRELIFT_SPEED {
                    let lifted = before_center + Vec3::new(0.0, a.lift, 0.0);
                    // Full-volume check of the added rise segment (plan 55/C1):
                    // the assist repositions the capsule without the controller,
                    // so the swept capsule must stay clear of geometry and of the
                    // other character capsules. On refusal the capsule keeps its
                    // last valid pose and the controller move runs without a lift.
                    if physics.capsule_clear(
                        before_center,
                        lifted - before_center,
                        half_height,
                        radius,
                    ) && physics.place_center(lifted, true).is_ok()
                    {
                        pre_lift = a.lift;
                        start_center = lifted;
                    }
                }
            }
        }
        Ok(PreparedMove {
            hv, before_center, start_center, dir, adv, dt, rise_budget, pre_lift,
            max_drop, supported, step_ahead, assist_on, was_grounded, jumped, ground_effort,
        })
    }

    fn finish_move(
        &mut self,
        plan: PreparedMove,
        mut outcome: MoveOutcome,
        physics: &mut dyn PlayerPhysics,
        ice: Option<IceMove<'_>>,
    ) -> MoveOutcome {
        let PreparedMove {
            hv, before_center, start_center, dir, adv, dt, rise_budget, pre_lift,
            max_drop, supported, step_ahead, assist_on, was_grounded, jumped, ground_effort,
        } = plan;
        let charged = self.charged.is_some();
        let offset = self.cfg.capsule_center_offset();
        let half_height = self.cfg.capsule_half_height;
        let radius = self.cfg.capsule_radius;
        // The pre-lift raised the capsule ahead of a step edge, but the
        // controller's ground snap pulls it straight back down onto the floor
        // below when it is still floating above the tread: keep at least the
        // pre-lifted height so climbing is a monotonic rise instead of a
        // per-step up/down bob (a 0.5-1 cm dip per stair, felt as a stumble).
        if pre_lift > 0.0 && outcome.position.y < start_center.y {
            let mut kept = outcome.position;
            kept.y = start_center.y;
            if physics.capsule_clear(
                outcome.position,
                kept - outcome.position,
                half_height,
                radius,
            ) && physics.place_center(kept, outcome.grounded).is_ok()
            {
                outcome = MoveOutcome {
                    position: kept,
                    velocity: (kept - before_center) / dt,
                    grounded: outcome.grounded,
                };
            }
        }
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
                    // Full-volume check of the added move (plan 55/C1): the
                    // fallback repositions the capsule directly, so validate the
                    // rise first, then the forward move at the raised height, and
                    // the final resting placement. A blocked move leaves the last
                    // valid pose (the controller outcome) in place.
                    let lift_vec = Vec3::new(0.0, move_vec.y, 0.0);
                    let forward_vec = move_vec - lift_vec;
                    let raised = center_after + lift_vec;
                    if physics.capsule_clear(center_after, lift_vec, half_height, radius)
                        && physics.capsule_clear(raised, forward_vec, half_height, radius)
                        && physics.place_center(center_new, true).is_ok()
                    {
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
            // Lowering the controller's rise is a reposition too: only accept it
            // when the swept capsule stays clear. The controller's own corner
            // slide can leave the capsule resting on a step edge, where a pure
            // vertical drop would enter the edge (plan 55/C1): then slide back
            // along the movement direction to the nearest clear pose at the
            // clamped height, so the rise stays smooth without ever placing the
            // capsule inside geometry. When even the full roll-back is blocked
            // the controller pose is kept as it is.
            let mut target = if physics.capsule_clear(
                outcome.position,
                c - outcome.position,
                half_height,
                radius,
            ) {
                Some(c)
            } else {
                None
            };
            if target.is_none() {
                let back_max = horizontal_part(outcome.position - start_center)
                    .dot(dir)
                    .max(0.0);
                let back_at = |s: f32| Vec3::new(c.x - dir.x * s, c.y, c.z - dir.z * s);
                if back_max > 1.0e-4
                    && physics.capsule_clear(
                        outcome.position,
                        back_at(back_max) - outcome.position,
                        half_height,
                        radius,
                    )
                {
                    let (mut lo, mut hi) = (0.0f32, back_max);
                    for _ in 0..8 {
                        let mid = 0.5 * (lo + hi);
                        if physics.capsule_clear(
                            outcome.position,
                            back_at(mid) - outcome.position,
                            half_height,
                            radius,
                        ) {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    target = Some(back_at(hi));
                }
            }
            if let Some(c) = target {
                if physics.place_center(c, true).is_ok() {
                    outcome = MoveOutcome {
                        position: c,
                        velocity: (c - before_center) / dt,
                        grounded: outcome.grounded,
                    };
                }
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
                // `surface_below` returns the absolute surface height, and the
                // capsule rests with its feet one controller skin gap
                // (`PLAYER_CONTROLLER_OFFSET`) above that surface, so the
                // distance left to descend is `feet - (surface + skin)`: both
                // terms are feet heights and the capsule centre offset is not
                // subtracted a second time (plan 55/C2).
                let feet = center.y - offset;
                let follow = self.cfg.max_step_height + self.cfg.snap_to_ground;
                if let Some(surface) = physics.surface_below(center, offset + follow + 0.05) {
                    let gap = feet - (surface + PLAYER_CONTROLLER_OFFSET);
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
                // The descent is a reposition: validate the swept capsule down
                // to the resting pose before accepting it (plan 55/C1).
                if physics.capsule_clear(
                    outcome.position,
                    center - outcome.position,
                    half_height,
                    radius,
                ) && physics.place_center(center, true).is_ok()
                {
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
        if let Some(ice) = ice {
            ice.resolve(&plan, &mut outcome, physics, &self.cfg);
        }
        // One agreed support result for the tick (plan 55/C2): the controller
        // flag, the backend character state (which the next jump asks) and
        // the network state all read this single value.
        physics.set_grounded(outcome.grounded);
        if let Some(state) = self.charged.as_mut() {
            if jumped {
                state.release_ticks = Some(self.jump_tick.release.unwrap_or(0));
                state.release_age = 0;
            } else if outcome.grounded || state.release_age >= 5 {
                state.release_ticks = None;
            } else {
                state.release_age += 1;
            }
            state.recovery = state.recovery.saturating_sub(1);
            state.in_flight |= jumped && !outcome.grounded;
            if !was_grounded && outcome.grounded {
                // Prior airborne velocity, before the contact solver clips it.
                if self.player.velocity.y < -8.0 {
                    state.recovery = 18;
                } else if state.in_flight {
                    state.recovery = 12;
                }
                state.in_flight = false;
                if state.recovery > 0 {
                    self.jump_buffer = 0.0;
                }
            }
        }
        // Post-edge jump grace: refreshed while the capsule is supported,
        // counted down once it is airborne without jumping. A separate timer,
        // never part of the grounded flag above.
        if outcome.grounded || (charged && was_grounded && !jumped) {
            // The loss tick still began on support. Count six subsequent
            // opportunities, without leaking a seventh from f32 roundoff.
            self.edge_grace = EDGE_GRACE_SECS;
        } else {
            self.edge_grace = (self.edge_grace - dt).max(0.0);
            if charged && self.edge_grace < 1e-6 {
                self.edge_grace = 0.0;
            }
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
        let after = self.gait_cycles[1];
        self.gait_cycles[0] = after;
        let travel = horizontal_part(self.player.position - self.prev_position)
            .dot(dir)
            .clamp(0.0, adv);
        self.last_effort = MovementEffort {
            ground: (was_grounded && outcome.grounded && !jumped).then_some(
                if travel > 0.0001 { ground_effort } else { GroundEffort::Stand }
            ),
            jumped,
        };
        if was_grounded && outcome.grounded && !jumped && adv > 0.15 * dt {
            // Credit only the part of the confirmed travel along the motor's
            // intended motion, capped at its requested distance. Air travel,
            // passive movement and position changes outside this tick add no steps.
            let speed = adv / dt;
            let stride = self.cycle_distance(speed);
            self.gait_cycles[1] = after + f64::from(travel / stride);
        }
        outcome
    }

    /// Resets the movement state to `feet` with zero velocity and cleared jump buffer
    /// (additive helper for network reconciliation / server peer spawn; offline stepping
    /// never calls it).
    pub fn reset_to(&mut self, feet: Vec3, yaw: f32, pitch: f32) {
        self.player.position = feet;
        self.prev_position = feet;
        self.gait_cycles = [0.0; 2];
        self.last_effort = MovementEffort::default();
        self.player.velocity = Vec3::ZERO;
        self.player.horizontal_velocity = Vec3::ZERO;
        self.player.grounded = false;
        self.player.yaw = yaw;
        self.player.pitch = pitch;
        self.jump_buffer = 0.0;
        self.edge_grace = 0.0;
        self.reset_jump_hold();
        self.swim = swim::SwimState::default();
        if let Some(state) = self.charged.as_mut() {
            *state = ChargedJump::default();
        }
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
        // Magnify the same rays as Primary. A forward offset (even on the
        // sight axis) moves the near plane through cover and shifts edges
        // against distant targets when peeking around a corner.
        v.camera.position = eye;
        v.camera.target = eye + dir;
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

    fn jump_at_speed(&mut self, speed: f32) -> Result<bool, String> {
        if !speed.is_finite() || speed <= 0.0 {
            return Err(format!("invalid jump speed {speed}"));
        }
        if !self.jump()? {
            return Ok(false);
        }
        // Keep Rapier's support check and cached support. Override only this
        // impulse before movement, leaving the character descriptor intact.
        let mut state = self.world.character_resume_state(self.character)
            .ok_or_else(|| "missing player capsule after jump".to_string())?;
        state.vertical_velocity = speed;
        self.world.set_character_resume_state(self.character, &state)
            .map_err(|e| format!("jump velocity: {e}"))?;
        Ok(true)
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

    fn set_grounded(&mut self, grounded: bool) {
        // Only the flag changes: position and vertical velocity stay as the
        // controller left them, so a jump right after a step-assist hold sees
        // the same support result the controller reports (plan 55/C2).
        if let Some(mut state) = self.world.character_state(self.character) {
            if state.grounded != grounded {
                state.grounded = grounded;
                let _ = self.world.set_character_state(self.character, &state);
            }
        }
    }

    fn capsule_clear(&mut self, center: Vec3, motion: Vec3, half_height: f32, radius: f32) -> bool {
        // Same colliders the `ControllerMode::Full` controller collides with:
        // world geometry, dynamic bodies and the other characters' capsules;
        // the player's own capsule and sensor colliders are skipped.
        self.world
            .capsule_sweep(
                to_p(center),
                to_p(motion),
                half_height,
                radius,
                Some(self.character),
            )
            .is_none()
    }
}

/// Builds the level physics world plus the soft foliage field: reads/parses
/// `level.cform`, classifies bush / leaf cards out of the solid trimesh
/// (`gamemtl.xr` materials `materials\bush` / `materials\bush_sux`; fallback
/// ids 37/95 with geometric validation when the table is missing), creates
/// the static trimesh body of the solid faces and steps once so the broad
/// phase sees it.
pub fn load_level_physics_with_foliage(
    root_path: &str,
    level: &str,
    cfg: &PlayerConfig,
) -> Result<(RapierPhysicsWorld, FoliageField), String> {
    level_physics(root_path, level, cfg, None, false)
}

fn level_physics(
    root_path: &str,
    level: &str,
    cfg: &PlayerConfig,
    prepared: Option<&CformMesh>,
    prepare_ice: bool,
) -> Result<(RapierPhysicsWorld, FoliageField), String> {
    let _z = gwe_profiler::zone!("player/load_level");
    let root = AssetRoot::open(root_path).map_err(|e| format!("asset root: {e}"))?;
    let vpath = format!("levels/{level}/level.cform");
    let owned;
    let mesh = if let Some(mesh) = prepared {
        mesh
    } else {
        let data = root.read(&vpath).map_err(|e| format!("read {vpath}: {e}"))?;
        owned = CformMesh::parse(&data).map_err(|e| format!("parse {vpath}: {e}"))?;
        &owned
    };
    if mesh.vertices.is_empty() || mesh.faces.is_empty() {
        return Err(format!("cform '{vpath}' has no geometry"));
    }
    let materials = root
        .read("gamemtl.xr")
        .ok()
        .and_then(|b| parse_gamemtl_lenient(&b));
    let veg = classify_cform(mesh, materials.as_ref());
    let mut trimesh = build_cform_trimesh(mesh, &veg.solid_faces);
    gwe_sim::spawn_collision::append_with_materials(&root, level, &mut trimesh, materials.as_ref());
    let liquid = prepare_ice.then(|| materials.as_ref()
        .map_or_else(Default::default, |table| trimesh.split_passable_water(table)));
    let (solid_verts, indices) = (trimesh.vertices, trimesh.indices);
    if indices.is_empty() {
        return Err(format!("cform '{vpath}': no valid triangles"));
    }
    let verts: Vec<PVec3> = solid_verts
        .iter()
        .map(|v| PVec3::new(v[0], v[1], v[2]))
        .collect();
    let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    let level_body = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::trimesh(verts, indices))
                .with_material(0.9, 0.0),
        )
        .map_err(|e| format!("trimesh body rejected: {e}"))?;
    if let Some(liquid) = liquid {
        gwe_sim::spawn_collision::install_liquid_sheet(&mut world, liquid, materials.as_ref())?;
    }
    if let Some(table) = materials {
        world.set_triangle_materials(
            level_body,
            trimesh.surfaces.iter().map(|s| s.material),
            table.materials.iter().map(|m| (m.id, m.name.as_str())),
        );
    }
    drop(trimesh.surfaces);
    world.step(1.0 / 60.0);
    let foliage = FoliageField::from_cform(mesh, &veg.foliage_faces, FOLIAGE_MARGIN);
    Ok((world, foliage))
}

/// Builds the level physics world for the player (solid faces only): reads /
/// parses `level.cform`, creates the static trimesh body and steps once so
/// the broad phase sees it.
#[allow(dead_code)]
pub fn load_level_physics(
    root_path: &str,
    level: &str,
    cfg: &PlayerConfig,
) -> Result<RapierPhysicsWorld, String> {
    load_level_physics_with_foliage(root_path, level, cfg).map(|(world, _)| world)
}

/// Free horizontal room around a candidate capsule (the sim's spawn
/// clearance probe): 8 directions at three heights, `radius + 0.1 m` required.
///
/// Cheap prefilter of the spawn search only (plan 55/C6): the probes miss a
/// thin post between two ray directions, and a ray cast from outside the
/// capsule stops at the first obstacle it meets, so an outer wall can hide one
/// inside the capsule. The final pose is always validated by
/// [`spawn_pose_valid`] / [`spawn_capsule_clear`].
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

/// Gap kept between the capsule bottom and the floor at spawn (m).
pub const SPAWN_GAP: f32 = 0.05;
/// Lowest `normal.y` of a floor the spawn search accepts as walkable (~41
/// degrees, inside the 48 degree controller slope limit).
pub const SPAWN_WALKABLE_NORMAL_Y: f32 = 0.75;
/// Extra horizontal separation kept between two reserved spawn slots beyond
/// the capsule diameter (m).
pub const SPAWN_SLOT_MARGIN: f32 = 0.08;
/// Deterministic radius layers of the spawn search around the focus (m).
const SPAWN_LAYERS: [f32; 8] = [0.0, 1.5, 3.0, 5.0, 8.0, 12.0, 16.0, 24.0];
/// Ring samples per layer: coarse pass, then the refinement pass.
const SPAWN_RING_COARSE: usize = 12;
const SPAWN_RING_FINE: usize = 24;
/// Heights of the downward floor probes, in focus radii.
const SPAWN_PROBE_HEIGHTS: [f32; 5] = [0.0, 0.25, 0.5, -0.25, 1.0];
/// Lift steps tried when the resting capsule touches the floor under it
/// (slopes / trimesh seams); the last step stays inside the ground-snap reach.
const SPAWN_LIFT_STEPS: usize = 4;
/// Height of one lift step (m).
const SPAWN_LIFT_STEP: f32 = 0.05;

/// Result of a spawn search (plan 55/C6): the capsule centre and whether it
/// came from the opt-in diagnostic forced fallback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpawnPose {
    /// Capsule centre (metres).
    pub center: PVec3,
    /// `true` only when [`SpawnOptions::allow_forced`] returned a raw floor hit
    /// without the full-volume validation.
    pub forced: bool,
}

/// Opt-in policy of a player spawn (plan 55/C6).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpawnOptions {
    /// Diagnostic forced spawn: when no validated slot exists, return the best
    /// raw floor hit with `SpawnPose::forced = true` instead of failing.
    /// Default `false`: the spawn returns an explicit error.
    pub allow_forced: bool,
}

/// Reservation table of spawn slots shared by every player spawned into one
/// physics world (plan 55/C6).
///
/// A character capsule created in the world only becomes visible to the
/// physics queries after the next world step, so two players spawned in the
/// same tick would both pass the capsule clearance check at the same spot.
/// Every spawn records its validated centre here under its owner key and the
/// next spawn rejects candidates closer than the capsule separation, until the
/// owner is released (peer left / dropped) or renamed (session resume).
#[derive(Clone, Debug, Default)]
pub struct SpawnReserve {
    slots: Vec<(u64, PVec3)>,
}

impl SpawnReserve {
    /// Empty reservation table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of reserved slots.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// `true` when no slot is reserved.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Drops every reservation (full restore of a saved player set).
    pub fn clear(&mut self) {
        self.slots.clear();
    }

    /// Reserves `center` for `owner` (replacing an earlier slot of the same owner).
    pub fn reserve(&mut self, owner: u64, center: PVec3) {
        self.release(owner);
        self.slots.push((owner, center));
    }

    /// Releases the slot held by `owner`; returns whether one was held.
    pub fn release(&mut self, owner: u64) -> bool {
        let before = self.slots.len();
        self.slots.retain(|(o, _)| *o != owner);
        before != self.slots.len()
    }

    /// Moves the slot of `old` to `new` (reconnect keeps the same capsule).
    pub fn rename(&mut self, old: u64, new: u64) -> bool {
        if old == new {
            return self.slots.iter().any(|(o, _)| *o == old);
        }
        let Some(slot) = self.slots.iter_mut().find(|(o, _)| *o == old) else {
            return false;
        };
        slot.0 = new;
        true
    }

    /// Reserved centre of `owner`.
    pub fn slot_of(&self, owner: u64) -> Option<PVec3> {
        self.slots.iter().find(|(o, _)| *o == owner).map(|(_, c)| *c)
    }

    /// Whether `center` collides with a reserved slot: the vertical intervals
    /// of the two capsules overlap (`|dy| < capsule height`) and the horizontal
    /// centre distance is below the capsule diameter plus [`SPAWN_SLOT_MARGIN`].
    pub fn conflicts(&self, center: PVec3, cfg: &PlayerConfig) -> bool {
        let separation = 2.0 * cfg.capsule_radius + SPAWN_SLOT_MARGIN;
        let height = 2.0 * cfg.capsule_center_offset();
        self.slots.iter().any(|(_, c)| {
            (c.y - center.y).abs() < height
                && (c.x - center.x).powi(2) + (c.z - center.z).powi(2) < separation * separation
        })
    }
}

/// Full-volume capsule clearance of a pose (plan 55/C6): the upright capsule
/// at `center` must not overlap any solid collider — world geometry, dynamic
/// bodies and other characters' capsules, the same masks the
/// `ControllerMode::Full` controller collides with (sensors are skipped). No
/// character is excluded: at spawn the own capsule does not exist yet, so every
/// character is an obstacle.
pub fn spawn_capsule_clear(world: &RapierPhysicsWorld, center: PVec3, cfg: &PlayerConfig) -> bool {
    world
        .capsule_sweep(
            center,
            PVec3::ZERO,
            cfg.capsule_half_height,
            cfg.capsule_radius,
            None,
        )
        .is_none()
}

/// Stable support of a pose: a walkable floor ([`SPAWN_WALKABLE_NORMAL_Y`])
/// below the capsule within the spawn gap plus the controller ground-snap
/// reach. Uses the world-only ray, so a neighbouring capsule never hides the
/// floor.
pub fn spawn_support_ok(world: &RapierPhysicsWorld, center: PVec3, cfg: &PlayerConfig) -> bool {
    let reach = cfg.capsule_center_offset() + SPAWN_GAP + cfg.snap_to_ground;
    let hit = world.cast_ray_world(center, PVec3::new(0.0, -1.0, 0.0), reach);
    hit.hit && hit.normal.y >= SPAWN_WALKABLE_NORMAL_Y && hit.distance <= reach
}

/// Full validation of a spawn pose (plan 55/C6): capsule clearance plus stable
/// support.
pub fn spawn_pose_valid(world: &RapierPhysicsWorld, center: PVec3, cfg: &PlayerConfig) -> bool {
    spawn_capsule_clear(world, center, cfg) && spawn_support_ok(world, center, cfg)
}

/// One pass of the spawn search over the radius layers: returns the best
/// validated capsule centre of the pass. `best_any` collects the best raw
/// walkable floor hit for the opt-in forced fallback; `rejected` counts the
/// candidates the full-volume validation refused.
fn spawn_search_pass(
    world: &RapierPhysicsWorld,
    focus: ViewFocus,
    cfg: &PlayerConfig,
    reserve: Option<&SpawnReserve>,
    ring: usize,
    best_any: &mut Option<(f32, PVec3)>,
    rejected: &mut usize,
) -> Option<(f32, PVec3)> {
    let offset = cfg.capsule_center_offset();
    let r = focus.radius.max(1.0);
    let center = focus.center;
    let max_down = r * 6.0 + 50.0;
    let mut best: Option<(f32, PVec3)> = None;
    for &rad in &SPAWN_LAYERS {
        let steps = if rad == 0.0 { 1 } else { ring };
        for s in 0..steps {
            let ang = s as f32 * std::f32::consts::TAU / steps as f32;
            let x = center.x + rad * ang.cos();
            let z = center.z + rad * ang.sin();
            for k in SPAWN_PROBE_HEIGHTS {
                let origin = PVec3::new(x, center.y + r * k, z);
                let hit = world.cast_ray(origin, PVec3::new(0.0, -1.0, 0.0), max_down);
                if !hit.hit || hit.normal.y < SPAWN_WALKABLE_NORMAL_Y {
                    continue;
                }
                let base = PVec3::new(hit.point.x, hit.point.y + offset + SPAWN_GAP, hit.point.z);
                let dx = base.x - center.x;
                let dz = base.z - center.z;
                let dy = (hit.point.y - center.y).abs();
                let score = (dx * dx + dz * dz).sqrt() + 2.0 * dy;
                if best_any.map_or(true, |(b, _)| score < b) {
                    *best_any = Some((score, base));
                }
                if best.is_some_and(|(b, _)| score >= b) {
                    continue;
                }
                // Cheap prefilters stay: the head ray and the horizontal
                // clearance probe reject obvious clutter before the shape query.
                let head = world.cast_ray(
                    PVec3::new(base.x, base.y + cfg.capsule_half_height, base.z),
                    PVec3::new(0.0, 1.0, 0.0),
                    cfg.capsule_radius + 0.15,
                );
                if head.hit || !spawn_clearance_ok(world, base, cfg) {
                    *rejected += 1;
                    continue;
                }
                // Final pose: full-volume validation. A capsule resting on a
                // slope or a trimesh seam touches the surface under it, so a few
                // lift steps (within the ground-snap reach) are tried first.
                let mut placed = None;
                for lift in 0..=SPAWN_LIFT_STEPS {
                    let c = PVec3::new(base.x, base.y + lift as f32 * SPAWN_LIFT_STEP, base.z);
                    if spawn_pose_valid(world, c, cfg)
                        && reserve.map_or(true, |reserve| !reserve.conflicts(c, cfg))
                    {
                        placed = Some(c);
                        break;
                    }
                }
                match placed {
                    Some(c) => best = Some((score, c)),
                    None => *rejected += 1,
                }
            }
        }
    }
    best
}

/// Finds a validated spawn capsule centre near the level focus (plan 55/C6).
///
/// Downward floor probes on rings around the focus XZ ([`SPAWN_LAYERS`] radius
/// layers, [`SPAWN_PROBE_HEIGHTS`] heights) pick walkable hits
/// (`normal.y >= SPAWN_WALKABLE_NORMAL_Y`); the cheap head ray and the
/// 8-direction clearance probe of [`spawn_clearance_ok`] prefilter them. The
/// final pose must pass the full-volume validation [`spawn_pose_valid`]
/// (capsule clearance against the same masks as the controller, stable
/// support) and must not collide with a slot reserved in `reserve`. Candidates
/// are scored by `horizontal distance + 2 * |height gap|` to the focus, so a
/// deep pit straight below the focus loses against a real floor near it.
///
/// The search is deterministic and layered: a coarse pass (12 points per ring)
/// over every radius layer, then a refinement pass (24 points per ring) when
/// the coarse pass found nothing. When no validated slot exists in the layers
/// the call fails with an explicit error; with [`SpawnOptions::allow_forced`]
/// it returns the best raw floor hit marked `forced` instead (diagnostics only,
/// never the default).
pub fn find_spawn_pose(
    world: &RapierPhysicsWorld,
    focus: ViewFocus,
    cfg: &PlayerConfig,
    reserve: Option<&SpawnReserve>,
    options: SpawnOptions,
) -> Result<SpawnPose, String> {
    let _z = gwe_profiler::zone!("player/spawn_search");
    let mut best_any: Option<(f32, PVec3)> = None;
    let mut rejected = 0usize;
    let best = spawn_search_pass(
        world,
        focus,
        cfg,
        reserve,
        SPAWN_RING_COARSE,
        &mut best_any,
        &mut rejected,
    )
    .or_else(|| {
        spawn_search_pass(
            world,
            focus,
            cfg,
            reserve,
            SPAWN_RING_FINE,
            &mut best_any,
            &mut rejected,
        )
    });
    if let Some((_, center)) = best {
        return Ok(SpawnPose {
            center,
            forced: false,
        });
    }
    if options.allow_forced {
        if let Some((_, center)) = best_any {
            log::warn!(
                "player spawn: no validated capsule near ({:.1}, {:.1}, {:.1}); forced spawn at ({:.1}, {:.1}, {:.1})",
                focus.center.x,
                focus.center.y,
                focus.center.z,
                center.x,
                center.y,
                center.z
            );
            return Ok(SpawnPose {
                center,
                forced: true,
            });
        }
    }
    let max_radius = SPAWN_LAYERS[SPAWN_LAYERS.len() - 1];
    if best_any.is_none() && rejected == 0 {
        Err(format!(
            "no walkable floor found near ({:.1}, {:.1}, {:.1}) within {:.0} m",
            focus.center.x, focus.center.y, focus.center.z, max_radius
        ))
    } else {
        Err(format!(
            "no free player capsule near ({:.1}, {:.1}, {:.1}): {} candidate(s) rejected by the capsule/support/reserve checks within {:.0} m ({} layers)",
            focus.center.x,
            focus.center.y,
            focus.center.z,
            rejected,
            max_radius,
            SPAWN_LAYERS.len()
        ))
    }
}

/// Finds a walkable spawn capsule centre near the level focus: the validated
/// result of [`find_spawn_pose`] with no reservation and no forced fallback
/// (`None` when no free capsule exists). Kept for existing callers.
pub fn find_spawn_center(
    world: &RapierPhysicsWorld,
    focus: ViewFocus,
    cfg: &PlayerConfig,
) -> Option<PVec3> {
    find_spawn_pose(world, focus, cfg, None, SpawnOptions::default())
        .ok()
        .map(|pose| pose.center)
}

/// Player character controller inside the physics world.
pub struct PlayerSystem {
    pub controller: PlayerController,
    /// Handle of the player's character controller in the physics world.
    pub character: CharacterId,
    /// Backend of the standalone player world (when no shared sim world is used).
    own_world: Option<RapierPhysicsWorld>,
    // Last two confirmed contacts, indexed by half-cycle parity. The render
    // interpolation may still show the preceding step after a long frame.
    step_materials: [Option<u16>; 2],
    snow: Option<gwe_render::snow_tracks::SnowTracks>,
    step_snow: [gwe_render::snow_tracks::SnowFooting; 2],
    /// Soft foliage volume (bush / leaf cards, non-solid): the capsule is
    /// slowed to [`FOLIAGE_SPEED_SCALE`] while it overlaps this field.
    foliage: FoliageField,
    /// Water surface height grid of the level: the capsule is slowed while
    /// its feet are under water (`WaterField::wade_speed_scale`, 0.72 deep).
    water: WaterField,
    /// Fixed 60 Hz accumulator of the player step.
    clock: FixedClock,
    /// Render interpolation factor (`0..=1`) between the previous and the
    /// current physics position.
    alpha: f32,
    /// Jump press latched across render frames that ran zero physics steps
    /// (high FPS): the edge is consumed by the first 60 Hz step that runs.
    pending_jump: bool,
    auto_move: Option<bool>,
    standalone_tick: u64,
    /// Plan 66 I3: display-only reconciliation offset added to the rendered
    /// eye position. The physical capsule always holds the reconciled pose;
    /// the residual kept here only smooths the camera transition.
    view_offset: Vec3,
}

/// Stable for large save ticks as well as a fresh world. Tick one is the
/// first command. Fractional render frames never advance this tape.
pub fn synthetic_input(tick: u64, charged: bool) -> PlayerInput {
    let phase = tick % 360;
    PlayerInput {
        forward: 1.0,
        strafe: if tick % 240 > 120 { 0.5 } else { 0.0 },
        run: true,
        sprint: false,
        jump: tick % 180 == 30,
        jump_held: if charged { (210..=220).contains(&phase) } else { tick % 180 == 30 },
        jump_release: charged && matches!(phase, 30 | 221),
    }
}

/// Shared map layer used for player placement and daylight exclusion.
pub fn underground_map(maps: &str, level: &str) -> bool {
    let mut selected = false;
    for line in maps.lines() {
        let line = line.split(';').next().unwrap_or_default().trim();
        if let Some(section) = line.strip_prefix('[') {
            selected = section.split(']').next().unwrap_or_default().trim().eq_ignore_ascii_case(level);
        } else if selected {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("pda_map_layer") {
                    return value.trim().eq_ignore_ascii_case("underground");
                }
            }
        }
    }
    false
}

// A downward ray from the visual bounds can land on the outside of a lab.
// Prefer an open, central AI cell and let the usual capsule probes validate it.
pub fn underground_focus(root_path: &str, level: &str) -> Option<ViewFocus> {
    let root = AssetRoot::open(root_path).ok()?;
    let maps = root.read("configs/game_maps_single.ltx").ok()?;
    if !underground_map(&String::from_utf8_lossy(&maps), level) {
        return None;
    }
    let bytes = root.read(&format!("levels/{level}/level.ai")).ok()?;
    let graph = gwe_nav::NavGraph::parse_level_ai_lazy(&bytes).ok()?;
    let count = graph.node_count() as u32;
    if count == 0 {
        return None;
    }
    let position = |id| Vec3::from_array(graph.node_position(id));
    let mean = (0..count).map(position).sum::<Vec3>() / count as f32;
    let center = (0..count)
        .filter(|&id| graph.node_links(id).iter().all(|&link| link < count))
        .map(position)
        .filter(|p| p.is_finite())
        .min_by(|a, b| a.distance_squared(mean).total_cmp(&b.distance_squared(mean)))?;
    Some(ViewFocus { center, radius: 2.0 })
}

#[test]
fn underground_focus_uses_walkable_graph_instead_of_roof() {
    let maps = "[factory]\n[labx8]\npda_map_layer = underground ; lab\n[outdoor]";
    assert!(underground_map(maps, "labx8"));
    assert!(!underground_map(maps, "factory"));
    assert!(!underground_map(maps, "outdoor"));
    let root = "D:/Games/GlobalWarRust";
    if std::path::Path::new(root).join("gamedata/levels/labx8/level.ai").exists() {
        let focus = underground_focus(root, "labx8").expect("lab navigation");
        assert!(focus.center.y < -7.0);
        assert!(underground_focus(root, "factory").is_none());
    }
}

impl PlayerSystem {
    /// Local worlds only. Network prediction and server replay have no
    /// authoritative climate stream yet.
    pub fn set_snow_tracks(&mut self, snow: gwe_render::snow_tracks::SnowTracks) {
        self.snow = Some(snow);
    }

    /// Shared local climate state for the other actors in this fixed tick.
    pub fn climate_tracks(&self) -> Option<&gwe_render::snow_tracks::SnowTracks> {
        self.snow.as_ref()
    }

    pub fn swimming(&self) -> bool {
        self.controller.swim.active
    }

    /// The local player is currently climbing out of open water onto ice.
    pub fn climbing_ice(&self) -> bool {
        self.controller.swim.ice_exit.is_some()
    }

    pub fn step_snow(&self) -> [gwe_render::snow_tracks::SnowFooting; 2] {
        self.step_snow
    }

    fn on_snow(&self) -> bool {
        let feet = self.controller.player.position;
        self.snow.as_ref().is_some_and(|s| s.active())
            && self.controller.player.grounded
            && !self.water.surface_y(feet.x, feet.z).is_some_and(|y| y > feet.y)
    }

    /// Place the destination world's existing capsule near an all.spawn marker.
    /// Drop onto the local floor only, never search another storey on failure.
    pub fn arrive(
        &mut self,
        shared: Option<&mut RapierPhysicsWorld>,
        feet: [f32; 3],
        angle: [f32; 3],
    ) -> Result<(), String> {
        let marker = Vec3::from(feet);
        if !marker.is_finite() || !Vec3::from(angle).is_finite() {
            return Err("invalid arrival marker".into());
        }
        let world = shared.or(self.own_world.as_mut()).ok_or("missing arrival physics")?;
        let cfg = self.controller.cfg.clone();
        let top = to_p(marker + Vec3::Y * 0.6);
        let hit = world.cast_ray_world(top, PVec3::new(0., -1., 0.), 2.1);
        if !hit.hit || !hit.distance.is_finite() || hit.normal.y < SPAWN_WALKABLE_NORMAL_Y {
            return Err("arrival has no walkable floor".into());
        }
        // A pitched floor touches the rounded capsule above the centre ray's hit.
        let lift = cfg.capsule_radius * (hit.normal.y.recip() - 1.).max(0.);
        let at = Vec3::new(marker.x, top.y - hit.distance + SPAWN_GAP + lift, marker.z);
        let center = to_p(at + Vec3::Y * cfg.capsule_center_offset());
        if !spawn_support_ok(world, center, &cfg)
            || world.capsule_sweep(center, PVec3::ZERO, cfg.capsule_half_height,
                cfg.capsule_radius, Some(self.character)).is_some()
        {
            return Err("arrival capsule blocked or unsupported".into());
        }
        let mut next = PlayerController::new(at, cfg);
        if self.controller.charged.is_some() {
            next.enable_charged_jump();
        }
        // X-Ray's forward is +Z rotated by -heading. GWE looks down -Z.
        next.player.yaw = wrap_angle(PI - angle[1]);
        next.player.pitch = clamp_pitch(angle[0], next.cfg.max_pitch);
        next.player.grounded = true;
        world.set_character_state(self.character, &CharacterState {
            position: center,
            vertical_velocity: 0.,
            grounded: true,
        }).map_err(|e| format!("arrival character: {e}"))?;
        self.controller = next;
        self.step_materials = [None; 2];
        self.step_snow = Default::default();
        self.clock = FixedClock::new();
        self.alpha = 0.;
        self.pending_jump = false;
        self.view_offset = Vec3::ZERO;
        Ok(())
    }

    /// Creates the player in a freshly built standalone level physics world
    /// (`level.cform`), spawning on the floor near `focus`.
    pub fn new_standalone(
        root_path: &str,
        level: &str,
        cfg: PlayerConfig,
        focus: ViewFocus,
    ) -> Result<Self, String> {
        Self::new_standalone_with_water(root_path, level, cfg, focus, WaterField::default())
    }

    /// Like [`Self::new_standalone`] with the level water field supplied by
    /// the app (wading slowdown); an empty field keeps the old behaviour.
    pub fn new_standalone_with_water(
        root_path: &str,
        level: &str,
        cfg: PlayerConfig,
        focus: ViewFocus,
        water: WaterField,
    ) -> Result<Self, String> {
        Self::new_standalone_with_cform(root_path, level, cfg, focus, water, None)
    }

    /// Builds the standalone world from the same collision source used by
    /// the viewer for camera bounds, rain cover and collider diagnostics.
    pub fn new_standalone_with_cform(
        root_path: &str,
        level: &str,
        cfg: PlayerConfig,
        focus: ViewFocus,
        water: WaterField,
        prepared: Option<&CformMesh>,
    ) -> Result<Self, String> {
        Self::new_standalone_with_ice(root_path, level, cfg, focus, water, prepared, false)
    }

    /// Opt in to separating the liquid sheets at offline level construction.
    pub fn new_standalone_with_ice(
        root_path: &str,
        level: &str,
        cfg: PlayerConfig,
        focus: ViewFocus,
        water: WaterField,
        prepared: Option<&CformMesh>,
        prepare_ice: bool,
    ) -> Result<Self, String> {
        let cfg = cfg.validated(ProfileSource::Session)?;
        let (mut world, foliage) = level_physics(root_path, level, &cfg, prepared, prepare_ice)?;
        let mut sys = match underground_focus(root_path, level) {
            Some(interior) => spawn_player(&mut world, &cfg, interior)
                .or_else(|_| spawn_player(&mut world, &cfg, focus))?,
            None => spawn_player(&mut world, &cfg, focus)?,
        };
        sys.own_world = Some(world);
        sys.foliage = foliage;
        sys.water = water;
        Ok(sys)
    }

    /// Creates the player inside an existing physics world (the `WorldSim`
    /// physics world, so player and NPC capsules share one level trimesh),
    /// its soft foliage field and the level water field (both cloned from
    /// the app/simulation).
    pub fn new_shared(
        world: &mut RapierPhysicsWorld,
        cfg: PlayerConfig,
        focus: ViewFocus,
        foliage: FoliageField,
        water: WaterField,
    ) -> Result<Self, String> {
        let cfg = cfg.validated(ProfileSource::Session)?;
        let mut sys = spawn_player(world, &cfg, focus)?;
        sys.foliage = foliage;
        sys.water = water;
        Ok(sys)
    }

    /// Like [`Self::new_shared`] but reserves the validated spawn slot in the
    /// shared `reserve` under `owner` (plan 55/C6): two peers spawned in the
    /// same tick get different slots, and the slot stays reserved until the
    /// owner is released.
    pub fn new_shared_reserved(
        world: &mut RapierPhysicsWorld,
        cfg: PlayerConfig,
        focus: ViewFocus,
        foliage: FoliageField,
        water: WaterField,
        reserve: &mut SpawnReserve,
        owner: u64,
    ) -> Result<Self, String> {
        let cfg = cfg.validated(ProfileSource::Session)?;
        let (mut sys, _pose) = spawn_player_with(
            world,
            &cfg,
            focus,
            Some(reserve),
            owner,
            SpawnOptions::default(),
        )?;
        sys.foliage = foliage;
        sys.water = water;
        Ok(sys)
    }

    /// Creates the player at a known capsule centre (save / state restore,
    /// plan 55/C6): the spawn search from the focus does not run, the pose is
    /// kept exactly and only validated. `Err` reports a pose whose capsule
    /// overlaps world geometry, a dynamic body or another character's capsule
    /// at rest; support is not required (a restored state may be airborne).
    pub fn new_shared_at(
        world: &mut RapierPhysicsWorld,
        cfg: PlayerConfig,
        center: PVec3,
        foliage: FoliageField,
        water: WaterField,
    ) -> Result<Self, String> {
        let _z = gwe_profiler::zone!("player/spawn_at");
        let cfg = cfg.validated(ProfileSource::Session)?;
        if !center.is_finite() {
            return Err(format!("restore player: non-finite capsule centre {center:?}"));
        }
        if !spawn_capsule_clear(world, center, &cfg) {
            return Err(format!(
                "restore player: capsule at ({:.2}, {:.2}, {:.2}) overlaps world geometry or another character",
                center.x, center.y, center.z
            ));
        }
        create_player_system(world, &cfg, center, foliage, water)
    }

    /// Physics world the player steps against: the shared `--sim` world when
    /// given, otherwise the standalone level world owned by the player (when
    /// created with `new_standalone*`). `None` when a shared-only player has
    /// no world passed.
    pub fn physics_world<'a>(
        &'a self,
        shared: Option<&'a RapierPhysicsWorld>,
    ) -> Option<&'a RapierPhysicsWorld> {
        shared.or(self.own_world.as_ref())
    }

    /// Mutable counterpart of [`Self::physics_world`] (plan 93/S2): the
    /// shared `--sim` world when given, otherwise the standalone world owned
    /// by the player. Used to put the player's character state back after a
    /// rejected restore.
    pub fn physics_world_mut<'a>(
        &'a mut self,
        shared: Option<&'a mut RapierPhysicsWorld>,
    ) -> Option<&'a mut RapierPhysicsWorld> {
        shared.or(self.own_world.as_mut())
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
        self.apply_single(input, dt, shared, true)
    }

    /// Contact point for visual wakes. Read only the existing water grid,
    /// never move the controller or generate simulation events from rendering.
    pub fn water_contact(&self) -> Option<[f32; 3]> {
        let p = &self.controller.player;
        if self.water.is_empty() || p.horizontal_velocity.length_squared() < 0.04 {
            return None;
        }
        let Vec3 { x, y, z } = p.position;
        let level = self.water.surface_y(x, z)?;
        (level > y && level - y < self.controller.cfg.eye_height + 0.3)
            .then_some([x, level, z])
    }

    /// The material on each side of the player's interpolated step clock.
    pub fn step_materials(&self) -> [Option<u16>; 2] {
        self.step_materials
    }

    /// Remote server characters and replayed inputs have no new local audio.
    pub(crate) fn apply_single(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        shared: Option<&mut RapierPhysicsWorld>,
        sample_steps: bool,
    ) -> Result<MoveOutcome, String> {
        let out = self.apply_once(input, dt, shared, sample_steps, false)?;
        self.reset_single_clock();
        Ok(out)
    }

    /// Synthetic acceptance tape, sampled only when a step is actually consumed.
    pub fn automate(&mut self, charged: Option<bool>) {
        self.auto_move = charged;
    }

    pub(crate) fn sampled_input(&self, tick: u64, input: PlayerInput) -> PlayerInput {
        self.auto_move.map_or(input, |charged| synthetic_input(tick, charged))
    }

    /// Local 60 Hz simulation: consume the common schedule once, including
    /// paused and zero-step frames. Prediction keeps its independent clock.
    pub fn prepare_world_frame(
        &mut self,
        plan: &gwe_core::fixed_clock::FrameSchedule,
        press: bool,
    ) {
        self.clock.follow(plan);
        if plan.held {
            self.pending_jump = false;
            self.controller.reset_jump_hold();
        } else {
            self.pending_jump |= press;
            self.alpha = self.clock.alpha();
        }
    }

    /// Move the shared capsule immediately before the matching world tick.
    /// The world alone advances shared physics.
    pub fn step_world_input(
        &mut self,
        input: PlayerInput,
        physics: &mut RapierPhysicsWorld,
    ) -> Result<(), String> {
        self.step_world_input_filtered(input, physics, |_, _| {})
    }

    /// Filters local intent after consuming the latched jump edge.
    pub fn step_world_input_filtered(
        &mut self,
        input: PlayerInput,
        physics: &mut RapierPhysicsWorld,
        filter: impl FnOnce(&mut Self, &mut PlayerInput),
    ) -> Result<(), String> {
        self.step_world_input_in_environment(input, physics, false, filter)
    }

    /// The offline world can use the level's local ice state. The host and
    /// peer movement must keep the same collision rules.
    pub fn step_world_input_in_environment(
        &mut self,
        mut input: PlayerInput,
        physics: &mut RapierPhysicsWorld,
        local_ice: bool,
        filter: impl FnOnce(&mut Self, &mut PlayerInput),
    ) -> Result<(), String> {
        input.jump |= std::mem::take(&mut self.pending_jump);
        filter(self, &mut input);
        self.apply_once(&input, crate::player_clock::FIXED_DT, Some(physics), true, local_ice)?;
        Ok(())
    }

    /// Windowed frame: feeds `frame_dt` real seconds into the fixed-step clock
    /// and runs one `1/60 s` physics step per due step (at most
    /// [`crate::player_clock::MAX_STEPS_PER_FRAME`]; surplus time of a hitch is
    /// dropped), then stores the render interpolation factor for
    /// [`Self::apply_views`].
    ///
    /// The edge-triggered jump flag belongs to the frame, so only the first
    /// step of the frame sees it. A press on a frame that runs zero physics
    /// steps (above 60 FPS) is latched in [`Self::pending_jump`] and consumed
    /// by the next frame that does step, so every press jumps exactly once
    /// regardless of the render rate; holding does not repeat (the input edge
    /// is only set on the press frame). While `paused` nothing is stepped, a
    /// pending press is dropped and the interpolation factor stays frozen.
    /// Returns the number of steps run.
    pub fn apply_frame(
        &mut self,
        input: &PlayerInput,
        frame_dt: f32,
        paused: bool,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<usize, String> {
        self.apply_frame_observed(input, frame_dt, paused, shared, |_| {})
    }

    /// Calls the observer once per successful standalone fixed step.
    pub fn apply_frame_observed(
        &mut self,
        input: &PlayerInput,
        frame_dt: f32,
        paused: bool,
        shared: Option<&mut RapierPhysicsWorld>,
        committed: impl FnMut(&Self),
    ) -> Result<usize, String> {
        self.apply_frame_filtered(input, frame_dt, paused, shared, |_, _| {}, committed)
    }

    /// Filters each sampled input immediately before its fixed movement step.
    pub fn apply_frame_filtered(
        &mut self,
        input: &PlayerInput,
        frame_dt: f32,
        paused: bool,
        mut shared: Option<&mut RapierPhysicsWorld>,
        mut filter: impl FnMut(&mut Self, &mut PlayerInput),
        mut committed: impl FnMut(&Self),
    ) -> Result<usize, String> {
        if paused {
            self.pending_jump = false;
            // Plan 96b §3: a pause drops the preparation; after resuming the
            // key has to be released and pressed again.
            self.controller.reset_jump_hold();
        } else if input.jump {
            self.pending_jump = true;
        }
        let steps = self.clock.advance(frame_dt, paused);
        for i in 0..steps {
            self.standalone_tick = self.standalone_tick.saturating_add(1);
            let mut step_input = *input;
            // Edges belong to the frame: only the first fixed step consumes
            // the press and release fronts; `jump_held` stays for every step
            // so a hold is counted in full 60 Hz input ticks.
            step_input.jump = i == 0 && self.pending_jump;
            step_input.jump_release = i == 0 && input.jump_release;
            if i == 0 {
                self.pending_jump = false;
            }
            let mut step_input = self.sampled_input(self.standalone_tick, step_input);
            filter(self, &mut step_input);
            self.apply_once(
                &step_input,
                crate::player_clock::FIXED_DT,
                shared.as_deref_mut(),
                true,
                true,
            )?;
            committed(self);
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

    /// Overrides the render interpolation factor (additive: network prediction
    /// runs its own fixed clock and mirrors its alpha here so `apply_views`
    /// keeps interpolating; offline `apply_frame` manages it itself).
    pub fn set_alpha(&mut self, alpha: f32) {
        self.alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
    }

    /// Fixed 60 Hz step clock of the player (plan 44A save state accessor).
    pub fn player_clock(&self) -> &crate::player_clock::FixedClock {
        &self.clock
    }

    /// Fixed 60 Hz step clock of the player (plan 44A save state restore).
    pub fn player_clock_mut(&mut self) -> &mut crate::player_clock::FixedClock {
        &mut self.clock
    }

    /// Jump press latched across render frames that ran zero physics steps
    /// (plan 44A save state accessor).
    pub fn pending_jump(&self) -> bool {
        self.pending_jump
    }

    /// Restores the latched jump press flag from a save.
    pub fn set_pending_jump(&mut self, pending: bool) {
        self.pending_jump = pending;
    }

    /// Teleports the capsule to an authoritative player state (additive, wave
    /// 22B reconciliation / server snapshot): sets the character state in the
    /// physics world (feet + capsule offset, vertical velocity and grounded
    /// flag) and mirrors the controller fields, clearing any jump buffer.
    pub fn restore_state(
        &mut self,
        feet: Vec3,
        horizontal_velocity: Vec3,
        vertical_velocity: f32,
        grounded: bool,
        yaw: f32,
        pitch: f32,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        let sanitize = |v: f32| if v.is_finite() { v } else { 0.0 };
        let feet = Vec3::new(sanitize(feet.x), sanitize(feet.y), sanitize(feet.z));
        let horizontal = Vec3::new(
            sanitize(horizontal_velocity.x),
            0.0,
            sanitize(horizontal_velocity.z),
        );
        let vertical = sanitize(vertical_velocity);
        let yaw = if yaw.is_finite() { yaw } else { 0.0 };
        let pitch = if pitch.is_finite() { pitch } else { 0.0 };
        let offset = self.controller.cfg.capsule_center_offset();
        let center = Vec3::new(feet.x, feet.y + offset, feet.z);
        let world = match shared {
            Some(world) => world,
            None => self
                .own_world
                .as_mut()
                .ok_or_else(|| "player has no physics world".to_string())?,
        };
        world
            .set_character_state(
                self.character,
                &CharacterState {
                    position: to_p(center),
                    vertical_velocity: vertical,
                    grounded,
                },
            )
            .map_err(|e| format!("set_character_state: {e}"))?;
        self.controller.reset_to(feet, yaw, pitch);
        self.controller.player.horizontal_velocity = horizontal;
        self.controller.player.velocity =
            Vec3::new(horizontal.x, vertical, horizontal.z);
        self.controller.player.grounded = grounded;
        self.controller.reset_jump_hold();
        self.pending_jump = false;
        self.clock.reset();
        self.alpha = 1.0;
        Ok(())
    }

    /// Shifts the capsule by `delta` without touching velocity (additive,
    /// wave 22B smooth reconciliation: the correction residual is applied in
    /// small per-step nudges so prediction never fights local input).
    pub fn nudge_position(
        &mut self,
        delta: Vec3,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        if !delta.is_finite() || delta.length_squared() <= 1.0e-12 {
            return Ok(());
        }
        let offset = self.controller.cfg.capsule_center_offset();
        let feet = self.controller.player.position + delta;
        let center = Vec3::new(feet.x, feet.y + offset, feet.z);
        let grounded = self.controller.player.grounded;
        let world = match shared {
            Some(world) => world,
            None => self
                .own_world
                .as_mut()
                .ok_or_else(|| "player has no physics world".to_string())?,
        };
        let vertical = world
            .character_state(self.character)
            .map(|state| state.vertical_velocity)
            .unwrap_or(self.controller.player.velocity.y);
        world
            .set_character_state(
                self.character,
                &CharacterState {
                    position: to_p(center),
                    vertical_velocity: vertical,
                    grounded,
                },
            )
            .map_err(|e| format!("set_character_state: {e}"))?;
        self.controller.player.position = feet;
        self.controller.prev_position += delta;
        Ok(())
    }

    /// Plan 66 I3: validated capsule translation for reconciliation: moves the
    /// capsule by `delta` only when the swept capsule stays clear of world
    /// geometry, dynamic bodies and other characters (the same clearance
    /// query the step assist uses). Returns `Ok(false)` without moving when
    /// the route is blocked (the caller falls back to restore + replay).
    pub fn nudge_position_checked(
        &mut self,
        delta: Vec3,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<bool, String> {
        if !delta.is_finite() {
            return Ok(false);
        }
        if delta.length_squared() <= 1.0e-12 {
            return Ok(true);
        }
        let offset = self.controller.cfg.capsule_center_offset();
        let half_height = self.controller.cfg.capsule_half_height;
        let radius = self.controller.cfg.capsule_radius;
        let feet = self.controller.player.position + delta;
        let center = Vec3::new(feet.x, feet.y + offset, feet.z);
        let grounded = self.controller.player.grounded;
        let world = match shared {
            Some(world) => world,
            None => self
                .own_world
                .as_mut()
                .ok_or_else(|| "player has no physics world".to_string())?,
        };
        {
            let from_center = self.controller.player.position
                + Vec3::new(0.0, offset, 0.0);
            let mut physics = RapierPlayerPhysics {
                world: &mut *world,
                character: self.character,
            };
            if !physics.capsule_clear(from_center, delta, half_height, radius) {
                return Ok(false);
            }
        }
        let vertical = world
            .character_state(self.character)
            .map(|state| state.vertical_velocity)
            .unwrap_or(self.controller.player.velocity.y);
        world
            .set_character_state(
                self.character,
                &CharacterState {
                    position: to_p(center),
                    vertical_velocity: vertical,
                    grounded,
                },
            )
            .map_err(|e| format!("set_character_state: {e}"))?;
        self.controller.player.position = feet;
        self.controller.prev_position += delta;
        Ok(true)
    }

    /// Eye position of the render camera: the last two fixed physics positions
    /// interpolated with [`Self::alpha`], so the 60 Hz physics state renders
    /// smoothly at any frame rate. Plan 66 I3: plus the display-only
    /// reconciliation offset ([`Self::set_view_offset`]); the physics capsule
    /// itself already holds the corrected pose.
    pub fn render_eye(&self) -> Vec3 {
        self.controller.interpolated_eye(self.alpha()) + self.view_offset
    }

    /// Plan 66 I3: display-only reconciliation offset (m). The physical capsule
    /// already holds the corrected pose; this residual only smooths the
    /// rendered camera while it decays.
    pub fn view_offset(&self) -> Vec3 {
        self.view_offset
    }

    /// Sets the display-only reconciliation offset (sanitised finite; zero
    /// when not finite). Never moves the physics capsule.
    pub fn set_view_offset(&mut self, offset: Vec3) {
        self.view_offset = if offset.is_finite() {
            offset
        } else {
            Vec3::ZERO
        };
    }

    fn reset_single_clock(&mut self) {
        self.clock.reset();
        self.alpha = 1.0;
        self.pending_jump = false;
    }

    pub(crate) fn prepare_server_move(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        world: &mut RapierPhysicsWorld,
    ) -> Result<PreparedMove, String> {
        let scale = self.environment_scale();
        let mut physics = RapierPlayerPhysics { world, character: self.character };
        self.controller.prepare_move(input, dt, &mut physics, scale)
    }

    pub(crate) fn finish_server_move(
        &mut self,
        plan: PreparedMove,
        outcome: gwe_physics::CharacterMoveOutcome,
        world: &mut RapierPhysicsWorld,
    ) -> Result<(), String> {
        if let Some(error) = outcome.error {
            return Err(format!("move_character: {error}"));
        }
        let mut physics = RapierPlayerPhysics { world, character: self.character };
        self.controller.finish_move(plan, MoveOutcome {
            position: from_p(outcome.position),
            velocity: from_p(outcome.velocity),
            grounded: outcome.grounded,
        }, &mut physics, None);
        self.reset_single_clock();
        Ok(())
    }

    fn environment_scale(&self) -> f32 {
        // Bushes / foliage cards are non-solid but slow the capsule to
        // `FOLIAGE_SPEED_SCALE`; water slows it by `wade_speed_scale` (0.72
        // when deep, 1.0 dry / ankle-deep). Both are O(1) lookups per physics
        // tick, allocation-free, and multiply when the player is in both.
        // The factor scales the desired speed after the raw input direction
        // is normalized (plan 55/C4), so a diagonal keeps the slowdown; the
        // same path serves local input, the windowed frame loop and the
        // network replay of queued commands, so nothing is scaled twice.
        let feet = self.controller.player.position;
        let mut scale = 1.0f32;
        if self
            .foliage
            .capsule_hits([feet.x, feet.y, feet.z], FOLIAGE_CAPSULE_HEIGHT)
        {
            scale *= FOLIAGE_SPEED_SCALE;
        }
        if !self.water.is_empty() {
            scale *= self.water.wade_speed_scale([feet.x, feet.y, feet.z]);
        }
        if self.on_snow() {
            if let Some(snow) = &self.snow {
                scale *= snow.speed_scale_moving(
                    feet.to_array(), self.controller.player.horizontal_velocity.to_array(),
                );
            }
        }
        scale
    }

    /// One physics step of `dt` seconds (see [`PlayerController::apply`]).
    fn apply_once(
        &mut self,
        input: &PlayerInput,
        dt: f32,
        shared: Option<&mut RapierPhysicsWorld>,
        sample_steps: bool,
        local_ice: bool,
    ) -> Result<MoveOutcome, String> {
        let character = self.character;
        let feet = self.controller.player.position;
        let scale = self.environment_scale();
        let world = shared.or(self.own_world.as_mut())
            .ok_or_else(|| "player has no physics world".to_string())?;
        let local_climate = self.snow.as_ref()
            .filter(|_| local_ice && world.local_ice_ready());
        let water_motion = local_climate.map(|snow| snow.water_motion()).unwrap_or_default();
        let swim_settings = water_motion.swim;
        let liquid_passthrough = local_climate
            .filter(|snow| swim_settings.is_some() || snow.ice_enabled());
        self.controller.swim.exit_consumed &= input.jump || input.jump_held;
        let mut walking_input = *input;
        if self.controller.swim.active
            || self.controller.swim.ice_exit.is_some()
            || self.controller.swim.exit_consumed
        {
            walking_input.jump = false;
            walking_input.jump_held = false;
            walking_input.jump_release = false;
        }
        let (outcome, swam) = if let Some(snow) = liquid_passthrough {
            let ice = snow.ice_active().then_some(snow as &dyn IceSurface);
            world.with_liquid_passthrough(|world| {
                let mut back = RapierPlayerPhysics { world: &mut *world, character };
                if let Some((ice, settings)) = ice.zip(water_motion.ice_exit) {
                    if let Some(outcome) = swim::step_ice_exit(
                        &mut self.controller, &mut back, &self.water, ice,
                        |x, z| snow.ice_closed(x, z), input, dt, settings,
                    )? {
                        return Ok::<_, String>((outcome, true));
                    }
                } else {
                    swim::cancel_ice_exit(&mut self.controller, &mut back)?;
                }
                if let Some(settings) = swim_settings {
                    if let Some(outcome) = swim::step(
                        &mut self.controller, &mut back, &self.water,
                        |x, z| snow.ice_closed(x, z), input, dt, settings, water_motion.current,
                    )? {
                        return Ok::<_, String>((outcome, true));
                    }
                }
                self.controller.apply_ice(&walking_input, dt, scale, world, character, ice)
                    .map(|outcome| (outcome, false))
            })?
        } else {
            let mut back = RapierPlayerPhysics { world, character };
            swim::cancel_ice_exit(&mut self.controller, &mut back)?;
            (self.controller.apply_scaled(&walking_input, dt, &mut back, scale)?, false)
        };
        if swam {
            return Ok(outcome);
        }
        self.controller.swim.active = false;
        self.controller.swim.update_eye(0.0, dt);
        let [before, after] = self.controller.gait_cycles;
        let contact = (after * 2.0) as u64;
        if contact > (before * 2.0) as u64 {
            let at = ((contact as f64 * 0.5 - before) / (after - before)) as f32;
            let position = feet.lerp(self.controller.player.position, at);
            if sample_steps {
                self.step_materials[contact as usize & 1] = world.footstep_material(to_p(position));
            }
            let side = contact as usize & 1;
            self.step_snow[side] = self.snow.as_ref().filter(|_| self.on_snow())
                .map(|s| s.footstep(position.to_array(), self.controller.player.yaw, side != 0))
                .unwrap_or_default();
        }
        Ok(outcome)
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
///
/// Plan 55/C6: the spawn slot must pass the full-volume validation (capsule
/// clearance and stable support, see [`find_spawn_pose`]); the legacy silent
/// `best_any` fallback is gone, so a focus with no free capsule returns an
/// explicit error.
pub fn spawn_player(
    world: &mut RapierPhysicsWorld,
    cfg: &PlayerConfig,
    focus: ViewFocus,
) -> Result<PlayerSystem, String> {
    spawn_player_with(world, cfg, focus, None, 0, SpawnOptions::default()).map(|(sys, _)| sys)
}

/// Like [`spawn_player`] with an optional shared slot reservation (`reserve`
/// + `owner`) and the spawn options; returns the player and the spawn pose
/// (`SpawnPose::forced` marks the opt-in diagnostic fallback).
pub fn spawn_player_with(
    world: &mut RapierPhysicsWorld,
    cfg: &PlayerConfig,
    focus: ViewFocus,
    reserve: Option<&mut SpawnReserve>,
    owner: u64,
    options: SpawnOptions,
) -> Result<(PlayerSystem, SpawnPose), String> {
    let _z = gwe_profiler::zone!("player/spawn");
    // Plan 71 M1: only a profile accepted by the one shared check is applied
    // to the session; the error names the source and the violated field.
    cfg.validate_from(ProfileSource::Session)?;
    let pose = find_spawn_pose(world, focus, cfg, reserve.as_deref(), options)?;
    let system = create_player_system(
        world,
        cfg,
        pose.center,
        FoliageField::empty(),
        WaterField::default(),
    )?;
    if let Some(reserve) = reserve {
        reserve.reserve(owner, pose.center);
    }
    Ok((system, pose))
}

/// Creates the Rapier character capsule and the bound [`PlayerSystem`] at a
/// capsule centre (no spawn search, no validation).
fn create_player_system(
    world: &mut RapierPhysicsWorld,
    cfg: &PlayerConfig,
    center: PVec3,
    foliage: FoliageField,
    water: WaterField,
) -> Result<PlayerSystem, String> {
    cfg.validate_from(ProfileSource::Session)?;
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
        step_materials: [None; 2],
        step_snow: Default::default(),
        snow: None,
        foliage,
        water,
        clock: FixedClock::new(),
        alpha: 1.0,
        pending_jump: false,
        auto_move: None,
        standalone_tick: 0,
        view_offset: Vec3::ZERO,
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
        // Sprint tier (Shift + Ctrl) uses sprint_speed.
        let v = wish_velocity(
            0.0,
            &PlayerInput {
                forward: 1.0,
                run: true,
                sprint: true,
                ..Default::default()
            },
            &cfg,
        );
        assert!(approx(v.z, -cfg.sprint_speed, 1e-5));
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

    /// Plan 55/C4: `wish_velocity_scaled` normalizes the raw input direction
    /// to at most unit length *before* applying the medium factor, so W, D,
    /// W+D and the backward diagonal all get the same target speed for every
    /// factor (dry 1.0, bush 0.80, water 0.72, both 0.576); analog partial
    /// input keeps its smaller magnitude and opposite keys cancel out.
    #[test]
    fn wish_velocity_diagonal_keeps_medium_scale() {
        let cfg = PlayerConfig::default();
        let sqrt2 = std::f32::consts::SQRT_2;
        // (label, forward, strafe, run, |raw direction| before clamping)
        let cases: [(&str, f32, f32, bool, f32); 8] = [
            ("W", 1.0, 0.0, false, 1.0),
            ("D", 0.0, 1.0, false, 1.0),
            ("W+D", 1.0, 1.0, false, 1.0),
            ("W+A", 1.0, -1.0, false, 1.0),
            ("S+A", -1.0, -1.0, false, 1.0),
            ("analog W 0.3", 0.3, 0.0, false, 0.3),
            ("analog W+D 0.3", 0.3, 0.3, false, 0.3 * sqrt2),
            ("run W+D", 1.0, 1.0, true, 1.0),
        ];
        let scales = [
            ("dry", 1.0f32),
            ("bush", FOLIAGE_SPEED_SCALE),
            ("water", 0.72),
            ("bush+water", FOLIAGE_SPEED_SCALE * 0.72),
        ];
        for (label, scale) in scales {
            for (name, forward, strafe, run, raw_len) in cases {
                let input = PlayerInput {
                    forward,
                    strafe,
                    run,
                    ..Default::default()
                };
                let v = wish_velocity_scaled(0.0, &input, &cfg, scale);
                let tier = if run { cfg.run_speed } else { cfg.walk_speed };
                let expected = tier * raw_len * scale;
                assert!(
                    approx(v.length(), expected, 1.0e-4),
                    "{label} {name}: |wish| {:.4} m/s, expected {expected:.4} m/s",
                    v.length()
                );
                // Direction: forward at yaw 0 is -Z, strafe right is +X.
                let raw = Vec3::new(strafe, 0.0, -forward).normalize_or_zero();
                let dir = v.normalize_or_zero();
                assert!(
                    (dir - raw).length() <= 1.0e-5,
                    "{label} {name}: direction {dir:?} vs {raw:?}"
                );
            }
        }
        // Single-axis dry input is exactly the old behavior.
        let w = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        assert_eq!(
            wish_velocity(0.0, &w, &cfg),
            Vec3::new(0.0, 0.0, -cfg.walk_speed)
        );
        // Opposite keys on one axis cancel out (W+S, D+A).
        let cancel = PlayerInput {
            forward: 0.0,
            strafe: 0.0,
            ..Default::default()
        };
        assert_eq!(wish_velocity_scaled(0.0, &cancel, &cfg, 0.72), Vec3::ZERO);
        // Diagonal dry input equals the single-axis speed (normalized).
        let wd = PlayerInput {
            forward: 1.0,
            strafe: 1.0,
            ..Default::default()
        };
        assert!(approx(
            wish_velocity(0.0, &wd, &cfg).length(),
            cfg.walk_speed,
            1.0e-5
        ));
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
    fn negative_max_pitch_never_inverts_or_panics_the_clamp() {
        // Plan 67 T3: `f32::clamp(-max_pitch, max_pitch)` with a negative
        // limit used to panic (min > max) or invert the interval.
        assert_eq!(clamp_pitch(10.0, -1.5), 1.5);
        assert_eq!(clamp_pitch(-10.0, -1.5), -1.5);
        assert_eq!(clamp_pitch(0.5, -1.5), 0.5);
        assert_eq!(clamp_pitch(f32::NAN, 1.5), 0.0);
        assert_eq!(clamp_pitch(1.0, f32::NAN), 0.0);
        assert_eq!(clamp_pitch(1.0, f32::INFINITY), 0.0);
        let (_, pitch) = apply_mouse_look(0.0, 0.0, 0.0, -100_000.0, 0.002, -1.0);
        assert_eq!(pitch, 1.0, "negative max_pitch clamps to a positive limit");
    }

    #[test]
    fn config_validate_rejects_damaged_profiles() {
        let ok = PlayerConfig::default();
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());
        let cases: Vec<(&str, Box<dyn Fn(&mut PlayerConfig)>)> = vec![
            ("max_pitch", Box::new(|c| c.max_pitch = -1.0)),
            ("max_pitch", Box::new(|c| c.max_pitch = 0.0)),
            ("max_pitch", Box::new(|c| c.max_pitch = 3.0)),
            ("eye_height", Box::new(|c| c.eye_height = 0.0)),
            ("eye_height", Box::new(|c| c.eye_height = f32::NAN)),
            ("capsule_half_height", Box::new(|c| c.capsule_half_height = -0.5)),
            ("capsule_radius", Box::new(|c| c.capsule_radius = 0.0)),
            ("gravity", Box::new(|c| c.gravity = 9.81)),
            ("walk_speed", Box::new(|c| c.walk_speed = -1.0)),
            ("air_control", Box::new(|c| c.air_control = 1.5)),
            ("max_slope_deg", Box::new(|c| c.max_slope_deg = 91.0)),
            ("max_step_height", Box::new(|c| c.max_step_height = -0.1)),
            ("snap_to_ground", Box::new(|c| c.snap_to_ground = -1.0)),
            ("fov_y_deg", Box::new(|c| c.fov_y_deg = 180.0)),
            ("jump_speed", Box::new(|c| c.jump_speed = 0.0)),
        ];
        for (name, mutate) in cases {
            let mut cfg = PlayerConfig::default();
            mutate(&mut cfg);
            let err = cfg.validate().expect_err("damaged profile must be refused");
            assert!(err.contains(name), "{name}: unexpected error: {err}");
        }
    }

    #[test]
    fn profile_validation_rejects_inconsistent_values_with_source_and_field() {
        // Plan 71 M1: one validated constructor names the source and the
        // violated field for the ranges, the derived geometry and the
        // speed/acceleration/step consistency.
        let ok = PlayerConfig::default();
        for source in [
            ProfileSource::ActorLtx,
            ProfileSource::Save,
            ProfileSource::Session,
        ] {
            assert!(
                ok.validated(source).is_ok(),
                "default profile must be valid ({source:?})"
            );
        }
        let cases: Vec<(&str, ProfileSource, Box<dyn Fn(&mut PlayerConfig)>)> = vec![
            // Negative, zero and almost zero step rise: a 60 Hz tick cannot
            // lift the smallest step (0.02 m) and the horizon saturates.
            (
                "step_rise_speed",
                ProfileSource::ActorLtx,
                Box::new(|c| c.step_rise_speed = -1.0),
            ),
            (
                "step_rise_speed",
                ProfileSource::ActorLtx,
                Box::new(|c| c.step_rise_speed = 0.0),
            ),
            (
                "step_rise_speed",
                ProfileSource::ActorLtx,
                Box::new(|c| c.step_rise_speed = 1.0e-3),
            ),
            (
                "step_rise_speed",
                ProfileSource::Save,
                Box::new(|c| c.step_rise_speed = MIN_STEP_RISE_SPEED - 1.0e-3),
            ),
            // Capsule radius / half height out of their accepted ranges.
            (
                "capsule_radius",
                ProfileSource::Save,
                Box::new(|c| c.capsule_radius = MAX_CAPSULE_RADIUS + 1.0),
            ),
            (
                "capsule_radius",
                ProfileSource::Session,
                Box::new(|c| c.capsule_radius = 25.0),
            ),
            (
                "capsule_radius",
                ProfileSource::Session,
                Box::new(|c| c.capsule_radius = MIN_CAPSULE_RADIUS * 0.5),
            ),
            (
                "capsule_half_height",
                ProfileSource::Session,
                Box::new(|c| c.capsule_half_height = MAX_CAPSULE_HALF_HEIGHT + 0.5),
            ),
            // Height consistency: eye above the capsule, a step taller than
            // the capsule centre offset.
            (
                "eye_height",
                ProfileSource::Session,
                Box::new(|c| {
                    c.eye_height = 2.0 * (c.capsule_half_height + c.capsule_radius) + 0.1;
                }),
            ),
            (
                "max_step_height",
                ProfileSource::Session,
                Box::new(|c| {
                    c.max_step_height = c.capsule_half_height + c.capsule_radius + 0.01;
                }),
            ),
            // Speed tiers below walking, acceleration too small.
            (
                "run_speed",
                ProfileSource::Session,
                Box::new(|c| {
                    let walk = c.walk_speed;
                    c.run_speed = walk - 0.1;
                }),
            ),
            (
                "sprint_speed",
                ProfileSource::Session,
                Box::new(|c| {
                    let walk = c.walk_speed;
                    c.sprint_speed = walk - 0.1;
                }),
            ),
            (
                "ground_accel",
                ProfileSource::Session,
                Box::new(|c| c.ground_accel = MIN_GROUND_ACCEL * 0.5),
            ),
            // Non-finite values still name their field.
            (
                "capsule_radius",
                ProfileSource::Session,
                Box::new(|c| c.capsule_radius = f32::NAN),
            ),
            (
                "ground_accel",
                ProfileSource::ActorLtx,
                Box::new(|c| c.ground_accel = f32::INFINITY),
            ),
        ];
        for (name, source, mutate) in cases {
            let mut cfg = PlayerConfig::default();
            mutate(&mut cfg);
            let err = cfg
                .validated(source)
                .expect_err("invalid profile must be rejected");
            assert!(
                err.contains(name),
                "{name} ({source:?}): unexpected error: {err}"
            );
            assert!(
                err.contains(source.label()),
                "{name} ({source:?}): error must name the source: {err}"
            );
        }
    }

    #[test]
    fn actor_ltx_out_of_range_air_control_is_named_and_keeps_default() {
        // Plan 71 M1: LTX `air_control_param = 1.5` is outside the 0..=1
        // policy the shared check and the save reader enforce. The parser
        // keeps the default (naming the source and the field in a warning)
        // instead of producing a profile the reader would reject, so the
        // LTX -> save -> load cycle stays consistent.
        let cfg =
            PlayerConfig::from_actor_ltx("[actor]\nair_control_param = 1.5\njump_speed = 6\n");
        assert_eq!(cfg.air_control, PlayerConfig::default().air_control);
        assert!(
            approx(cfg.jump_speed, 6.0, 1e-6),
            "other keys still apply: {}",
            cfg.jump_speed
        );
        assert!(
            cfg.validated(ProfileSource::ActorLtx).is_ok(),
            "{:?}",
            cfg.validate()
        );
        // Both ends of the interval are accepted as written.
        assert_eq!(
            PlayerConfig::from_actor_ltx("[actor]\nair_control_param = 0\n").air_control,
            0.0
        );
        assert_eq!(
            PlayerConfig::from_actor_ltx("[actor]\nair_control_param = 1\n").air_control,
            1.0
        );
        // Negative values are ignored like any malformed key.
        assert_eq!(
            PlayerConfig::from_actor_ltx("[actor]\nair_control_param = -0.2\n").air_control,
            PlayerConfig::default().air_control
        );
        // A run/sprint coefficient that would make the tier slower than
        // walking is ignored (field named) and the default speed is kept.
        let slow_run = PlayerConfig::from_actor_ltx("[actor]\nrun_coef = 1.0\n");
        assert_eq!(slow_run.run_speed, PlayerConfig::default().run_speed);
        let slow_sprint = PlayerConfig::from_actor_ltx("[actor]\nsprint_koef = 1.0\n");
        assert_eq!(slow_sprint.sprint_speed, PlayerConfig::default().sprint_speed);
        // Every parsed profile passes the one shared check.
        assert!(slow_run.validated(ProfileSource::ActorLtx).is_ok());
        assert!(slow_sprint.validated(ProfileSource::ActorLtx).is_ok());
        let stock = PlayerConfig::from_actor_ltx(
            "[actor]\njump_speed = 6\nair_control_param = 0.02\nrun_coef = 1.9\nsprint_koef = 2.2\n",
        );
        assert!(
            stock.validated(ProfileSource::ActorLtx).is_ok(),
            "{:?}",
            stock.validate()
        );
    }

    #[test]
    fn invalid_profile_is_refused_at_session_start() {
        // Plan 71 M1: the LTX 1.5 profile (or any invalid profile) must be
        // rejected before the session applies it, naming source and field.
        let mut cfg = PlayerConfig::default();
        cfg.air_control = 1.5;
        let mut world = test_world();
        let focus = spawn_focus(Vec3::new(0.0, 0.5, 0.0), 4.0);
        let err = match spawn_player(&mut world, &cfg, focus) {
            Err(e) => e,
            Ok(_) => panic!("an invalid profile must not spawn a player"),
        };
        assert!(
            err.contains("air_control"),
            "the error must name the field: {err}"
        );
        assert!(
            err.contains("session"),
            "the error must name the source: {err}"
        );
        // The same profile is refused when a shared-world player is created.
        let err = match PlayerSystem::new_shared(
            &mut world,
            cfg,
            focus,
            FoliageField::empty(),
            WaterField::default(),
        ) {
            Err(e) => e,
            Ok(_) => panic!("an invalid profile must not create a player"),
        };
        assert!(
            err.contains("air_control") && err.contains("session"),
            "{err}"
        );
    }

    #[test]
    fn input_from_held_keys() {
        let held = |k: Key| matches!(k, Key::KeyW | Key::ShiftLeft | Key::KeyA);
        let input = PlayerInput::from_state(held, true);
        assert_eq!(input.forward, 1.0);
        assert_eq!(input.strafe, -1.0);
        assert!(input.run);
        assert!(!input.sprint);
        assert!(input.jump);
        // Shift + Ctrl held: sprint tier; Shift alone does not sprint.
        let held_sprint = |k: Key| matches!(k, Key::ShiftLeft | Key::ControlLeft | Key::KeyW);
        let sprint = PlayerInput::from_state(held_sprint, false);
        assert!(sprint.run && sprint.sprint && !sprint.jump);
        let held_run = |k: Key| matches!(k, Key::ShiftLeft | Key::KeyW);
        assert!(PlayerInput::from_state(held_run, false).run);
        assert!(!PlayerInput::from_state(held_run, false).sprint);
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

        fn set_grounded(&mut self, grounded: bool) {
            self.grounded = grounded;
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
    fn step_length_changes_future_contacts_without_moving_the_player_or_rebasing_phase() {
        let cfg = PlayerConfig::default();
        let (mut pl, mut world) = settled_controller(cfg);
        let input = PlayerInput { forward: 1.0, ..Default::default() };
        for _ in 0..60 { pl.apply(&input, 1./60., &mut world).unwrap(); }
        let first = pl.gait_cycles_at(1.);
        let at = pl.player.position;
        assert_eq!((first * 2.) as u32, 3);
        pl.set_step_length(2.2);
        for bad in [0., f32::NAN, 4.] { pl.set_step_length(bad); }
        assert_eq!(pl.gait_cycles_at(1.), first);
        for _ in 0..60 { pl.apply(&input, 1./60., &mut world).unwrap(); }
        assert!(((pl.player.position - at).length() - cfg.walk_speed).abs() < 0.01);
        assert!((pl.gait_cycles_at(1.) - first - 1.).abs() < 0.001);
        pl.set_step_length(1.);
        for speed in [cfg.walk_speed, cfg.run_speed, cfg.sprint_speed, 16.] {
            assert!(speed * 2. / pl.cycle_distance(speed) <= 4.501);
        }
    }

    #[test]
    fn gait_samples_only_ground_travel_and_interpolates_the_last_tick() {
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let mut input = PlayerInput { forward: 1.0, ..Default::default() };
        let dt = 1.0 / 60.0;
        for _ in 0..60 {
            ctrl.apply(&input, dt, &mut phys).unwrap();
        }
        let start = ctrl.gait_cycles_at(0.0);
        let end = ctrl.gait_cycles_at(1.0);
        assert!(end > start);
        assert!((end - f64::from(ctrl.distance_from_spawn() / (2. * DEFAULT_STEP_LENGTH))).abs() < 1e-5);
        assert_eq!(ctrl.gait_cycles_at(0.5), 0.5 * (start + end));

        input.jump = true;
        ctrl.apply(&input, dt, &mut phys).unwrap();
        assert!(!ctrl.player.grounded);
        input.jump = false;
        for _ in 0..120 {
            if ctrl.player.grounded {
                break;
            }
            ctrl.apply(&input, dt, &mut phys).unwrap();
            assert_eq!(ctrl.gait_cycles_at(1.0), end);
        }
        assert!(ctrl.player.grounded);
        ctrl.apply(&input, dt, &mut phys).unwrap();
        assert!(ctrl.gait_cycles_at(1.0) > end);

        ctrl.reset_to(Vec3::splat(30.0), 0.0, 0.0);
        assert_eq!(ctrl.gait_cycles_at(0.0), 0.0);
        assert_eq!(ctrl.gait_cycles_at(1.0), 0.0);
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
    fn scope_centres_targets_on_the_primary_axis_at_any_pitch() {
        let mut views = gwe_render::default_views((1280, 720));
        let eye = Vec3::new(-18.98, 2.44, -6.91);
        let yaw = 0.63;
        for degrees in [-85.0_f32, -45.0, 0.0, 45.0, 85.0] {
            let pitch = degrees.to_radians();
            apply_player_views(&mut views, eye, yaw, pitch, 68.0, 0.05, 500.0);
            let primary = views.iter().find(|v| v.id == ViewId::PRIMARY).unwrap();
            let scope = views.iter().find(|v| v.id == ViewId::SCOPE_LENS).unwrap();
            let axis = (primary.camera.target - primary.camera.position).normalize();
            for distance in [2.0, 10.0, 100.0] {
                let target = eye + axis * distance;
                let ndc = scope.camera.view_proj(1.0).project_point3(target);
                let pixels = ndc.truncate().length() * 384.0; // 768 x 768 lens
                assert!(pixels < 1.0, "{degrees} deg, {distance} m: {pixels} px");
            }
        }
    }

    #[test]
    fn scope_keeps_near_cover_and_distant_targets_on_the_same_ray() {
        let mut views = gwe_render::default_views((1280, 720));
        let eye = Vec3::new(-18.98, 2.44, -6.91);
        for pitch in [-75.0_f32, 0.0, 75.0] {
            apply_player_views(&mut views, eye, 0.63, pitch.to_radians(), 68.0, 0.05, 500.0);
            let primary = views.iter().find(|v| v.id == ViewId::PRIMARY).unwrap().camera;
            let scope = views.iter().find(|v| v.id == ViewId::SCOPE_LENS).unwrap().camera;
            let axis = (primary.target - primary.position).normalize();
            let right = axis.cross(primary.up).normalize();
            let ray = axis + right * 0.1;
            let lens = scope.view_proj(1.0);
            let target = lens.project_point3(eye + ray * 25.0);
            for distance in [0.10, 0.25, 0.29, 0.5, 1.0] {
                let edge = lens.project_point3(eye + ray * distance);
                assert!((0.0..1.0).contains(&edge.z), "cover clipped: {edge:?}");
                let pixels = (edge - target).truncate().length() * 384.0;
                assert!(pixels < 1.0, "{pitch} deg, {distance} m: {pixels} px");
            }
        }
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
        // Scope lens shares the eye and clipping planes; rear view looks back.
        let scope = views.iter().find(|v| v.id == ViewId::SCOPE_LENS).unwrap();
        assert_eq!(scope.camera.position, primary.camera.position);
        assert_eq!(scope.camera.target, primary.camera.target);
        assert_eq!(scope.camera.near, primary.camera.near);
        assert_eq!(scope.camera.far, primary.camera.far);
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

    #[test]
    fn arrival_resets_motion_and_rejects_bad_markers_atomically() {
        let mut world = test_world();
        let focus = ViewFocus { center: Vec3::ZERO, radius: 4. };
        let mut sys = spawn_player(&mut world, &PlayerConfig::default(), focus).unwrap();
        sys.pending_jump = true;
        sys.controller.player.velocity = Vec3::X;
        sys.controller.enable_charged_jump();
        sys.view_offset = Vec3::X;
        for _ in 0..2 {
            sys.arrive(Some(&mut world), [2., 0., 0.], [0., PI, 0.]).unwrap();
        }
        let at = sys.controller.player.position;
        assert_eq!(at, sys.controller.prev_position);
        assert_eq!(sys.controller.player.velocity, Vec3::ZERO);
        assert_eq!(sys.controller.player.yaw, 0.);
        assert!(sys.controller.charged.is_some());
        assert!(!sys.pending_jump);
        assert_eq!(sys.view_offset, Vec3::ZERO);
        add_static_box(&mut world, Vec3::new(5., 1., 0.), Vec3::splat(0.35));
        for marker in [[5., 0., 0.], [200., 0., 0.], [f32::NAN; 3]] {
            assert!(sys.arrive(Some(&mut world), marker, [0.; 3]).is_err());
            assert_eq!(sys.controller.player.position, at);
        }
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

    #[derive(Default)]
    struct TestIce {
        loadings: std::cell::Cell<u32>,
        impact: std::cell::Cell<f32>,
        broken: std::cell::Cell<bool>,
    }

    impl IceSurface for TestIce {
        fn surface(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.)
        }

        fn contact(&self, feet: [f32; 3], down_speed: f32, dt: f32) -> Option<f32> {
            assert_eq!(feet[1], 0.);
            assert_eq!(dt, FIXED_DT);
            self.loadings.set(self.loadings.get() + 1);
            self.impact.set(down_speed);
            (!self.broken.get()).then_some(0.)
        }
    }

    fn ice_world(feet: f32) -> (RapierPhysicsWorld, PlayerController, CharacterId) {
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0., cfg.gravity, 0.));
        add_static_box(&mut world, Vec3::new(0., -1.5, 0.), Vec3::new(20., 0.5, 20.));
        let water = world.add_body(&BodyDesc::static_body(flat_ground_shape())).unwrap();
        world.mark_liquid_sheet(water).unwrap();
        let (ctrl, character) = test_player(&mut world, Vec3::Y * (feet + cfg.capsule_center_offset()));
        world.step(FIXED_DT);
        (world, ctrl, character)
    }

    fn ice_tick(
        world: &mut RapierPhysicsWorld,
        ctrl: &mut PlayerController,
        character: CharacterId,
        input: &PlayerInput,
        ice: &TestIce,
    ) {
        let loadings = ice.loadings.get();
        world.with_liquid_passthrough(|world| {
            ctrl.apply_ice(input, FIXED_DT, 1., world, character, Some(ice)).unwrap();
        });
        assert!(ice.loadings.get() <= loadings + 1);
        world.step(FIXED_DT);
    }

    #[test]
    fn local_ice_supports_landing_walking_and_jumping_then_breaks() {
        let (mut world, mut ctrl, id) = ice_world(0.65);
        let ice = TestIce::default();
        let idle = PlayerInput::default();
        for _ in 0..60 {
            ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
            if ctrl.player.grounded {
                break;
            }
        }
        assert!(ctrl.player.grounded);
        assert!(ice.impact.get() > 2.);
        assert!(approx(ctrl.player.position.y, PLAYER_CONTROLLER_OFFSET, 1.0e-4));

        let walk = PlayerInput { forward: 1., ..idle };
        for _ in 0..30 {
            ice_tick(&mut world, &mut ctrl, id, &walk, &ice);
            assert!(ctrl.player.grounded);
            assert!(approx(ctrl.player.position.y, PLAYER_CONTROLLER_OFFSET, 1.0e-4));
        }
        assert!(ctrl.player.position.z < -0.5);
        let contacts_before_jump = ice.loadings.get();
        let jump = PlayerInput { jump: true, ..idle };
        ice_tick(&mut world, &mut ctrl, id, &jump, &ice);
        assert!(!ctrl.player.grounded && ctrl.player.velocity.y > 0.);
        assert_eq!(ice.loadings.get(), contacts_before_jump);
        for _ in 0..120 {
            ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
            if ctrl.player.grounded {
                break;
            }
        }
        assert!(ctrl.player.grounded);
        assert!(approx(ctrl.player.position.y, PLAYER_CONTROLLER_OFFSET, 1.0e-4));

        ice.broken.set(true);
        ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
        assert!(!ctrl.player.grounded);
        for _ in 0..15 {
            ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
        }
        assert!(ctrl.player.position.y < -0.15);
        let underwater_loadings = ice.loadings.get();
        ice.broken.set(false);
        for _ in 0..90 {
            ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
        }
        assert_eq!(ice.loadings.get(), underwater_loadings);
        assert!(ctrl.player.grounded);
        assert!(approx(ctrl.player.position.y, -1. + PLAYER_CONTROLLER_OFFSET, 0.03));
    }

    #[test]
    fn ice_load_skips_a_bridge_and_normal_queries_still_see_liquid() {
        let (mut world, mut ctrl, id) = ice_world(0.9);
        let ice = TestIce::default();
        let idle = PlayerInput::default();
        // This overhead deck keeps the player on solid geometry above the ice.
        add_static_box(&mut world, Vec3::new(0., 0.48, 0.), Vec3::new(2., 0.23, 2.));
        world.step(FIXED_DT);
        for _ in 0..60 {
            ice_tick(&mut world, &mut ctrl, id, &idle, &ice);
        }
        assert!(ctrl.player.grounded && ctrl.player.position.y > 0.7);
        assert_eq!(ice.loadings.get(), 0);

        let origin = PVec3::new(5., 1., 0.);
        let ray = |world: &RapierPhysicsWorld| world.cast_ray_world(origin, -PVec3::Y, 3.);
        assert!(approx(ray(&world).point.y, 0., 1.0e-4));
        let through = world.with_liquid_passthrough(|world| ray(world));
        assert!(approx(through.point.y, -1., 1.0e-4));
        assert!(approx(ray(&world).point.y, 0., 1.0e-4));
    }

    #[test]
    fn charged_jump_edge_grace_and_heavy_landing() {
        for delay in [5, 6, 7] {
            let (mut world, mut sys) = ledge_system(3.0);
            sys.controller.enable_charged_jump();
            let walk = PlayerInput { forward: 1.0, ..Default::default() };
            for _ in 0..150 {
                sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
                if !sys.controller.player.grounded {
                    break;
                }
            }
            assert!(!sys.controller.player.grounded);
            for i in 1..=delay {
                let input = PlayerInput { jump: i == delay, jump_held: i == delay, ..walk };
                sys.apply(&input, FIXED_DT, Some(&mut world)).unwrap();
            }
            assert_eq!(sys.controller.player.velocity.y > 0.0, delay <= 6);
            assert!(!sys.controller.jump_hold_armed());
            for _ in 0..150 {
                sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world)).unwrap();
                if sys.controller.player.grounded {
                    break;
                }
            }
            assert_eq!(sys.controller.charged.as_ref().unwrap().recovery, 18);
        }
    }

    #[test]
    fn charged_jump_rapier_tap_partial_cap_and_recovery() {
        for h in [0, 4, 7, 10] {
            let mut world = test_world();
            let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
            stand(&mut ctrl, &mut world, ch);
            ctrl.enable_charged_jump();
            let held = PlayerInput { jump_held: true, ..Default::default() };
            for i in 0..=h {
                let input = PlayerInput {
                    jump: i == 0,
                    jump_held: h != 0,
                    jump_release: h == 0,
                    ..Default::default()
                };
                let out = tick(&mut ctrl, &mut world, ch, &input);
                assert_eq!(out.grounded, h != 0 && i < 10);
            }
            if h != 0 && h < 10 {
                tick(&mut ctrl, &mut world, ch, &PlayerInput {
                    jump_release: true, ..Default::default()
                });
            }
            assert_eq!(ctrl.last_jump_ticks(), Some(h));
            let depth = match h { 10 => 1., 7 => 0.6875, _ => 0.375 };
            assert_eq!(ctrl.jump_preparation(), depth);
            let expected = match h { 10 => 6.0, 7 => 29.52_f32.sqrt(), _ => 4.8 };
            assert!((ctrl.player.velocity.y - ctrl.cfg.gravity * FIXED_DT - expected).abs() < 0.01);
            for _ in 0..120 {
                if tick(&mut ctrl, &mut world, ch, &held).grounded {
                    break;
                }
            }
            assert_eq!(ctrl.jump_preparation(), 0.);
            assert_eq!(ctrl.charged.as_ref().unwrap().recovery, 12);
            for remaining in (1..=12).rev() {
                let input = PlayerInput {
                    jump: remaining == 4 || remaining == 3,
                    jump_release: true, ..Default::default()
                };
                assert!(tick(&mut ctrl, &mut world, ch, &input).grounded);
                assert_eq!(ctrl.jump_buffer() > 0.0, remaining <= 3);
            }
            assert!(!tick(&mut ctrl, &mut world, ch, &PlayerInput::default()).grounded);
        }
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
    fn labx8_spawn_barrel_blocks_player_world_queries() {
        let Ok(root) = std::env::var("GWE_ROOT") else { return };
        let world = load_level_physics(&root, "labx8", &PlayerConfig::default()).unwrap();
        let pos = PVec3::new(-49.34256, -19.83903, 79.03638);
        let hit = world.cast_ray_world(pos, PVec3::new(1., 0., 0.), 1.2);
        assert!(hit.hit && (hit.distance - 0.247).abs() < 0.03, "{hit:?}");
        assert!(world.capsule_blocked(pos, 0.55, 0.35));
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
            approx(cfg.run_speed, DEFAULT_RUN_SPEED, 1e-4),
            "run speed {} (expected {} at stock run_coef 1.9)",
            cfg.run_speed,
            DEFAULT_RUN_SPEED
        );
        assert!(
            approx(cfg.sprint_speed, DEFAULT_SPRINT_SPEED, 1e-4),
            "sprint speed {} (expected {} at stock sprint_koef 2.2)",
            cfg.sprint_speed,
            DEFAULT_SPRINT_SPEED
        );
        // Target tiers: walk 4.2-4.5, run 7.0-7.4, sprint 8.3-8.8 m/s.
        assert!((4.2..=4.5).contains(&cfg.walk_speed));
        assert!((7.0..=7.4).contains(&cfg.run_speed));
        assert!((8.3..=8.8).contains(&cfg.sprint_speed));
        // Non-stock coefficients scale the tiers proportionally.
        let custom = PlayerConfig::from_actor_ltx("[actor]\nrun_coef = 2.375\nsprint_koef = 1.65\n");
        assert!(approx(custom.run_speed, DEFAULT_RUN_SPEED * 1.25, 1e-4), "custom run {}", custom.run_speed);
        assert!(approx(custom.sprint_speed, DEFAULT_SPRINT_SPEED * 0.75, 1e-4), "custom sprint {}", custom.sprint_speed);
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
            assert!(approx(real.run_speed, DEFAULT_RUN_SPEED, 0.01), "real run {}", real.run_speed);
            assert!(approx(real.sprint_speed, DEFAULT_SPRINT_SPEED, 0.01), "real sprint {}", real.sprint_speed);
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

    /// Plan 96b §3 (M1): a grounded press opens the preparation at `h = 0` and
    /// takes off once with the old profile's base speed; every held 60 Hz tick
    /// counts one full input tick without a second impulse; the release closes
    /// the hold with the measured duration.
    #[test]
    fn jump_press_hold_release_measures_input_ticks_with_one_impulse() {
        use crate::jump_input::JumpTick;
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let press = PlayerInput {
            jump: true,
            jump_held: true,
            ..Default::default()
        };
        ctrl.apply(&press, FIXED_DT, &mut phys).unwrap();
        assert_eq!(ctrl.jump_tick(), JumpTick { press: true, release: None });
        assert!(ctrl.jump_hold_armed());
        assert_eq!(ctrl.jump_hold_ticks(), 0, "press tick starts at h = 0");
        assert!(!ctrl.player.grounded, "press takes off (old profile)");
        let takeoff_vy = ctrl.player.velocity.y;
        assert!(takeoff_vy > 5.0, "base jump speed taken: {takeoff_vy}");
        assert_eq!(ctrl.last_jump_ticks(), None);

        let hold = PlayerInput {
            jump_held: true,
            ..Default::default()
        };
        let mut vy = takeoff_vy;
        for expected in 1..=5u8 {
            ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
            assert_eq!(ctrl.jump_tick(), JumpTick::default());
            assert!(ctrl.jump_hold_armed());
            assert_eq!(ctrl.jump_hold_ticks(), expected);
            assert!(
                ctrl.player.velocity.y < vy,
                "holding adds no new impulse, only gravity"
            );
            vy = ctrl.player.velocity.y;
        }
        let release = PlayerInput {
            jump_release: true,
            ..Default::default()
        };
        ctrl.apply(&release, FIXED_DT, &mut phys).unwrap();
        assert_eq!(ctrl.last_jump_ticks(), Some(5), "release keeps the duration");
        assert!(!ctrl.jump_hold_armed());
        assert_eq!(ctrl.jump_hold_ticks(), 0);
        assert!(ctrl.player.velocity.y < vy, "release adds no second impulse");

        // After landing the stale hold never re-triggers a jump.
        for _ in 0..80 {
            ctrl.apply(&PlayerInput::default(), FIXED_DT, &mut phys).unwrap();
        }
        assert!(ctrl.player.grounded);
        assert_eq!(ctrl.last_jump_ticks(), Some(5));
        for _ in 0..10 {
            ctrl.apply(&PlayerInput::default(), FIXED_DT, &mut phys).unwrap();
            assert!(ctrl.player.grounded, "stale hold must not jump again");
        }
    }

    /// Plan 96b §3: a click shorter than one input tick delivers press and
    /// release in the same frame — both are processed in physical order, the
    /// hold is measured as 0 full ticks and one impulse is taken.
    #[test]
    fn jump_click_within_one_tick_measures_zero_and_jumps_once() {
        use crate::jump_input::JumpTick;
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let click = PlayerInput {
            jump: true,
            jump_release: true,
            ..Default::default()
        };
        ctrl.apply(&click, FIXED_DT, &mut phys).unwrap();
        assert_eq!(
            ctrl.jump_tick(),
            JumpTick { press: true, release: Some(0) }
        );
        assert_eq!(ctrl.last_jump_ticks(), Some(0));
        assert!(!ctrl.jump_hold_armed());
        assert!(!ctrl.player.grounded);
        assert!(ctrl.player.velocity.y > 5.0);
    }

    /// Plan 96b §3: a press in the air never opens a preparation (the 150 ms
    /// buffer stays the only airborne path) and that buffer lasts exactly 9
    /// ticks at 60 Hz.
    #[test]
    fn air_press_does_not_arm_the_hold_and_buffer_lasts_nine_ticks() {
        use crate::jump_input::JumpTick;
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        // First jump: a click in one tick.
        let click = PlayerInput {
            jump: true,
            jump_release: true,
            ..Default::default()
        };
        ctrl.apply(&click, FIXED_DT, &mut phys).unwrap();
        assert_eq!(ctrl.jump_buffer(), 0.0);
        assert!(!ctrl.player.grounded);
        // Press + hold while airborne: no preparation, only the buffer.
        let air_press = PlayerInput {
            jump: true,
            jump_held: true,
            ..Default::default()
        };
        ctrl.apply(&air_press, FIXED_DT, &mut phys).unwrap();
        assert_eq!(ctrl.jump_tick(), JumpTick::default());
        assert!(!ctrl.jump_hold_armed(), "no charging in the air");
        assert_eq!(ctrl.last_jump_ticks(), Some(0), "unchanged by the air press");
        assert!(ctrl.jump_buffer() > 0.0);
        let hold = PlayerInput {
            jump_held: true,
            ..Default::default()
        };
        // 0.15 s at 60 Hz is 9 decrements of 1/60 s: still clearly positive
        // after 8, within float noise of zero at 9 and exactly zero at 10.
        for tick in 1..=7 {
            ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
            assert!(ctrl.jump_buffer() > 0.0, "still positive at tick {tick}");
        }
        ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
        assert!(
            ctrl.jump_buffer() <= 1.0e-6,
            "9th tick exhausts the 150 ms buffer: {}",
            ctrl.jump_buffer()
        );
        ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
        assert_eq!(ctrl.jump_buffer(), 0.0);
        assert!(!ctrl.jump_hold_armed(), "air hold never arms");
        // Landing later with the key still held: no buffer, no auto jump.
        let mut landed = false;
        for tick in 0..80 {
            ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
            if ctrl.player.grounded {
                landed = true;
            } else if landed {
                panic!("held key auto-jumped after landing (tick {tick})");
            }
        }
        assert!(landed && ctrl.player.grounded);
    }

    /// Plan 96b §3: the step assist is suppressed in the take-off tick
    /// (`assist_on = was_grounded && !jumped`) and the free hold state can be
    /// dropped by pause / restore without a release edge.
    #[test]
    fn jump_hold_drops_on_reset_and_takeoff_never_step_assists() {
        let cfg = PlayerConfig::default();
        let (mut ctrl, mut phys) = settled_controller(cfg);
        let press = PlayerInput {
            jump: true,
            jump_held: true,
            ..Default::default()
        };
        ctrl.apply(&press, FIXED_DT, &mut phys).unwrap();
        assert!(ctrl.jump_hold_armed());
        ctrl.reset_jump_hold();
        assert!(!ctrl.jump_hold_armed());
        assert_eq!(ctrl.jump_hold_ticks(), 0);
        // Holding after the reset never re-arms without a fresh press.
        let hold = PlayerInput {
            jump_held: true,
            ..Default::default()
        };
        ctrl.apply(&hold, FIXED_DT, &mut phys).unwrap();
        assert!(!ctrl.jump_hold_armed());
        assert_eq!(ctrl.jump_tick(), crate::jump_input::JumpTick::default());
    }

    #[test]
    fn footstep_materials_latch_on_contacts_in_shared_and_standalone_worlds() {
        let cfg = PlayerConfig::default();
        for standalone in [false, true] {
            let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0., cfg.gravity, 0.));
            let body = world.add_body(&BodyDesc::static_body(flat_ground_shape())).unwrap();
            world.set_triangle_materials(body, [41, 41].into_iter(), [(41, "sand")].into_iter());
            world.step(FIXED_DT);
            let mut sys = PlayerSystem::new_shared_at(
                &mut world,
                cfg,
                PVec3::new(0., cfg.capsule_center_offset() + 0.05, 0.),
                FoliageField::empty(),
                WaterField::default(),
            ).unwrap();
            let mut shared = Some(world);
            if standalone { sys.own_world = shared.take(); }
            for _ in 0..30 {
                sys.apply(&PlayerInput::default(), FIXED_DT, shared.as_mut()).unwrap();
            }
            assert_eq!(sys.step_materials(), [None, None]);
            let input = PlayerInput { forward: 1., ..Default::default() };
            for _ in 0..60 {
                sys.apply_frame(&input, FIXED_DT, false, shared.as_mut()).unwrap();
                if sys.controller.gait_cycles_at(1.) >= 0.5 { break }
                assert_eq!(sys.step_materials(), [None, None]);
            }
            assert_eq!(sys.step_materials(), [None, Some(41)]);
            sys.physics_world_mut(shared.as_mut()).unwrap()
                .set_triangle_materials(body, [52, 52].into_iter(), [(52, "mud")].into_iter());
            for _ in 0..60 {
                sys.apply(&input, FIXED_DT, shared.as_mut()).unwrap();
                if sys.controller.gait_cycles_at(1.) >= 1.0 { break }
            }
            assert_eq!(sys.step_materials(), [Some(52), Some(41)]);
        }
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
            moved_by_pattern.push((name, moved, steps, ctrl.gait_cycles_at(1.0)));
        }
        let (_n0, first, first_steps, first_cycles) = moved_by_pattern[0];
        for (name, moved, steps, cycles) in &moved_by_pattern {
            if *steps == first_steps {
                assert_eq!(*cycles, first_cycles);
                assert_eq!((cycles * 2.0) as u64, (first_cycles * 2.0) as u64);
            }
            assert!((cycles - f64::from(*moved / (2. * DEFAULT_STEP_LENGTH))).abs() < 1e-5);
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

    #[test]
    fn releasing_run_glides_slightly_and_settles_without_drift() {
        let cfg = PlayerConfig::default();
        for (label, run, min_d, max_d) in [("walk", false, 0.20f32, 0.45f32), ("run", true, 0.55, 1.0)] {
            let mut world = test_world();
            let (mut ctrl, ch) = test_player(&mut world, Vec3::new(0.0, 0.95, 0.0));
            stand(&mut ctrl, &mut world, ch);
            let drive = PlayerInput {
                forward: 1.0,
                run,
                ..Default::default()
            };
            for _ in 0..90 {
                tick(&mut ctrl, &mut world, ch, &drive);
            }
            let speed = ctrl.player.horizontal_velocity.length();
            let expected_speed = if run { cfg.run_speed } else { cfg.walk_speed };
            assert!(approx(speed, expected_speed, 0.05), "{label}: cruise {speed}");
            let release = ctrl.player.position;
            let idle = PlayerInput::default();
            let mut stop_ticks = None;
            for i in 1..=60 {
                tick(&mut ctrl, &mut world, ch, &idle);
                if ctrl.player.horizontal_velocity.length() < 0.02 {
                    stop_ticks = Some(i);
                    break;
                }
            }
            let stop_ticks = stop_ticks.unwrap_or_else(|| panic!("{label}: did not stop"));
            let glide = xz_dist(release, ctrl.player.position);
            let expected_glide = expected_speed * expected_speed / (2.0 * cfg.ground_friction);
            println!(
                "glide {label}: speed {speed:.2} m/s -> {glide:.3} m (expected {expected_glide:.3} m) in {stop_ticks} ticks ({:.3} s)",
                stop_ticks as f32 * FIXED_DT
            );
            assert!(
                glide >= min_d && glide <= max_d,
                "{label}: glide {glide:.3} m outside [{min_d}, {max_d}]"
            );
            assert!(
                approx(glide, expected_glide, 0.06),
                "{label}: glide {glide:.3} m vs linear friction {expected_glide:.3} m"
            );
            // Noticeable inertia but promptly stopped (walk ~0.15 s, run ~0.24 s).
            assert!(stop_ticks >= 7 && stop_ticks <= 20, "{label}: stopped after {stop_ticks} ticks");
            // No residual drift or slide after stopping.
            let rest = ctrl.player.position;
            for _ in 0..30 {
                tick(&mut ctrl, &mut world, ch, &idle);
            }
            assert!(xz_dist(rest, ctrl.player.position) < 1.0e-3, "{label}: drifts after stopping");
            assert!(ctrl.player.horizontal_velocity.length() < 0.02);
            assert!(ctrl.player.grounded);
        }
    }

    #[test]
    fn jump_press_is_latched_across_frames_without_steps() {
        let cfg = PlayerConfig::default();
        let focus = ViewFocus {
            center: Vec3::new(0.0, 0.5, 0.0),
            radius: 4.0,
        };
        let mut world = test_world();
        let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
        for _ in 0..60 {
            sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world)).unwrap();
        }
        assert!(sys.controller.player.grounded, "player must settle on the floor");

        // (1) Deterministic zero-step frame: a jump press on a 1/600 s frame
        // (no physics step runs) must be consumed by the next 1/60 s step.
        sys.clock.reset();
        let press = PlayerInput {
            jump: true,
            ..Default::default()
        };
        let steps0 = sys
            .apply_frame(&press, 1.0 / 600.0, false, Some(&mut world))
            .unwrap();
        assert_eq!(steps0, 0, "1/600 s frame must run zero physics steps");
        assert!(sys.pending_jump, "jump press must be latched while no step ran");
        let steps1 = sys
            .apply_frame(&PlayerInput::default(), FIXED_DT, false, Some(&mut world))
            .unwrap();
        assert_eq!(steps1, 1);
        assert!(!sys.controller.player.grounded, "latched jump must fire on the next physics step");

        // Let it land before the multi-press test.
        for _ in 0..240 {
            sys.apply_frame(&PlayerInput::default(), 1.0 / 300.0, false, Some(&mut world))
                .unwrap();
            if sys.controller.player.grounded {
                break;
            }
        }
        assert!(sys.controller.player.grounded);

        // (2) 300 FPS render loop (most frames run 0 physics steps): 10 press
        // edges must produce exactly 10 jumps, none dropped and none repeated.
        let fps_dt = 1.0 / 300.0;
        let idle = PlayerInput::default();
        let mut presses = 0usize;
        let mut jumps = 0usize;
        let mut zero_step_presses = 0usize;
        while presses < 10 {
            // Wait until standing on the floor.
            let mut guard = 0;
            while !sys.controller.player.grounded && guard < 400 {
                sys.apply_frame(&idle, fps_dt, false, Some(&mut world)).unwrap();
                guard += 1;
            }
            assert!(sys.controller.player.grounded, "player never landed before press {}", presses + 1);
            let steps = sys
                .apply_frame(&press, fps_dt, false, Some(&mut world))
                .unwrap();
            if steps == 0 {
                zero_step_presses += 1;
            }
            presses += 1;
            let mut fired = !sys.controller.player.grounded;
            if fired {
                jumps += 1;
            }
            let mut guard = 0;
            while !(fired && sys.controller.player.grounded) && guard < 500 {
                sys.apply_frame(&idle, fps_dt, false, Some(&mut world)).unwrap();
                if !fired && !sys.controller.player.grounded {
                    fired = true;
                    jumps += 1;
                }
                guard += 1;
            }
            assert!(fired, "press {} was dropped at 300 FPS", presses);
        }
        println!(
            "jump latch 300 FPS: {presses} presses -> {jumps} jumps ({zero_step_presses} presses on 0-step frames)"
        );
        assert_eq!(jumps, 10, "every jump press must fire exactly once");
        assert!(
            zero_step_presses > 0,
            "the 300 FPS loop must exercise presses on frames without physics steps"
        );
        // Holding Space afterwards (no new press edge) must not auto-repeat.
        let mut guard = 0;
        while !sys.controller.player.grounded && guard < 400 {
            sys.apply_frame(&idle, fps_dt, false, Some(&mut world)).unwrap();
            guard += 1;
        }
        for _ in 0..120 {
            sys.apply_frame(&idle, fps_dt, false, Some(&mut world)).unwrap();
            assert!(sys.controller.player.grounded, "no jump may fire without a new press edge");
        }
        // (3) A press while paused is dropped instead of firing after resume.
        sys.apply_frame(&press, 1.0 / 600.0, true, Some(&mut world)).unwrap();
        assert!(!sys.pending_jump, "paused press must not be latched");
        sys.apply_frame(&idle, FIXED_DT, false, Some(&mut world)).unwrap();
        assert!(sys.controller.player.grounded, "paused press fired after resume");
    }

    #[test]
    fn foliage_slows_walk_but_does_not_block() {
        let cfg = PlayerConfig::default();
        let focus = ViewFocus {
            center: Vec3::new(0.0, 0.5, 0.0),
            radius: 4.0,
        };
        let mut world = test_world();
        let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
        for _ in 0..30 {
            sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world))
                .unwrap();
        }
        assert!(sys.controller.player.grounded);
        let start = sys.controller.player.position;
        // Bush cards 4 m ahead along -Z: two crossed vertical quads 2 m wide
        // and 1.8 m tall (the same shape level.cform bush cards have).
        let zb = start.z - 4.0;
        let card = |a: Vec3, b: Vec3, c: Vec3, d: Vec3| -> Vec<[[f32; 3]; 3]> {
            vec![
                [a.to_array(), b.to_array(), c.to_array()],
                [a.to_array(), c.to_array(), d.to_array()],
            ]
        };
        let mut tris = card(
            Vec3::new(-1.0, start.y, zb),
            Vec3::new(1.0, start.y, zb),
            Vec3::new(1.0, start.y + 1.8, zb),
            Vec3::new(-1.0, start.y + 1.8, zb),
        );
        tris.extend(card(
            Vec3::new(0.0, start.y, zb - 1.0),
            Vec3::new(0.0, start.y, zb + 1.0),
            Vec3::new(0.0, start.y + 1.8, zb + 1.0),
            Vec3::new(0.0, start.y + 1.8, zb - 1.0),
        ));
        sys.foliage = FoliageField::from_triangles(&tris, FOLIAGE_MARGIN);
        assert!(!sys.foliage.is_empty());
        let input = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let mut inside_speeds: Vec<f32> = Vec::new();
        let mut deep_inside = 0usize;
        let mut outside_after: Vec<f32> = Vec::new();
        for _ in 0..150 {
            sys.apply(&input, FIXED_DT, Some(&mut world)).unwrap();
            let p = sys.controller.player.position;
            let v = sys.controller.player.horizontal_velocity.length();
            let inside = sys.foliage.capsule_hits([p.x, p.y, p.z], FOLIAGE_CAPSULE_HEIGHT);
            if inside {
                inside_speeds.push(v);
                if (p.z - zb).abs() < 0.30 {
                    deep_inside += 1;
                    let ratio = v / cfg.walk_speed;
                    assert!(
                        (0.78..=0.85).contains(&ratio),
                        "inside bush speed {v:.2} m/s is {ratio:.3}x walk, expected ~{FOLIAGE_SPEED_SCALE}"
                    );
                }
            } else if p.z < zb - 2.0 {
                outside_after.push(v);
            }
        }
        let end = sys.controller.player.position;
        let traveled = start.z - end.z;
        let fast_outside = outside_after.iter().copied().fold(0.0f32, f32::max);
        println!(
            "foliage: traveled {traveled:.2} m through the cards; {} ticks inside, {deep_inside} deep; outside speed {fast_outside:.2} m/s, inside avg {:.2} m/s",
            inside_speeds.len(),
            inside_speeds.iter().sum::<f32>() / inside_speeds.len().max(1) as f32
        );
        assert!(
            traveled > 4.0,
            "bush cards blocked the player: only {traveled:.2} m traveled"
        );
        assert!(end.z < zb - 0.5, "player did not cross the bush card plane");
        assert!(deep_inside > 0, "player never got deep inside the foliage volume");
        assert!(
            approx(fast_outside, cfg.walk_speed, 0.05),
            "outside foliage the walk speed must stay full: {fast_outside} vs {}",
            cfg.walk_speed
        );
        assert!(sys.controller.player.grounded);

        // A solid trunk (box in the physics world) in the same place still blocks.
        let mut world2 = test_world();
        add_static_box(
            &mut world2,
            Vec3::new(0.0, 1.5, start.z - 4.0),
            Vec3::new(0.40, 1.5, 0.20),
        );
        let mut sys2 = spawn_player(&mut world2, &cfg, focus).unwrap();
        for _ in 0..30 {
            sys2.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world2))
                .unwrap();
        }
        for _ in 0..150 {
            sys2.apply(&input, FIXED_DT, Some(&mut world2)).unwrap();
        }
        let p2 = sys2.controller.player.position;
        let block_face_z = start.z - 4.0 + 0.20;
        println!(
            "solid trunk: player stopped at z={:.2}, trunk face z={:.2} (gap {:.2} m)",
            p2.z,
            block_face_z,
            p2.z - block_face_z
        );
        assert!(
            p2.z > block_face_z + cfg.capsule_radius,
            "solid trunk did not block the player (z {:.2} vs face {:.2})",
            p2.z,
            block_face_z
        );
    }


    /// Real-level foliage check on `factory/level.cform`: a bush card face
    /// (foliage material from `gamemtl.xr`, or fallback 37/95) is non-solid
    /// now — the player walks through it (and is slowed to ~80 % inside) —
    /// while a `tree_trunk` face (mat 39) still blocks. Ignored by default.
    #[test]
    #[ignore = "real level foliage scan: run with --ignored --nocapture"]
    fn real_level_factory_foliage_cards_passable_and_trunks_block() {
        let root = std::env::var("GWE_TEST_ROOT")
            .unwrap_or_else(|_| r"D:\Games\GlobalWarRust".to_string());
        let cform_path = Path::new(&root)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level.cform");
        if !cform_path.exists() {
            eprintln!("skip: {} is not present", cform_path.display());
            return;
        }
        let cfg = PlayerConfig::from_root(&root);
        let assets = AssetRoot::open(&root).expect("asset root");
        let data = assets
            .read("levels/factory/level.cform")
            .expect("read factory level.cform");
        let mesh = CformMesh::parse(&data).expect("parse factory level.cform");
        let materials = assets
            .read("gamemtl.xr")
            .ok()
            .and_then(|b| parse_gamemtl_lenient(&b));
        let veg = classify_cform(&mesh, materials.as_ref());
        println!(
            "factory classify: solid={} foliage={} ids={:?} fallback={}",
            veg.solid_faces.len(),
            veg.foliage_faces.len(),
            veg.foliage_ids,
            veg.used_fallback
        );
        assert!(!veg.foliage_faces.is_empty(), "no foliage faces classified");
        let (mut world, foliage) =
            load_level_physics_with_foliage(&root, "factory", &cfg).expect("load level world");
        assert!(!foliage.is_empty(), "foliage field must not be empty");

        let offset = cfg.capsule_center_offset();
        let cast_floor = |w: &RapierPhysicsWorld, x: f32, y0: f32, z: f32, max_d: f32| {
            let hit = w.cast_ray_world(
                PVec3::new(x, y0, z),
                PVec3::new(0.0, -1.0, 0.0),
                max_d,
            );
            hit.hit.then_some((hit.point.y, hit.normal.y))
        };

        // ---- (1) pick a reachable bush card face --------------------------
        let mut bush: Option<(Vec3, f32, Vec3, Vec3)> = None; // feet, yaw, face, dir
        for (k, &fi) in veg.foliage_faces.iter().enumerate() {
            if k % 17 != 0 {
                continue;
            }
            let Some(face) = mesh.faces.get(fi as usize) else { continue };
            let (Some(a), Some(b), Some(c)) = (
                mesh.vertices.get(face.v[0] as usize),
                mesh.vertices.get(face.v[1] as usize),
                mesh.vertices.get(face.v[2] as usize),
            ) else {
                continue;
            };
            let ymin = a[1].min(b[1]).min(c[1]);
            let ymax = a[1].max(b[1]).max(c[1]);
            if ymax - ymin < 0.5 || !(0.2..=1.2).contains(&(ymin - 0.0)) {
                // cards usually start near local ground; keep height sane
            }
            if ymax - ymin < 0.5 {
                continue;
            }
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let nx = e1[1] * e2[2] - e1[2] * e2[1];
            let ny = e1[2] * e2[0] - e1[0] * e2[2];
            let nz = e1[0] * e2[1] - e1[1] * e2[0];
            let nl = (nx * nx + ny * ny + nz * nz).sqrt();
            if nl < 1e-9 || (ny / nl).abs() > 0.5 {
                continue;
            }
            let hl = (nx * nx + nz * nz).sqrt();
            if hl < 1e-6 {
                continue;
            }
            let (hx, hz) = (nx / hl, nz / hl);
            let (cx, cy, cz) = (
                (a[0] + b[0] + c[0]) / 3.0,
                (a[1] + b[1] + c[1]) / 3.0,
                (a[2] + b[2] + c[2]) / 3.0,
            );
            for sign in [1.0f32, -1.0] {
                let dir = Vec3::new(hx * sign, 0.0, hz * sign);
                let sx = cx - dir.x * 2.5;
                let sz = cz - dir.z * 2.5;
                let Some((floor, ny0)) = cast_floor(&world, sx, cy + 0.5, sz, 4.0) else {
                    continue;
                };
                if ny0 < 0.65 || (floor - ymin).abs() > 1.2 {
                    continue;
                }
                let Some((floor_b, nyb)) =
                    cast_floor(&world, cx + dir.x * 1.6, cy + 0.5, cz + dir.z * 1.6, 4.0)
                else {
                    continue;
                };
                if nyb < 0.65 || (floor_b - floor).abs() > 0.3 {
                    continue;
                }
                if !spawn_clearance_ok(
                    &world,
                    PVec3::new(sx, floor + offset + 0.05, sz),
                    &cfg,
                ) {
                    continue;
                }
                // Corridor over the card and 1.7 m beyond: same floor, no
                // solid wall/trunk and no lateral obstruction.
                let mut clear = true;
                let side = Vec3::new(-dir.z, 0.0, dir.x);
                'corridor: for s in [0.5f32, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0] {
                    for l in [-0.35f32, 0.0, 0.35] {
                        let px = sx + dir.x * s + side.x * l;
                        let pz = sz + dir.z * s + side.z * l;
                        match cast_floor(&world, px, floor + 1.6, pz, 2.2) {
                            Some((y, ny)) => {
                                if ny < 0.6 || (y - floor).abs() > 0.35 {
                                    clear = false;
                                    break 'corridor;
                                }
                            }
                            None => {
                                clear = false;
                                break 'corridor;
                            }
                        }
                    }
                }
                if !clear {
                    continue;
                }
                let hray = world.cast_ray_world(
                    PVec3::new(sx, floor + 0.9, sz),
                    PVec3::new(dir.x, 0.0, dir.z),
                    4.2,
                );
                if hray.hit {
                    continue;
                }
                bush = Some((
                    Vec3::new(sx, floor, sz),
                    (-dir.x).atan2(-dir.z),
                    Vec3::new(cx, cy, cz),
                    dir,
                ));
                break;
            }
            if bush.is_some() {
                break;
            }
        }
        let (bush_feet, bush_yaw, bush_face, bush_dir) =
            bush.expect("no reachable foliage card found in factory");
        println!(
            "bush card: face=({:.2},{:.2},{:.2}) mat={} spawn=({:.2},{:.2},{:.2}) dir=({:.2},{:.2})",
            bush_face.x,
            bush_face.y,
            bush_face.z,
            mesh.faces[veg.foliage_faces[0] as usize].material,
            bush_feet.x,
            bush_feet.y,
            bush_feet.z,
            bush_dir.x,
            bush_dir.z
        );

        // Run one straight pass with the player system over a world/foliage.
        let run_pass = |w: &mut RapierPhysicsWorld,
                        field: FoliageField,
                        feet: Vec3,
                        yaw: f32,
                        dir: Vec3,
                        ticks: usize|
         -> (f32, f32, f32, f32, f32, f32, usize) {
            let spawn_feet = feet + Vec3::new(0.0, 0.03, 0.0);
            let center = spawn_feet + Vec3::new(0.0, offset, 0.0);
            let desc = player_character_desc(&cfg, PVec3::new(center.x, center.y, center.z));
            let ch = w.create_character(&desc).unwrap();
            w.step(FIXED_DT);
            let mut sys = PlayerSystem {
                controller: PlayerController::new(spawn_feet, cfg),
                character: ch,
                own_world: None,
                step_materials: [None; 2],
                step_snow: Default::default(),
                snow: None,
                foliage: field,
                water: WaterField::default(),
                clock: FixedClock::new(),
                alpha: 1.0,
                pending_jump: false,
        auto_move: None,
        standalone_tick: 0,
                view_offset: Vec3::ZERO,
            };
            sys.controller.player.yaw = yaw;
            for _ in 0..30 {
                sys.apply(&PlayerInput::default(), FIXED_DT, Some(w)).unwrap();
            }
            let start = sys.controller.player.position;
            let input = PlayerInput {
                forward: 1.0,
                ..Default::default()
            };
            let mut inside_v = (0.0f32, 0usize, 0.0f32);
            let mut outside_v = (0.0f32, 0usize, 0.0f32);
            for _ in 0..ticks {
                sys.apply(&input, FIXED_DT, Some(w)).unwrap();
                let p = sys.controller.player.position;
                let v = sys.controller.player.horizontal_velocity.length();
                if sys
                    .foliage
                    .capsule_hits([p.x, p.y, p.z], FOLIAGE_CAPSULE_HEIGHT)
                {
                    inside_v.0 += v;
                    inside_v.1 += 1;
                    inside_v.2 = inside_v.2.max(v);
                } else {
                    outside_v.0 += v;
                    outside_v.1 += 1;
                    outside_v.2 = outside_v.2.max(v);
                }
            }
            let end = sys.controller.player.position;
            let traveled = (end.x - start.x) * dir.x + (end.z - start.z) * dir.z;
            let _ = w.remove_character(ch);
            (
                traveled,
                inside_v.0 / inside_v.1.max(1) as f32,
                inside_v.1 as f32 / ticks as f32,
                outside_v.0 / outside_v.1.max(1) as f32,
                inside_v.2,
                outside_v.2,
                inside_v.1,
            )
        };

        // (1a) Old behaviour: full cform trimesh (foliage cards solid) blocks.
        let mut raw_world = {
            let mut remap = vec![u32::MAX; mesh.vertices.len()];
            let mut verts: Vec<PVec3> = Vec::with_capacity(mesh.vertices.len());
            let mut idx: Vec<[u32; 3]> = Vec::with_capacity(mesh.faces.len());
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
                    idx.push(tri);
                }
            }
            let mut w = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
            w.add_body(
                &BodyDesc::static_body(ColliderShape::trimesh(verts, idx))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
            w.step(FIXED_DT);
            w
        };
        let (old_travel, _, _, _, _, _, _) = run_pass(
            &mut raw_world,
            FoliageField::empty(),
            bush_feet,
            bush_yaw,
            bush_dir,
            180,
        );
        println!(
            "before fix (foliage solid in trimesh): traveled {old_travel:.2} m toward the card (blocked before 2.5 m plane)"
        );
        assert!(
            old_travel < 2.45,
            "old all-solid trimesh should block at the bush card, traveled {old_travel:.2} m"
        );

        // (1b) New behaviour: foliage cards are non-solid, player crosses the
        // card plane (2.5 m ahead) and continues > 4 m, slowed while inside.
        let (new_travel, inside_speed, inside_frac, outside_speed, inside_max, outside_max, inside_ticks) = run_pass(
            &mut world,
            foliage.clone(),
            bush_feet,
            bush_yaw,
            bush_dir,
            180,
        );
        let ratio = inside_max / cfg.walk_speed;
        let ratio_vs_out = inside_max / outside_max.max(1.0e-3);
        println!(
            "after fix: traveled {new_travel:.2} m; inside bush max speed {inside_max:.2} m/s ({ratio:.3}x walk, {ratio_vs_out:.3}x outside max {outside_max:.2}), avg {inside_speed:.2} m/s on {inside_ticks} ticks ({:.0} %), outside avg {outside_speed:.2} m/s",
            100.0 * inside_frac
        );
        assert!(
            new_travel > 4.0,
            "bush card still blocks the player: only {new_travel:.2} m traveled"
        );
        assert!(
            inside_ticks > 0 && (0.76..=0.85).contains(&ratio),
            "inside foliage max speed {inside_max:.2} m/s ({ratio:.3}x walk) not ~{FOLIAGE_SPEED_SCALE}x"
        );
        if outside_max > 2.5 {
            assert!(
                approx(outside_max, cfg.walk_speed, 0.15),
                "outside foliage speed {outside_max:.2} m/s should stay ~{} m/s",
                cfg.walk_speed
            );
        }

        // ---- (2) a tree trunk face (mat 39) still blocks -------------------
        let trunk_name_id = materials.as_ref().and_then(|m| {
            m.materials
                .iter()
                .find(|x| x.name.to_ascii_lowercase().contains("tree_trunk"))
                .map(|x| x.id as u16)
        });
        let trunk_mat = trunk_name_id.unwrap_or(39);
        let mut trunk: Option<(Vec3, f32, Vec3, Vec3, f32)> = None;
        for (k, &fi) in veg.solid_faces.iter().enumerate() {
            if k % 29 != 0 {
                continue;
            }
            let Some(face) = mesh.faces.get(fi as usize) else { continue };
            if face.material != trunk_mat {
                continue;
            }
            let (Some(a), Some(b), Some(c)) = (
                mesh.vertices.get(face.v[0] as usize),
                mesh.vertices.get(face.v[1] as usize),
                mesh.vertices.get(face.v[2] as usize),
            ) else {
                continue;
            };
            let ymin = a[1].min(b[1]).min(c[1]);
            let ymax = a[1].max(b[1]).max(c[1]);
            if ymax - ymin < 0.6 {
                continue;
            }
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let nx = e1[1] * e2[2] - e1[2] * e2[1];
            let ny = e1[2] * e2[0] - e1[0] * e2[2];
            let nz = e1[0] * e2[1] - e1[1] * e2[0];
            let nl = (nx * nx + ny * ny + nz * nz).sqrt();
            if nl < 1e-9 || (ny / nl).abs() > 0.35 {
                continue;
            }
            let hl = (nx * nx + nz * nz).sqrt();
            if hl < 1e-6 {
                continue;
            }
            let (hx, hz) = (nx / hl, nz / hl);
            let (cx, cy, cz) = (
                (a[0] + b[0] + c[0]) / 3.0,
                (a[1] + b[1] + c[1]) / 3.0,
                (a[2] + b[2] + c[2]) / 3.0,
            );
            for sign in [1.0f32, -1.0] {
                let dir = Vec3::new(hx * sign, 0.0, hz * sign);
                let dist = 1.5f32;
                let sx = cx - dir.x * dist;
                let sz = cz - dir.z * dist;
                let Some((floor, ny0)) = cast_floor(&world, sx, cy + 0.5, sz, 4.0) else {
                    continue;
                };
                if ny0 < 0.65 {
                    continue;
                }
                if !spawn_clearance_ok(
                    &world,
                    PVec3::new(sx, floor + offset + 0.05, sz),
                    &cfg,
                ) {
                    continue;
                }
                // Ground between the spawn and the trunk face must be flat.
                let mut clear = true;
                for s in [0.4f32, 0.8] {
                    let px = sx + dir.x * s;
                    let pz = sz + dir.z * s;
                    match cast_floor(&world, px, floor + 1.6, pz, 2.2) {
                        Some((y, ny)) if ny > 0.6 && (y - floor).abs() < 0.35 => {}
                        _ => {
                            clear = false;
                            break;
                        }
                    }
                }
                if !clear {
                    continue;
                }
                let hray = world.cast_ray_world(
                    PVec3::new(sx, floor + 0.5, sz),
                    PVec3::new(dir.x, 0.0, dir.z),
                    2.2,
                );
                if !hray.hit || !(1.0..=1.8).contains(&hray.distance) {
                    continue;
                }
                trunk = Some((
                    Vec3::new(sx, floor, sz),
                    (-dir.x).atan2(-dir.z),
                    Vec3::new(cx, cy, cz),
                    dir,
                    // The centroid can be metres above the capsule. For a
                    // leaning or tapered trunk use the measured approach ray.
                    hray.distance,
                ));
                break;
            }
            if trunk.is_some() {
                break;
            }
        }
        let (trunk_feet, trunk_yaw, trunk_face, trunk_dir, trunk_dist) =
            trunk.expect("no reachable tree_trunk face found in factory");
        let (trunk_travel, _, _, _, _, _, _) = run_pass(
            &mut world,
            foliage.clone(),
            trunk_feet,
            trunk_yaw,
            trunk_dir,
            120,
        );
        println!(
            "tree trunk (mat {trunk_mat}): face=({:.2},{:.2},{:.2}), spawn {trunk_dist:.1} m before it; traveled {trunk_travel:.2} m before blocking (stops at radius + offset)",
            trunk_face.x, trunk_face.y, trunk_face.z
        );
        assert!(
            trunk_travel < trunk_dist - 0.25,
            "tree trunk must block the player: traveled {trunk_travel:.2} m of {trunk_dist:.2} m to the face"
        );
        assert!(
            trunk_travel > 0.4,
            "player did not approach the tree trunk at all ({trunk_travel:.2} m)"
        );
    }


    /// Builds a unit horizontal-ish water quad field from four corner points
    /// (positions only; the water rasterizer uses triangle positions).
    fn synthetic_water(corners: [[f32; 3]; 4]) -> WaterField {
        use gwe_render::{MaterialBatch, WorldBlendMode, WorldMesh};
        let mut vertices: Vec<f32> = Vec::with_capacity(4 * 10);
        for p in corners {
            // pos(3) uv(2) normal(3) lm_uv(2)
            vertices.extend_from_slice(&[p[0], p[1], p[2], 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        }
        let indices = vec![0, 1, 2, 0, 2, 3];
        let mut batch = MaterialBatch::default();
        batch.water = true;
        batch.blend = WorldBlendMode::AlphaBlend;
        batch.index_start = 0;
        batch.index_count = 6;
        WaterField::from_level(&WorldMesh { vertices, indices }, &[batch])
    }

    fn swim_tick(
        ctrl: &mut PlayerController,
        world: &mut RapierPhysicsWorld,
        character: CharacterId,
        water: &WaterField,
        closed: impl Fn(f32, f32) -> bool,
        input: &PlayerInput,
        depth: f32,
    ) -> Option<MoveOutcome> {
        let out = swim::step(
            ctrl, &mut RapierPlayerPhysics { world, character }, water, closed, input,
            FIXED_DT, [depth, 2.1, 1.4], [0.; 2],
        ).unwrap();
        world.step(FIXED_DT);
        out
    }

    fn swim_test_water(surface: f32) -> WaterField {
        synthetic_water([
            [-8.0, surface, -8.0], [8.0, surface, -8.0],
            [8.0, surface, 2.0], [-8.0, surface, 2.0],
        ])
    }

    struct ExitTestIce {
        edge: f32,
        height: f32,
        takes_load: bool,
        loadings: std::cell::Cell<u32>,
    }

    impl ExitTestIce {
        fn new() -> Self {
            Self { edge: -0.55, height: 1.02, takes_load: true, loadings: 0.into() }
        }

        fn closed(&self, z: f32) -> bool {
            z <= self.edge
        }
    }

    impl IceSurface for ExitTestIce {
        fn surface(&self, _: f32, z: f32) -> Option<f32> {
            self.closed(z).then_some(self.height)
        }

        fn contact(&self, feet: [f32; 3], down_speed: f32, dt: f32) -> Option<f32> {
            assert!(approx(feet[1], self.height, 0.001));
            assert_eq!(down_speed, 0.0);
            assert_eq!(dt, FIXED_DT);
            self.loadings.set(self.loadings.get() + 1);
            (self.closed(feet[2]) && self.takes_load).then_some(self.height)
        }
    }

    fn exit_test_player(world: &mut RapierPhysicsWorld) -> (PlayerController, CharacterId) {
        let cfg = PlayerConfig::default();
        test_player(world, Vec3::Y * (cfg.capsule_center_offset() + 0.06))
    }

    fn exit_test_input() -> PlayerInput {
        PlayerInput { forward: 1.0, jump_held: true, ..Default::default() }
    }

    fn ice_exit_tick(
        world: &mut RapierPhysicsWorld,
        ctrl: &mut PlayerController,
        character: CharacterId,
        water: &WaterField,
        ice: &ExitTestIce,
        input: &PlayerInput,
    ) -> Option<MoveOutcome> {
        let outcome = swim::step_ice_exit(
            ctrl, &mut RapierPlayerPhysics { world, character }, water, ice,
            |_, z| ice.closed(z), input, FIXED_DT, [0.65, 1.15],
        ).unwrap();
        world.step(FIXED_DT);
        outcome
    }

    #[test]
    fn ice_exit_from_shallow_water_is_swept_and_loads_only_on_landing() {
        let mut world = test_world();
        let (mut ctrl, character) = exit_test_player(&mut world);
        let ice = ExitTestIce::new();
        let water = swim_test_water(ice.height);
        let held = exit_test_input();
        assert!(swim_tick(&mut ctrl, &mut world, character, &water, |_, z| ice.closed(z), &held, 1.2)
            .is_none());

        let no_jump = PlayerInput { jump_held: false, ..held };
        let away = PlayerInput { forward: -1.0, ..held };
        for input in [&no_jump, &away] {
            assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, input).is_none());
        }

        let mut ticks = 0;
        let mut previous = ctrl.player.position;
        loop {
            let input = if ticks == 0 { &held } else { &no_jump };
            let out = ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, input)
                .expect("continuous climb with a single press");
            ticks += 1;
            let feet = ctrl.player.position;
            assert!(feet.distance(previous) < 0.09, "discontinuous climb at tick {ticks}");
            assert!(feet.y >= previous.y - 0.0001);
            if out.grounded {
                break;
            }
            assert!(ticks < 60 && ctrl.swim.ice_exit.is_some());
            assert_eq!(ice.loadings.get(), 0);
            previous = feet;
        }
        assert!((38..=40).contains(&ticks));
        assert!(ctrl.swim.ice_exit.is_none());
        assert!(ctrl.player.grounded && world.character_grounded(character).unwrap());
        assert!(ctrl.player.position.z <= ice.edge - ctrl.cfg.capsule_radius);
        assert!(approx(ctrl.player.position.y, ice.height + PLAYER_CONTROLLER_OFFSET, 0.002));
        assert_eq!(ice.loadings.get(), 1);
        assert_eq!(ctrl.jump_buffer(), 0.0);
        assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &held).is_none());
    }

    #[test]
    fn ice_exit_rejects_bridge_and_cancels_when_blocked_or_unsupported() {
        let ice = ExitTestIce::new();
        let water = swim_test_water(ice.height);
        let mut world = test_world();
        let (mut ctrl, character) = exit_test_player(&mut world);
        add_static_box(&mut world, Vec3::new(0.0, 2.2, 0.0), Vec3::new(1.0, 0.05, 0.6));
        world.step(FIXED_DT);
        let held = exit_test_input();
        assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &held).is_none());
        assert_eq!(ice.loadings.get(), 0);

        for cancel in ["reverse", "lose ice", "blocked", "freeze"] {
            let mut world = test_world();
            let (mut ctrl, character) = exit_test_player(&mut world);
            let mut ice = ExitTestIce::new();
            assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &held).is_some());
            let feet = ctrl.player.position;
            match cancel {
                "lose ice" => ice.edge = -3.0,
                "blocked" => {
                    let underside = feet.y + 2.0 * ctrl.cfg.capsule_center_offset() + 0.001;
                    add_static_box(
                        &mut world,
                        Vec3::new(0.0, underside + 0.05, 0.0),
                        Vec3::new(1.0, 0.05, 0.6),
                    );
                    world.step(FIXED_DT);
                }
                "freeze" => ice.edge = 0.0,
                _ => {}
            }
            let input = if cancel == "reverse" { PlayerInput { forward: -1.0, ..held } } else { held };
            assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &input).is_none(),
                "climb continued after {cancel}");
            assert_eq!(ctrl.player.position, feet);
            assert!(ctrl.swim.ice_exit.is_none() && ctrl.swim.exit_consumed);
            assert_eq!(ctrl.player.velocity, Vec3::ZERO);
            assert_eq!(world.character_state(character).unwrap().vertical_velocity, 0.0);
            assert_eq!(ice.loadings.get(), 0);
        }
    }

    #[test]
    fn ice_exit_does_not_ground_player_when_rim_breaks_under_load() {
        let mut world = test_world();
        let (mut ctrl, character) = exit_test_player(&mut world);
        let ice = ExitTestIce { takes_load: false, ..ExitTestIce::new() };
        let water = swim_test_water(ice.height);
        let held = exit_test_input();
        for _ in 0..60 {
            if ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &held).is_none() {
                break;
            }
            assert!(!ctrl.player.grounded);
        }
        assert_eq!(ice.loadings.get(), 1);
        assert!(ctrl.swim.ice_exit.is_none() && ctrl.swim.exit_consumed);
        assert!(!ctrl.player.grounded && !world.character_grounded(character).unwrap());
        assert_eq!(ctrl.jump_buffer(), 0.0);
        assert!(ice_exit_tick(&mut world, &mut ctrl, character, &water, &ice, &held).is_none());
        assert_eq!(ice.loadings.get(), 1);
    }

    #[test]
    fn swimming_respects_requested_depth_and_leaves_through_open_water() {
        let mut world = test_world();
        let cfg = PlayerConfig::default();
        let (mut ctrl, character) = test_player(
            &mut world, Vec3::Y * (cfg.capsule_center_offset() + 0.06),
        );
        ctrl.player.yaw = 0.0;
        let water = swim_test_water(1.02);
        let closed = |_: f32, z: f32| z < -1.0;
        assert!(swim_tick(
            &mut ctrl, &mut world, character, &water, closed, &PlayerInput::default(), 1.2,
        ).is_none());
        for _ in 0..30 {
            assert!(swim_tick(
                &mut ctrl, &mut world, character, &water, closed, &PlayerInput::default(), 0.8,
            ).is_some());
        }
        // Walking snap must not pull the swimmer back down every few ticks.
        for _ in 0..15 {
            assert!(swim_tick(
                &mut ctrl, &mut world, character, &water, closed, &PlayerInput::default(), 0.8,
            ).is_some());
            assert!(approx(ctrl.player.position.y, 0.07, 0.005), "{:?}", ctrl.player.position);
        }
        assert!(approx(ctrl.eye().y, 1.14, 0.01));
        let into_ice = PlayerInput { forward: 1.0, ..Default::default() };
        ctrl.player.pitch = -0.6;
        for _ in 0..90 {
            assert!(swim_tick(&mut ctrl, &mut world, character, &water, closed, &into_ice, 0.8).is_some());
        }
        assert!(ctrl.player.position.z < -0.35);
        assert!(ctrl.player.position.z >= -1.0 + cfg.capsule_radius - 0.025);
        assert!(ctrl.player.position.y >= 0.04);

        let to_shore = PlayerInput { forward: -1.0, ..Default::default() };
        ctrl.player.pitch = 0.0;
        let left_water = (0..160).any(|_| {
            swim_tick(&mut ctrl, &mut world, character, &water, closed, &to_shore, 0.8).is_none()
        });
        assert!(left_water && ctrl.player.position.z > 1.8);
        for _ in 0..12 {
            tick(&mut ctrl, &mut world, character, &to_shore);
        }
        assert!(ctrl.player.grounded);
    }

    #[test]
    fn swimming_current_does_not_accumulate_as_player_input() {
        let mut world = test_world();
        let cfg = PlayerConfig::default();
        let (mut ctrl, character) = test_player(
            &mut world, Vec3::Y * (cfg.capsule_center_offset() + 0.15),
        );
        let water = swim_test_water(2.4);
        for _ in 0..60 {
            swim::step(
                &mut ctrl, &mut RapierPlayerPhysics { world: &mut world, character },
                &water, |_, _| false, &PlayerInput::default(), FIXED_DT,
                [1.2, 2.1, 1.4], [1., -0.5],
            ).unwrap().unwrap();
            world.step(FIXED_DT);
        }
        let pos = ctrl.player.position;
        assert!(approx(pos.x, 1., 0.1) && approx(pos.z, -0.5, 0.1), "{pos:?}");
    }

    #[test]
    fn swimming_floats_dives_and_ascends_without_steps_or_jump() {
        let mut world = test_world();
        let cfg = PlayerConfig::default();
        let (mut ctrl, character) = test_player(
            &mut world, Vec3::Y * (cfg.capsule_center_offset() + 0.15),
        );
        let water = swim_test_water(2.4);
        ctrl.player.yaw = 0.0;
        ctrl.gait_cycles = [2.4, 2.5];
        ctrl.jump_buffer = 0.1;
        ctrl.edge_grace = 0.1;
        for _ in 0..60 {
            assert!(swim_tick(
                &mut ctrl, &mut world, character, &water, |_, _| false, &PlayerInput::default(), 1.2,
            ).is_some());
        }
        let afloat = ctrl.player.position.y;
        assert!(approx(afloat + cfg.eye_height, 2.52, 0.04));
        ctrl.player.pitch = -0.65;
        let dive = PlayerInput { forward: 1.0, ..Default::default() };
        for _ in 0..30 {
            let out = swim_tick(&mut ctrl, &mut world, character, &water, |_, _| false, &dive, 1.2)
                .unwrap();
            assert!(!out.grounded);
        }
        assert!(ctrl.player.position.y < afloat - 0.3);
        assert!(ctrl.player.position.z < -0.8);
        let ascend = PlayerInput { jump_held: true, forward: 1.0, ..Default::default() };
        for _ in 0..35 {
            let out = swim_tick(&mut ctrl, &mut world, character, &water, |_, _| false, &ascend, 1.2)
                .unwrap();
            assert!(!out.grounded && out.velocity.y <= 1.41);
            assert_eq!(ctrl.last_effort(), MovementEffort::default());
        }
        assert!(ctrl.player.position.y > afloat);
        assert_eq!(ctrl.gait_cycles, [2.5, 2.5]);
        assert_eq!(ctrl.jump_buffer(), 0.0);
        assert_eq!(ctrl.edge_grace, 0.0);
    }

    #[test]
    fn swimming_cannot_ascend_through_a_bridge() {
        let mut world = test_world();
        add_static_box(&mut world, Vec3::Y * 2.2, Vec3::new(1.5, 0.1, 1.5));
        let cfg = PlayerConfig::default();
        let (mut ctrl, character) = test_player(
            &mut world, Vec3::Y * (cfg.capsule_center_offset() + 0.12),
        );
        let water = swim_test_water(2.0);
        let ascend = PlayerInput { jump_held: true, ..Default::default() };
        for _ in 0..60 {
            let out = swim_tick(
                &mut ctrl, &mut world, character, &water, |_, _| false, &ascend, 1.2,
            ).unwrap();
            let top = out.position.y + cfg.capsule_center_offset();
            assert!(top <= 2.1 + 0.005);
        }
        assert!(ctrl.player.position.y > 0.20);
    }

    #[test]
    fn swimming_beneath_deep_ice_cannot_surface_through_it() {
        let mut world = test_world();
        let cfg = PlayerConfig::default();
        let (mut ctrl, character) = test_player(
            &mut world, Vec3::Y * (cfg.capsule_center_offset() + 0.7),
        );
        let surface = 3.2;
        let water = swim_test_water(surface);
        let closed = |_: f32, z: f32| z < -1.0;
        ctrl.player.yaw = 0.0;
        ctrl.player.pitch = -0.5;
        let dive = PlayerInput { forward: 1.0, ..Default::default() };
        for _ in 0..65 {
            assert!(swim_tick(&mut ctrl, &mut world, character, &water, closed, &dive, 1.2).is_some());
        }
        assert!(ctrl.player.position.z < -1.8);
        let ascend = PlayerInput { jump_held: true, ..Default::default() };
        for _ in 0..90 {
            let out = swim_tick(&mut ctrl, &mut world, character, &water, closed, &ascend, 1.2)
                .unwrap();
            assert!(out.position.y + cfg.capsule_center_offset() <= surface);
        }
        assert!(ctrl.player.position.y > 1.2);
    }

    #[test]
    fn water_wading_slows_and_composes_with_foliage() {
        let cfg = PlayerConfig::default();
        let focus = ViewFocus {
            center: Vec3::new(0.0, 0.5, 0.0),
            radius: 4.0,
        };
        let walk_input = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        // Runs `ticks` of forward walk through `field` and returns
        // (start, end, steady horizontal speed, min/max per-tick speed step).
        let run = |field: WaterField,
                   foliage: FoliageField,
                   ticks: usize,
                   mut on_tick: Box<dyn FnMut(&PlayerSystem)>|
         -> (Vec3, Vec3, f32, f32) {
            let mut world = test_world();
            let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
            sys.water = field;
            sys.foliage = foliage;
            for _ in 0..30 {
                sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world))
                    .unwrap();
            }
            let start = sys.controller.player.position;
            let mut prev_v = 0.0f32;
            let mut max_step = 0.0f32;
            for _ in 0..ticks {
                sys.apply(&walk_input, FIXED_DT, Some(&mut world)).unwrap();
                let v = sys.controller.player.horizontal_velocity.length();
                max_step = max_step.max((v - prev_v).abs());
                prev_v = v;
                on_tick(&sys);
            }
            let end = sys.controller.player.position;
            (start, end, prev_v, max_step)
        };
        let flat = |y: f32| {
            synthetic_water([
                [-20.0, y, -20.0],
                [-20.0, y, 20.0],
                [20.0, y, 20.0],
                [20.0, y, -20.0],
            ])
        };

        // A stationary player, a dry bank and a submerged player produce
        // no walking wake. The ring must sit at the surface, not the feet.
        let mut scene = test_world();
        let mut walker = spawn_player(&mut scene, &cfg, focus).unwrap();
        walker.controller.player.position = Vec3::ZERO;
        walker.water = flat(0.4);
        assert!(walker.water_contact().is_none());
        walker.controller.player.horizontal_velocity = Vec3::X;
        assert_eq!(walker.water_contact(), Some([0., 0.4, 0.]));
        walker.controller.player.position.y = 0.5;
        assert!(walker.water_contact().is_none());
        walker.controller.player.position.y = -4.;
        assert!(walker.water_contact().is_none());

        // (1) Dry and ankle-deep (<= 0.12 m) water: walk speed unchanged.
        for (label, field) in [
            ("dry", WaterField::default()),
            ("ankle", flat(0.07)),
        ] {
            let (start, end, speed, _) =
                run(field, FoliageField::empty(), 90, Box::new(|_| {}));
            println!("water {label}: speed {speed:.2} m/s (walk {:.2})", cfg.walk_speed);
            assert!(
                approx(speed, cfg.walk_speed, 0.03),
                "water {label}: speed {speed:.2} should stay walk {:.2}",
                cfg.walk_speed
            );
            assert!(start.z - end.z > 4.0, "water {label}: did not walk ({:.2} m)", start.z - end.z);
        }

        // (2) Deep water (feet 1.5 m under the surface): steady speed = 0.72x.
        let (_, _, deep_speed, _) = run(
            flat(0.02 + 1.5),
            FoliageField::empty(),
            120,
            Box::new(|_| {}),
        );
        let ratio = deep_speed / cfg.walk_speed;
        println!(
            "water deep: speed {deep_speed:.2} m/s = {ratio:.3}x walk (expected 0.72)"
        );
        assert!(
            approx(ratio, 0.72, 0.01),
            "deep water speed ratio {ratio:.3}, expected 0.72"
        );

        // (3) Gradual shoreline: water plane slopes from ankle-deep at the
        // spawn to 1.5 m deep ~12 m ahead; the wade factor passes through
        // intermediate values and the speed follows without a jump.
        let scales: std::cell::RefCell<Vec<f32>> = std::cell::RefCell::new(Vec::new());
        let slope_field = synthetic_water([
            [-20.0, 0.02 + 0.05, 0.0],
            [-20.0, 0.02 + 1.5, -12.0],
            [20.0, 0.02 + 1.5, -12.0],
            [20.0, 0.02 + 0.05, 0.0],
        ]);
        let (_, _, shore_speed, max_step) = run(
            slope_field.clone(),
            FoliageField::empty(),
            150,
            Box::new(|sys| {
                let p = sys.controller.player.position;
                scales
                    .borrow_mut()
                    .push(slope_field.wade_speed_scale([p.x, p.y, p.z]));
            }),
        );
        let scales = scales.borrow().clone();
        let min_scale = scales.iter().copied().fold(1.0f32, f32::min);
        let intermediate = scales.iter().any(|&s| s > 0.74 && s < 0.95);
        println!(
            "water shoreline: min scale {min_scale:.3}, intermediate={intermediate}, speed {shore_speed:.2} m/s, max per-tick speed step {max_step:.3}"
        );
        assert!(intermediate, "shoreline never passed through intermediate wade scales");
        assert!(approx(min_scale, 0.72, 0.02), "shoreline didn't reach deep water: {min_scale:.3}");
        assert!(
            approx(shore_speed / cfg.walk_speed, 0.72, 0.02),
            "shoreline end speed ratio {:.3}",
            shore_speed / cfg.walk_speed
        );
        assert!(max_step <= cfg.ground_accel * FIXED_DT + 0.02, "shoreline speed jumped {max_step:.3} m/s in one tick");

        // (4) Foliage and water compose: deep water + bush cards => 0.72*0.80.
        let mut tris = Vec::new();
        let card = |a: Vec3, b: Vec3, c: Vec3, d: Vec3| -> Vec<[[f32; 3]; 3]> {
            vec![
                [a.to_array(), b.to_array(), c.to_array()],
                [a.to_array(), c.to_array(), d.to_array()],
            ]
        };
        let zb = -4.0f32;
        tris.extend(card(
            Vec3::new(-1.0, 0.0, zb),
            Vec3::new(1.0, 0.0, zb),
            Vec3::new(1.0, 1.8, zb),
            Vec3::new(-1.0, 1.8, zb),
        ));
        tris.extend(card(
            Vec3::new(0.0, 0.0, zb - 1.0),
            Vec3::new(0.0, 0.0, zb + 1.0),
            Vec3::new(0.0, 1.8, zb + 1.0),
            Vec3::new(0.0, 1.8, zb - 1.0),
        ));
        let bush = FoliageField::from_triangles(&tris, FOLIAGE_MARGIN);
        let mut inside_min = f32::MAX;
        let mut inside_ticks = 0usize;
        run(
            flat(0.02 + 1.5),
            bush,
            180,
            Box::new(|sys| {
                let p = sys.controller.player.position;
                if sys.foliage.capsule_hits([p.x, p.y, p.z], FOLIAGE_CAPSULE_HEIGHT) {
                    inside_ticks += 1;
                    inside_min = inside_min.min(sys.controller.player.horizontal_velocity.length());
                }
            }),
        );
        let expected = cfg.walk_speed * 0.72 * FOLIAGE_SPEED_SCALE;
        println!(
            "foliage+water: min speed inside bush {inside_min:.2} m/s (expected {expected:.2} = 0.72*0.80*walk) on {inside_ticks} ticks"
        );
        assert!(inside_ticks >= 5, "player never entered the bush in water");
        assert!(
            (inside_min - expected).abs() <= 0.12,
            "foliage + water speed {inside_min:.2} vs expected {expected:.2}"
        );
    }

    /// Plan 55/C4: W, D and W+D at the same gait must reach the same speed and
    /// cover the same distance — dry, in a bush, in deep water and in both.
    /// Before the fix the medium factor multiplied the input axes and the final
    /// wish length was clamped to 1, so a diagonal cancelled the slowdown
    /// (`0.72 * sqrt(2) > 1` -> full walk speed).
    #[test]
    fn diagonal_input_keeps_medium_slowdown() {
        let cfg = PlayerConfig::default();
        let focus = ViewFocus {
            center: Vec3::new(0.0, 0.5, 0.0),
            radius: 4.0,
        };
        // Foliage covering the whole test area: one horizontal quad at knee
        // height (the capsule samples knee / waist / chest).
        let all_bush = || {
            let tris = [
                [[-20.0f32, 0.36, -20.0], [20.0, 0.36, -20.0], [20.0, 0.36, 20.0]],
                [[-20.0f32, 0.36, -20.0], [20.0, 0.36, 20.0], [-20.0, 0.36, 20.0]],
            ];
            FoliageField::from_triangles(&tris, FOLIAGE_MARGIN)
        };
        let deep_water = || {
            synthetic_water([
                [-20.0, 0.02 + 1.5, -20.0],
                [-20.0, 0.02 + 1.5, 20.0],
                [20.0, 0.02 + 1.5, 20.0],
                [20.0, 0.02 + 1.5, -20.0],
            ])
        };
        let ticks = 120;
        // (label, foliage, water, expected speed factor)
        let media: [(&str, bool, bool, f32); 4] = [
            ("dry", false, false, 1.0),
            ("bush", true, false, FOLIAGE_SPEED_SCALE),
            ("water", false, true, 0.72),
            (
                "bush+water",
                true,
                true,
                FOLIAGE_SPEED_SCALE * 0.72,
            ),
        ];
        let tapes: [(&str, f32, f32); 3] = [("W", 1.0, 0.0), ("D", 0.0, 1.0), ("W+D", 1.0, 1.0)];
        for (label, bush, water, scale) in media {
            let expected = cfg.walk_speed * scale;
            let mut distances: Vec<(&str, f32)> = Vec::new();
            for (tape, forward, strafe) in tapes {
                let mut world = test_world();
                let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
                if bush {
                    sys.foliage = all_bush();
                }
                if water {
                    sys.water = deep_water();
                }
                for _ in 0..30 {
                    sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world))
                        .unwrap();
                }
                let input = PlayerInput {
                    forward,
                    strafe,
                    ..Default::default()
                };
                let start = sys.controller.player.position;
                for _ in 0..ticks {
                    sys.apply(&input, FIXED_DT, Some(&mut world)).unwrap();
                }
                let end = sys.controller.player.position;
                let steady = sys.controller.player.horizontal_velocity.length();
                let dist = xz_dist(start, end);
                println!(
                    "diag {label} {tape}: steady {steady:.3} m/s, target {expected:.3} m/s (walk {:.2} x {scale:.3}), {dist:.3} m in {ticks} ticks",
                    cfg.walk_speed
                );
                assert!(
                    approx(steady, expected, 0.05),
                    "diag {label} {tape}: steady speed {steady:.3} m/s, expected {expected:.3} m/s (walk {:.2} x {scale:.3})",
                    cfg.walk_speed
                );
                distances.push((tape, dist));
            }
            let first = distances[0].1;
            for (tape, dist) in &distances[1..] {
                assert!(
                    (dist - first).abs() <= 0.03,
                    "diag {label}: {tape} travelled {dist:.3} m vs W {first:.3} m for the same tape length"
                );
            }
        }
        // Direction change mid-run (W -> W+D): the new diagonal keeps the
        // medium slowdown and the speed never overshoots the target.
        for (label, bush, water, scale) in media {
            let expected = cfg.walk_speed * scale;
            let mut world = test_world();
            let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
            if bush {
                sys.foliage = all_bush();
            }
            if water {
                sys.water = deep_water();
            }
            for _ in 0..30 {
                sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world))
                    .unwrap();
            }
            let w = PlayerInput {
                forward: 1.0,
                ..Default::default()
            };
            let wd = PlayerInput {
                forward: 1.0,
                strafe: 1.0,
                ..Default::default()
            };
            let mut peak = 0.0f32;
            for i in 0..ticks {
                let input = if i < ticks / 2 { &w } else { &wd };
                sys.apply(input, FIXED_DT, Some(&mut world)).unwrap();
                peak = peak.max(sys.controller.player.horizontal_velocity.length());
            }
            let steady = sys.controller.player.horizontal_velocity.length();
            println!(
                "diag {label} W->W+D: steady {steady:.3} m/s, target {expected:.3} m/s, peak {peak:.3} m/s"
            );
            assert!(
                approx(steady, expected, 0.05),
                "diag {label} W->W+D: steady speed {steady:.3} m/s, expected {expected:.3} m/s"
            );
            assert!(
                peak <= expected + cfg.ground_accel * FIXED_DT + 0.02,
                "diag {label} W->W+D: peak speed {peak:.3} m/s overshot {expected:.3} m/s"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Plan 55/C2: step-down gap units and one agreed grounded flag
    // -----------------------------------------------------------------------

    /// Physics mock for the step-down: a flat surface `surface_y` under the
    /// capsule and a controller that never snaps to the ground (it reports
    /// airborne and leaves the capsule height untouched). `surface_below`
    /// returns the absolute surface height, `place_center` / `set_grounded`
    /// update the mock character state.
    struct StepDownMock {
        center: Vec3,
        surface_y: f32,
        grounded: bool,
        vy: f32,
        jump_speed: f32,
    }

    impl StepDownMock {
        fn new(center: Vec3, surface_y: f32, cfg: &PlayerConfig) -> Self {
            Self {
                center,
                surface_y,
                grounded: false,
                vy: 0.0,
                jump_speed: cfg.jump_speed,
            }
        }
    }

    impl PlayerPhysics for StepDownMock {
        fn move_character(
            &mut self,
            desired_velocity: Vec3,
            dt: f32,
        ) -> Result<MoveOutcome, String> {
            // Horizontal advance only: no ground snap, no vertical resolution.
            self.center.x += desired_velocity.x * dt;
            self.center.z += desired_velocity.z * dt;
            self.grounded = false;
            Ok(MoveOutcome {
                position: self.center,
                velocity: Vec3::new(desired_velocity.x, self.vy, desired_velocity.z),
                grounded: false,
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

        fn surface_below(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
            if origin.y - self.surface_y <= max_distance {
                Some(self.surface_y)
            } else {
                None
            }
        }

        fn place_center(&mut self, center: Vec3, grounded: bool) -> Result<(), String> {
            self.center = center;
            self.vy = 0.0;
            self.grounded = grounded;
            Ok(())
        }

        fn capsule_clear(
            &mut self,
            _center: Vec3,
            _motion: Vec3,
            _half_height: f32,
            _radius: f32,
        ) -> bool {
            // Synthetic world without solids: every swept segment is clear
            // (the mock only models one flat floor surface for the descent).
            true
        }

        fn set_grounded(&mut self, grounded: bool) {
            self.grounded = grounded;
        }
    }

    /// Plan 55/C2: a surface 0.10 m below the feet with no controller snap
    /// must produce a positive descent within the `3.4 / 60` m per-tick limit
    /// (the old `feet - (surface + offset)` gap subtracted the 0.90 m capsule
    /// centre offset a second time and was always negative, so the follow
    /// branch never ran), and the controller and backend grounded flags must
    /// agree so the next jump sees the same support.
    #[test]
    fn step_down_follows_surface_below_feet_without_kcc_snap() {
        let cfg = PlayerConfig::default();
        let dt = 1.0 / 60.0;
        let offset = cfg.capsule_center_offset();
        let feet_y = 0.0f32;
        let surface_y = feet_y - 0.10;
        let mut phys = StepDownMock::new(Vec3::new(0.0, feet_y + offset, 0.0), surface_y, &cfg);
        let mut ctrl = PlayerController::new(Vec3::new(0.0, feet_y, 0.0), cfg);
        ctrl.player.grounded = true; // supported on the previous tick
        let budget = cfg.step_rise_speed * dt; // 3.4 / 60 = 0.0567 m
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let out = ctrl.apply(&walk, dt, &mut phys).unwrap();
        let dropped = feet_y - ctrl.player.position.y;
        println!(
            "step-down synthetic: feet {feet_y:.3} -> {:.3} (drop {dropped:.4} m, budget {budget:.4} m), grounded {}/{}, surface {surface_y:.2}",
            ctrl.player.position.y, ctrl.player.grounded, phys.grounded
        );
        assert!(
            dropped > 1.0e-3,
            "no descent towards the surface 0.10 m below the feet: {dropped:.4} m"
        );
        assert!(
            dropped <= budget + 1.0e-4,
            "descent {dropped:.4} m exceeds the 3.4/60 budget {budget:.4} m"
        );
        assert!(
            approx(dropped, budget, 1.0e-3),
            "first tick should use the whole descent budget: {dropped:.4} vs {budget:.4}"
        );
        assert!(
            out.grounded && ctrl.player.grounded && phys.grounded,
            "grounded flags diverged: outcome {}, controller {}, physics {}",
            out.grounded,
            ctrl.player.grounded,
            phys.grounded
        );
        // The descent continues within the budget and stops in the clearance
        // band above the surface (skin gap 0.02 + step clearance margin).
        let mut prev_y = ctrl.player.position.y;
        for i in 0..12 {
            let out = ctrl.apply(&walk, dt, &mut phys).unwrap();
            let y = ctrl.player.position.y;
            let drop = prev_y - y;
            assert!(drop <= budget + 1.0e-4, "tick {i}: drop {drop:.4} m > budget");
            assert!(
                drop >= -1.0e-4,
                "tick {i}: step-down rose by {:.4} m",
                -drop
            );
            assert!(
                out.grounded && ctrl.player.grounded && phys.grounded,
                "tick {i}: grounded flags diverged: outcome {}, controller {}, physics {}",
                out.grounded,
                ctrl.player.grounded,
                phys.grounded
            );
            prev_y = y;
        }
        let rest = ctrl.player.position.y;
        println!(
            "step-down synthetic rest: feet {rest:.3} m = surface + {:.3} m (skin {PLAYER_CONTROLLER_OFFSET:.2})",
            rest - surface_y
        );
        assert!(
            rest >= surface_y + PLAYER_CONTROLLER_OFFSET - 1.0e-3
                && rest <= surface_y + 0.045,
            "resting feet {rest:.4} not in the clearance band above the surface {surface_y:.2}"
        );
        // Resting: no further creep and the support stays agreed.
        for _ in 0..10 {
            ctrl.apply(&walk, dt, &mut phys).unwrap();
        }
        assert!(
            approx(ctrl.player.position.y, rest, 1.0e-4),
            "crept at rest: {rest:.4} -> {:.4}",
            ctrl.player.position.y
        );
        assert!(ctrl.player.grounded && phys.grounded);
        // The next jump asks the backend: it must see the same support.
        let jump = PlayerInput {
            jump: true,
            ..Default::default()
        };
        ctrl.apply(&jump, dt, &mut phys).unwrap();
        assert!(
            approx(phys.vy, cfg.jump_speed, 1.0e-4),
            "jump did not fire through the backend grounded flag: vy {:.3}",
            phys.vy
        );
        assert!(!ctrl.player.grounded && !phys.grounded);
    }

    /// Builds a flat-floor world with a ledge `height` tall and spawns the
    /// player on top of it, settled and looking down `-Z` (yaw 0).
    fn ledge_system(height: f32) -> (RapierPhysicsWorld, PlayerSystem) {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        add_static_box(
            &mut world,
            Vec3::new(0.0, 0.5 * height, 0.0),
            Vec3::new(3.0, 0.5 * height, 3.0),
        );
        let focus = ViewFocus {
            center: Vec3::new(0.0, height + 1.0, 2.0),
            radius: 3.0,
        };
        let mut sys = spawn_player(&mut world, &cfg, focus).unwrap();
        for _ in 0..30 {
            sys.apply(&PlayerInput::default(), FIXED_DT, Some(&mut world))
                .unwrap();
        }
        assert!(sys.controller.player.grounded, "must settle on the ledge");
        assert!(
            approx(
                sys.controller.player.position.y,
                height + PLAYER_CONTROLLER_OFFSET,
                0.05
            ),
            "not on the ledge top: feet {:.3} vs {:.3}",
            sys.controller.player.position.y,
            height + PLAYER_CONTROLLER_OFFSET
        );
        (world, sys)
    }

    /// Walks off a 0.40 m ledge (drop below the 0.55 m follow range) and
    /// checks the smooth step-down: descent rate within `3.4 / 60` m per tick,
    /// grounded kept, no bounce, controller and backend flags equal on every
    /// tick; then repeats the walk with a pause, a save/restore at the
    /// descent midpoint, a jump from the ledge and a release of the keys
    /// mid-descent (no forward input).
    #[test]
    fn ledge_step_down_is_smooth_pauses_and_restores_at_midpoint() {
        let cfg = PlayerConfig::default();
        let height = 0.40f32;
        let budget = cfg.step_rise_speed * FIXED_DT;
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let idle = PlayerInput::default();
        // ---- reference run --------------------------------------------------
        let (mut world, mut sys) = ledge_system(height);
        let character = sys.character;
        let mut trace: Vec<f32> = Vec::new();
        let mut descents: Vec<usize> = Vec::new();
        let mut prev_y = sys.controller.player.position.y;
        let mut max_drop = 0.0f32;
        let mut flags_equal = true;
        for i in 0..150 {
            sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
            let y = sys.controller.player.position.y;
            let drop = prev_y - y;
            max_drop = max_drop.max(drop);
            if drop > 1.0e-3 {
                descents.push(i);
            }
            flags_equal &= sys.controller.player.grounded
                == world.character_grounded(character).unwrap_or(false);
            trace.push(y);
            prev_y = y;
        }
        let reference_end = sys.controller.player.position;
        println!(
            "ledge step-down: {} descent ticks {:?}, max drop {max_drop:.4} m/tick (budget {budget:.4}), end feet {:.3}, grounded {}",
            descents.len(),
            descents,
            reference_end.y,
            sys.controller.player.grounded
        );
        assert!(flags_equal, "controller and backend grounded flags diverged");
        assert!(
            descents.len() >= 4,
            "the 0.40 m drop was not followed smoothly: descent ticks {:?}",
            descents
        );
        assert!(
            max_drop <= budget + 1.0e-4,
            "per-tick drop {max_drop:.4} m exceeds the 3.4/60 budget {budget:.4} m"
        );
        assert!(
            approx(reference_end.y, PLAYER_CONTROLLER_OFFSET, 0.03),
            "did not reach the floor: feet {:.3}",
            reference_end.y
        );
        assert!(sys.controller.player.grounded);

        // ---- pause in the middle of the descent -----------------------------
        let first_descent = *descents.first().expect("no descent tick");
        let (mut world, mut sys) = ledge_system(height);
        let mut paused_ok = true;
        let mut pause_done = false;
        for i in 0..150 {
            if i == first_descent + 1 && !pause_done {
                let before = sys.controller.player.position;
                let grounded = sys.controller.player.grounded;
                for _ in 0..3 {
                    let steps = sys
                        .apply_frame(&walk, FIXED_DT, true, Some(&mut world))
                        .unwrap();
                    assert_eq!(steps, 0, "paused frames must run no physics step");
                    assert!(
                        (sys.controller.player.position - before).length() <= 1.0e-6,
                        "paused player moved"
                    );
                    assert_eq!(sys.controller.player.grounded, grounded);
                }
                paused_ok = true;
                pause_done = true;
                // resume with one exact step so the tick count stays aligned
                sys.clock.reset();
                sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
                continue;
            }
            sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
        }
        assert!(pause_done && paused_ok);
        let pause_end = sys.controller.player.position;
        println!(
            "ledge step-down pause: end feet {:.3} (reference {:.3})",
            pause_end.y, reference_end.y
        );
        assert!(
            (pause_end - reference_end).length() <= 0.05,
            "paused run diverged: {pause_end:?} vs {reference_end:?}"
        );
        assert!(sys.controller.player.grounded);

        // ---- save/restore at the midpoint of the descent --------------------
        let mid = first_descent + (descents.len() / 2).max(1);
        let (mut world, mut sys) = ledge_system(height);
        for i in 0..150 {
            if i == mid {
                let p = sys.controller.player;
                sys.restore_state(
                    p.position,
                    p.horizontal_velocity,
                    p.velocity.y,
                    p.grounded,
                    p.yaw,
                    p.pitch,
                    Some(&mut world),
                )
                .unwrap();
                assert!(approx(sys.controller.player.position.y, p.position.y, 1.0e-4));
                assert_eq!(sys.controller.player.grounded, p.grounded);
            }
            sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
        }
        let restore_end = sys.controller.player.position;
        println!(
            "ledge step-down restore at tick {mid}: end feet {:.3} (reference {:.3})",
            restore_end.y, reference_end.y
        );
        assert!(
            approx(restore_end.y, reference_end.y, 0.03),
            "restored run ended at {:.3} vs reference {:.3}",
            restore_end.y,
            reference_end.y
        );
        assert!(sys.controller.player.grounded);

        // ---- release the keys mid-descent (no forward input) ----------------
        let (mut world, mut sys) = ledge_system(height);
        for i in 0..150 {
            let input = if i > first_descent { &idle } else { &walk };
            sys.apply(input, FIXED_DT, Some(&mut world)).unwrap();
        }
        let idle_end = sys.controller.player.position;
        println!(
            "ledge step-down without input: end feet {:.3}, grounded {}",
            idle_end.y,
            sys.controller.player.grounded
        );
        assert!(
            approx(idle_end.y, PLAYER_CONTROLLER_OFFSET, 0.03),
            "without input the capsule did not settle on the floor: feet {:.3}",
            idle_end.y
        );
        assert!(sys.controller.player.grounded);

        // ---- jump from the ledge top ----------------------------------------
        let (mut world, mut sys) = ledge_system(height);
        sys.apply(
            &PlayerInput {
                jump: true,
                ..Default::default()
            },
            FIXED_DT,
            Some(&mut world),
        )
        .unwrap();
        assert!(!sys.controller.player.grounded, "jump did not leave the ledge");
        let mut landed = false;
        for _ in 0..180 {
            sys.apply(&idle, FIXED_DT, Some(&mut world)).unwrap();
            if sys.controller.player.grounded {
                landed = true;
                break;
            }
        }
        assert!(landed, "jump from the ledge never landed");
        assert!(
            approx(
                sys.controller.player.position.y,
                height + PLAYER_CONTROLLER_OFFSET,
                0.04
            ),
            "landed off the ledge: feet {:.3}",
            sys.controller.player.position.y
        );
    }

    /// Plan 55/C2: walking off a cliff taller than the follow range falls
    /// freely (grounded false, controller and backend agreed) and lands on the
    /// floor; the post-edge grace is a separate timer: a jump two ticks after
    /// leaving the edge still fires, a press after the grace window does not.
    #[test]
    fn cliff_edge_falls_and_post_edge_grace_is_a_separate_timer() {
        let cfg = PlayerConfig::default();
        let height = 1.0f32;
        let walk = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let idle = PlayerInput::default();
        let jump = PlayerInput {
            jump: true,
            ..Default::default()
        };
        // ---- free fall off the cliff ----------------------------------------
        let (mut world, mut sys) = ledge_system(height);
        let character = sys.character;
        let mut left_at: Option<usize> = None;
        let mut airborne = 0usize;
        let mut flags_equal = true;
        for i in 0..150 {
            sys.apply(&walk, FIXED_DT, Some(&mut world)).unwrap();
            let grounded = sys.controller.player.grounded;
            flags_equal &= grounded == world.character_grounded(character).unwrap_or(false);
            if !grounded {
                airborne += 1;
                if left_at.is_none() {
                    left_at = Some(i);
                }
            }
        }
        let landed = sys.controller.player.position;
        println!(
            "cliff edge: left at tick {:?}, airborne {airborne} ticks, end feet {:.3}, grounded {}",
            left_at,
            landed.y,
            sys.controller.player.grounded
        );
        assert!(flags_equal, "controller and backend grounded flags diverged");
        assert!(
            left_at.is_some() && airborne >= 3,
            "a 1.0 m drop must fall freely: left at {:?}, airborne {airborne}",
            left_at
        );
        assert!(approx(landed.y, PLAYER_CONTROLLER_OFFSET, 0.03), "did not land: feet {:.3}", landed.y);
        assert!(sys.controller.player.grounded);

        // ---- jump 2 ticks after leaving the edge (inside the grace) ---------
        let (mut world, mut sys) = ledge_system(height);
        let left = left_at.expect("never left the edge");
        let mut fired = false;
        for i in 0..150 {
            let input = if i == left + 2 { &jump } else { &walk };
            sys.apply(input, FIXED_DT, Some(&mut world)).unwrap();
            if i == left + 2 {
                fired = sys.controller.player.velocity.y > 3.0
                    || !sys.controller.player.grounded;
            }
        }
        println!("cliff edge: jump 2 ticks after leaving fired={fired}");
        assert!(fired, "post-edge grace did not accept the jump");

        // ---- the same press after the grace window does not fire ------------
        let late = left + (EDGE_GRACE_SECS / FIXED_DT).ceil() as usize + 2;
        let (mut world, mut sys) = ledge_system(height);
        let mut late_fired = false;
        for i in 0..150 {
            let input = if i == late { &jump } else if i <= left + 1 { &walk } else { &idle };
            sys.apply(input, FIXED_DT, Some(&mut world)).unwrap();
            if i == late && sys.controller.player.velocity.y > 0.0 {
                late_fired = true;
            }
        }
        println!("cliff edge: jump {late} (left at {left}) fired={late_fired}");
        assert!(
            !late_fired,
            "a press after the post-edge grace must not fire (tick {late}, left at {left})"
        );
    }

    // -----------------------------------------------------------------------
    // Plan 55/C6: spawn candidate validation (full capsule, support, reserve)
    // -----------------------------------------------------------------------

    fn spawn_focus(center: Vec3, radius: f32) -> ViewFocus {
        ViewFocus { center, radius }
    }

    /// Capsule centre resting [`SPAWN_GAP`] above a flat floor at `y`.
    fn resting_center(cfg: &PlayerConfig, x: f32, y: f32, z: f32) -> PVec3 {
        PVec3::new(x, y + cfg.capsule_center_offset() + SPAWN_GAP, z)
    }

    #[test]
    fn spawn_rejects_low_overhang_the_capsule_does_not_fit_under() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Solid mass on the +X side whose underside is 1.2 m above the floor:
        // the 1.8 m capsule placed at the focus overlaps it.
        add_static_box(
            &mut world,
            Vec3::new(1.8, 25.6, 0.0),
            Vec3::new(1.5, 24.4, 1.0),
        );
        let focus = spawn_focus(Vec3::new(0.0, 1.0, 0.0), 2.0);
        let bogus = resting_center(&cfg, 0.0, 0.0, 0.0);
        // The old cheap prefilters pass the pose: the head ray starts above the
        // overhang and the horizontal probes only sample heights 0.4/0.95/1.5.
        assert!(
            spawn_clearance_ok(&world, bogus, &cfg),
            "the 8-direction probe must still pass the low overhang"
        );
        assert!(!spawn_capsule_clear(&world, bogus, &cfg));
        assert!(!spawn_pose_valid(&world, bogus, &cfg));

        let pose = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect("a validated slot exists beside the overhang");
        assert!(!pose.forced, "a validated slot exists, no forced fallback");
        assert!(
            spawn_pose_valid(&world, pose.center, &cfg),
            "spawn pose fails the full validation: {:?}",
            pose.center
        );
        let moved = ((pose.center.x - bogus.x).powi(2) + (pose.center.z - bogus.z).powi(2)).sqrt();
        assert!(
            moved > 0.5,
            "spawn stayed at the invalid low-ceiling pose: {:?}",
            pose.center
        );
        println!("low overhang: rejected {bogus:?} -> spawn {:?}", pose.center);
    }

    #[test]
    fn spawn_rejects_thin_post_between_the_clearance_rays() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Thin post at 22.5 degrees, 0.38 m from the candidate: between the
        // 8 probe ray directions (0, 45, ...) and inside the capsule radius.
        let ang = 22.5f32.to_radians();
        let (px, pz) = (0.38 * ang.cos(), 0.38 * ang.sin());
        add_static_box(
            &mut world,
            Vec3::new(px, 1.0, pz),
            Vec3::new(0.06, 1.0, 0.06),
        );
        let focus = spawn_focus(Vec3::new(0.0, 1.0, 0.0), 2.0);
        let bogus = resting_center(&cfg, 0.0, 0.0, 0.0);
        assert!(
            spawn_clearance_ok(&world, bogus, &cfg),
            "the 8-ray probe must miss a post between its directions"
        );
        assert!(!spawn_capsule_clear(&world, bogus, &cfg));
        assert!(!spawn_pose_valid(&world, bogus, &cfg));

        let pose = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect("a validated slot exists away from the post");
        assert!(spawn_pose_valid(&world, pose.center, &cfg));
        let d = ((pose.center.x - px).powi(2) + (pose.center.z - pz).powi(2)).sqrt();
        assert!(
            d > cfg.capsule_radius,
            "spawn {d:.3} m from the post overlaps the capsule radius"
        );
        println!("thin post at ({px:.3}, {pz:.3}): rejected {bogus:?} -> spawn {:?}", pose.center);
    }

    #[test]
    fn spawn_finds_the_near_wall_behind_the_outer_wall() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Two thin walls on the same +X line: the outer one (0.60 m) hides the
        // near one (0.30 m, inside the capsule) from a clearance ray cast from
        // outside towards the candidate centre.
        add_static_box(
            &mut world,
            Vec3::new(0.30, 1.0, 0.0),
            Vec3::new(0.02, 1.0, 3.0),
        );
        add_static_box(
            &mut world,
            Vec3::new(0.60, 1.0, 0.0),
            Vec3::new(0.02, 1.0, 3.0),
        );
        let focus = spawn_focus(Vec3::new(0.0, 1.0, 0.0), 2.0);
        let bogus = resting_center(&cfg, 0.0, 0.0, 0.0);
        assert!(
            spawn_clearance_ok(&world, bogus, &cfg),
            "the outer wall must hide the near wall from the probe"
        );
        assert!(!spawn_capsule_clear(&world, bogus, &cfg));
        assert!(!spawn_pose_valid(&world, bogus, &cfg));

        let pose = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect("a validated slot exists on one side of the wall line");
        assert!(spawn_pose_valid(&world, pose.center, &cfg));
        assert!(
            (pose.center.x - bogus.x).abs() > 0.5,
            "spawn stayed inside the wall line: {:?}",
            pose.center
        );
        println!("two walls: rejected {bogus:?} -> spawn {:?}", pose.center);
    }

    #[test]
    fn spawn_narrow_door_is_a_valid_slot_and_the_wall_is_not() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Solid mass from 2.4 m up (blocks the wall top), dividing wall along
        // x = 0 with a 0.9 m doorway (z in [-0.45, 0.45]).
        add_static_box(
            &mut world,
            Vec3::new(0.0, 26.2, 0.0),
            Vec3::new(4.0, 23.8, 4.0),
        );
        add_static_box(
            &mut world,
            Vec3::new(0.0, 1.2, 1.725),
            Vec3::new(0.15, 1.2, 1.275),
        );
        add_static_box(
            &mut world,
            Vec3::new(0.0, 1.2, -1.725),
            Vec3::new(0.15, 1.2, 1.275),
        );
        // Focus in the doorway: the 0.9 m opening fits the 0.7 m capsule.
        let door = spawn_focus(Vec3::new(0.0, 1.0, 0.0), 1.0);
        let pose = find_spawn_pose(&world, door, &cfg, None, SpawnOptions::default())
            .expect("the doorway centre is a valid spawn slot");
        assert!(spawn_pose_valid(&world, pose.center, &cfg));
        assert!(
            approx(pose.center.x, 0.0, 0.05) && approx(pose.center.z, 0.0, 0.05),
            "spawn left the doorway: {:?}",
            pose.center
        );

        // Focus inside the wall next to the doorway: the wall itself (and the
        // solid above it) are not spawn slots, the search moves into a room.
        let wall = spawn_focus(Vec3::new(0.0, 1.0, 1.2), 3.0);
        let room = find_spawn_pose(&world, wall, &cfg, None, SpawnOptions::default())
            .expect("a room slot exists beside the doorway");
        assert!(spawn_pose_valid(&world, room.center, &cfg));
        assert!(
            room.center.x.abs() > 0.15 + cfg.capsule_radius - 0.05,
            "spawn is inside the dividing wall: {:?}",
            room.center
        );
        assert!(
            room.center.y < 2.4,
            "spawn is above the room ceiling: {:?}",
            room.center
        );
        println!("narrow door: doorway {:?}, beside wall {:?}", pose.center, room.center);
    }

    #[test]
    fn spawn_shortage_reports_an_explicit_failure_and_marks_a_forced_spawn() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        // Solid mass 1.2 m above the whole search area: the capsule never fits.
        add_static_box(
            &mut world,
            Vec3::new(0.0, 25.6, 0.0),
            Vec3::new(40.0, 24.4, 40.0),
        );
        let focus = spawn_focus(Vec3::new(0.0, 1.0, 0.0), 2.0);
        let err = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect_err("no free capsule exists under the 1.2 m mass");
        assert!(
            err.contains("no free player capsule"),
            "unexpected failure text: {err}"
        );
        assert!(find_spawn_center(&world, focus, &cfg).is_none());
        assert!(spawn_player(&mut world, &cfg, focus).is_err());

        // The forced fallback is opt-in only and carries the explicit marker.
        let forced = find_spawn_pose(
            &world,
            focus,
            &cfg,
            None,
            SpawnOptions {
                allow_forced: true,
            },
        )
        .expect("forced fallback returns the best raw floor hit");
        assert!(forced.forced, "forced pose must be marked");
        assert!(
            !spawn_capsule_clear(&world, forced.center, &cfg),
            "forced pose is expected to overlap: {:?}",
            forced.center
        );
        println!("shortage: err = {err}; forced = {:?}", forced.center);
    }

    #[test]
    fn spawn_reserve_gives_same_tick_players_different_slots_and_frees_on_leave() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        let focus = spawn_focus(Vec3::new(0.0, 0.5, 0.0), 4.0);
        let mut reserve = SpawnReserve::new();
        let (_a, pose_a) =
            spawn_player_with(&mut world, &cfg, focus, Some(&mut reserve), 1, SpawnOptions::default())
                .expect("first player spawn");
        assert!(!pose_a.forced);
        // The capsule of player 1 only enters the physics query index after the
        // next world step, so without the reserve the second spawn takes the
        // very same slot.
        let unscoped = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect("unreserved search");
        assert_eq!(
            unscoped.center, pose_a.center,
            "without a reserve two same-tick spawns overlap"
        );
        let (_b, pose_b) =
            spawn_player_with(&mut world, &cfg, focus, Some(&mut reserve), 2, SpawnOptions::default())
                .expect("second player spawn");
        let sep = ((pose_b.center.x - pose_a.center.x).powi(2)
            + (pose_b.center.z - pose_a.center.z).powi(2))
        .sqrt();
        assert!(
            sep >= 2.0 * cfg.capsule_radius + SPAWN_SLOT_MARGIN - 1.0e-3,
            "two same-tick players overlap: {sep:.3} m apart"
        );
        assert!(spawn_pose_valid(&world, pose_a.center, &cfg));
        assert!(spawn_pose_valid(&world, pose_b.center, &cfg));
        assert_eq!(reserve.len(), 2);
        assert!(reserve.conflicts(pose_a.center, &cfg));

        // Leave frees the slot: the next player takes player 1's exact slot.
        assert!(reserve.release(1));
        assert!(!reserve.conflicts(pose_a.center, &cfg));
        let (_c, pose_c) =
            spawn_player_with(&mut world, &cfg, focus, Some(&mut reserve), 3, SpawnOptions::default())
                .expect("third player spawn after the leave");
        assert_eq!(pose_c.center, pose_a.center, "freed slot is reused");
        assert_eq!(reserve.len(), 2);
        assert_eq!(reserve.slot_of(3), Some(pose_c.center));
        assert!(reserve.rename(3, 7));
        assert_eq!(reserve.slot_of(3), None);
        assert_eq!(reserve.slot_of(7), Some(pose_c.center));
        reserve.clear();
        assert!(reserve.is_empty());
        println!("reserve: a {:?}, b {:?}, reused {:?}", pose_a.center, pose_b.center, pose_c.center);
    }

    #[test]
    fn restore_of_a_known_pose_skips_the_spawn_search_and_keeps_the_position() {
        let cfg = PlayerConfig::default();
        let mut world = test_world();
        let focus = spawn_focus(Vec3::new(0.0, 0.5, 0.0), 4.0);
        let searched = find_spawn_pose(&world, focus, &cfg, None, SpawnOptions::default())
            .expect("focus spawn");
        assert!(
            approx(searched.center.x, 0.0, 1.0e-4) && approx(searched.center.z, 0.0, 1.0e-4),
            "fresh spawn near the focus: {:?}",
            searched.center
        );

        // A saved pose far from the focus is restored exactly: no search runs.
        let saved_feet = Vec3::new(12.0, 0.05, -7.0);
        let center = PVec3::new(
            saved_feet.x,
            saved_feet.y + cfg.capsule_center_offset(),
            saved_feet.z,
        );
        let mut sys = PlayerSystem::new_shared_at(
            &mut world,
            cfg,
            center,
            FoliageField::empty(),
            WaterField::default(),
        )
        .expect("a clear saved pose restores");
        let feet = sys.controller.player.position;
        assert!(
            approx(feet.x, saved_feet.x, 1.0e-5)
                && approx(feet.y, saved_feet.y, 1.0e-5)
                && approx(feet.z, saved_feet.z, 1.0e-5),
            "restored pose moved: {feet:?} vs {saved_feet:?}"
        );
        sys.restore_state(saved_feet, Vec3::ZERO, 0.0, true, 0.5, -0.1, Some(&mut world))
            .unwrap();
        let feet = sys.controller.player.position;
        assert!(
            approx(feet.x, saved_feet.x, 1.0e-5)
                && approx(feet.y, saved_feet.y, 1.0e-5)
                && approx(feet.z, saved_feet.z, 1.0e-5),
            "re-restored pose moved: {feet:?} vs {saved_feet:?}"
        );
        assert!(approx(sys.controller.player.yaw, 0.5, 1.0e-6));

        // A saved pose whose capsule overlaps a solid is reported, not moved.
        add_static_box(
            &mut world,
            Vec3::new(30.0, 1.0, 30.0),
            Vec3::new(1.0, 1.0, 1.0),
        );
        let blocked = PVec3::new(30.0, 1.0, 30.0);
        let err = match PlayerSystem::new_shared_at(
            &mut world,
            cfg,
            blocked,
            FoliageField::empty(),
            WaterField::default(),
        ) {
            Ok(_) => panic!("overlapping saved pose must be reported"),
            Err(err) => err,
        };
        assert!(err.contains("overlaps"), "unexpected error: {err}");
        println!("restore: saved {saved_feet:?} kept exactly; overlapping pose -> {err}");
    }
}
