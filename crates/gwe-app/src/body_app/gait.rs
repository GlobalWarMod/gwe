//! Procedural first-person leg animation of the body rig (plan 48, wave 2C;
//! plan 46 §3.5 `BodyAnimState`).
//!
//! The third-person `stalker_animation.omf` clips are whole-body animations
//! (they move the hips/arms/head), so the first-person legs are animated
//! procedurally instead: a [`Gait`] turns the player's horizontal speed, the
//! grounded flag and the crouch key into a gait state
//! ([`GaitState::Idle`]/[`GaitState::Walk`]/[`GaitState::Run`]/
//! [`GaitState::Sprint`]/[`GaitState::Crouch`]/[`GaitState::Air`]) and a gait
//! cycle phase, and [`Gait::apply`] writes the hip/knee/ankle rotations into a
//! `gwe-anim` [`LocalPose`] on top of the bind pose.
//!
//! * **Deterministic** — the phase/amplitudes are a pure function of the
//!   inputs and `dt`, no randomness, no clock;
//! * **No per-frame allocation** — the pose is a reused `LocalPose` buffer
//!   (`copy_from_slice` of the bind pose) and the rig is precomputed bone
//!   indices + axes ([`GaitRig`]);
//! * **Cached while idle** — [`Gait::update`] returns `false` when the phase,
//!   amplitude, crouch and air weights did not change, so a standing player
//!   costs one float compare and the palette/instance upload is skipped.
//!
//! # Rotation math
//!
//! A leg bone is rotated about the **model-space** lateral axis (`+X`; the
//! character faces `+Z`, `+Y` is up) through its own origin: the delta is
//! expressed in the bone's parent frame (`axis_local = inverse(bind_global
//! (parent).rotation) * axis_model`) and pre-multiplied onto the local bind
//! rotation, so `global' = bind_global(parent) * R_local * bind_local` rotates
//! the bone and its children in the sagittal plane. Positive angle about `+X`
//! swings a leg backward (knee bend), negative forward (hip flexion).

use glam::{Mat4, Quat, Vec3};
use gwe_anim::{LocalPose, Skeleton};

/// Skeleton bones the procedural gait drives (`bip01_*` of the GW actor
/// skeletons). A model missing a bone simply keeps that joint at rest.
pub const PELVIS_BONE: &str = "bip01_pelvis";
/// Left thigh.
pub const L_THIGH_BONE: &str = "bip01_l_thigh";
/// Right thigh.
pub const R_THIGH_BONE: &str = "bip01_r_thigh";
/// Left calf (knee).
pub const L_CALF_BONE: &str = "bip01_l_calf";
/// Right calf (knee).
pub const R_CALF_BONE: &str = "bip01_r_calf";
/// Left foot (ankle).
pub const L_FOOT_BONE: &str = "bip01_l_foot";
/// Right foot (ankle).
pub const R_FOOT_BONE: &str = "bip01_r_foot";

/// Speed above which the player is walking (m/s).
pub const WALK_SPEED: f32 = 0.15;
/// Speed above which the gait is a run (m/s).
pub const RUN_SPEED: f32 = 2.6;
/// Speed above which the gait is a sprint (m/s).
pub const SPRINT_SPEED: f32 = 5.4;
/// Speed at which the stride reaches its full amplitude (m/s).
pub const FULL_STRIDE_SPEED: f32 = 1.2;
/// Residual speed below which the player counts as standing still (m/s): a
/// standing capsule keeps a few mm/s of horizontal velocity, which must not
/// advance the gait phase (idle cache).
pub const SPEED_DEADZONE: f32 = 0.02;

/// Pelvis drop of the crouch pose (m).
pub const CROUCH_DROP: f32 = 0.30;
/// Thigh forward flexion of the crouch pose (rad).
pub const CROUCH_THIGH: f32 = 0.85;
/// Knee bend of the crouch pose (rad).
pub const CROUCH_KNEE: f32 = 1.35;
/// Thigh forward flexion of the airborne pose (rad).
pub const AIR_THIGH: f32 = 0.32;
/// Knee bend of the airborne pose (rad).
pub const AIR_KNEE: f32 = 0.55;

/// Gait state of the first-person legs (logs, statistics, tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaitState {
    /// Standing still, upright.
    Idle,
    /// Standing still, crouched.
    Crouch,
    /// Walking.
    Walk,
    /// Running (Shift).
    Run,
    /// Sprinting (Shift + Ctrl).
    Sprint,
    /// Airborne (jump / fall).
    Air,
}

impl GaitState {
    /// Every state in declaration order.
    #[allow(dead_code)]
    pub const ALL: [GaitState; 6] = [
        GaitState::Idle,
        GaitState::Crouch,
        GaitState::Walk,
        GaitState::Run,
        GaitState::Sprint,
        GaitState::Air,
    ];

    /// Stable lower-case name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            GaitState::Idle => "idle",
            GaitState::Crouch => "crouch",
            GaitState::Walk => "walk",
            GaitState::Run => "run",
            GaitState::Sprint => "sprint",
            GaitState::Air => "air",
        }
    }

    /// Stride swing amplitude (thigh angle, radians) and knee bend limit.
    pub const fn stride(self) -> (f32, f32) {
        match self {
            GaitState::Idle | GaitState::Crouch => (0.34, 0.70),
            GaitState::Walk => (0.40, 0.85),
            GaitState::Run => (0.58, 1.15),
            GaitState::Sprint => (0.72, 1.35),
            GaitState::Air => (0.40, 0.80),
        }
    }
}

/// Player signals that drive the gait (one `Copy` struct per frame).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GaitInput {
    /// Horizontal speed of the player (m/s).
    pub speed: f32,
    /// On walkable ground.
    pub grounded: bool,
    /// Crouch key held (`Crouch` action).
    pub crouch: bool,
}

/// Precomputed bone handles of the gait: index + the model-space axes
/// expressed in the bone's parent frame + the local bind transform.
#[derive(Clone, Copy, Debug)]
pub struct BoneAxes {
    /// Bone index in the skeleton.
    pub index: usize,
    /// Model `+X` in the parent bone's local frame (lateral axis).
    pub x: Vec3,
    /// Model `+Y` in the parent bone's local frame (up, for the pelvis bob).
    pub y: Vec3,
    /// Model `+Z` in the parent bone's local frame.
    pub z: Vec3,
    /// Local bind rotation of the bone.
    pub bind_rotation: Quat,
    /// Local bind translation of the bone.
    pub bind_translation: Vec3,
}

impl BoneAxes {
    /// Resolves bone `name` in `skeleton`; `None` when the model has no such
    /// bone (the joint then stays at rest).
    pub fn resolve(skeleton: &Skeleton, name: &str) -> Option<Self> {
        let index = skeleton.find_bone(name)?;
        let parent_rot = skeleton
            .parent(index)
            .map(|p| skeleton.bind_global(p).to_scale_rotation_translation().1)
            .unwrap_or(Quat::IDENTITY);
        let inv = parent_rot.inverse();
        Some(Self {
            index,
            x: inv * Vec3::X,
            y: inv * Vec3::Y,
            z: inv * Vec3::Z,
            bind_rotation: skeleton.bind_local_rotation(index),
            bind_translation: skeleton.bind_local_translation(index),
        })
    }

    /// Writes the bone's local transform: the bind rotation pre-multiplied by
    /// the model-space rotation `(rx, ry, rz)` about the bone origin, and the
    /// bind translation shifted by `dy` along the model up axis.
    fn write(&self, pose: &mut LocalPose, rx: f32, ry: f32, rz: f32, dy: f32) {
        let Some(t) = pose.bones.get_mut(self.index) else {
            return;
        };
        let q = Quat::from_axis_angle(self.x, rx)
            * Quat::from_axis_angle(self.y, ry)
            * Quat::from_axis_angle(self.z, rz);
        t.rotation = (q * self.bind_rotation).normalize();
        t.translation = self.bind_translation + self.y * dy;
    }
}

/// Bone handles of the procedural gait for one model skeleton.
#[derive(Clone, Debug, Default)]
pub struct GaitRig {
    /// Pelvis (bob + crouch drop + sway).
    pub pelvis: Option<BoneAxes>,
    /// Left thigh.
    pub l_thigh: Option<BoneAxes>,
    /// Right thigh.
    pub r_thigh: Option<BoneAxes>,
    /// Left calf (knee).
    pub l_calf: Option<BoneAxes>,
    /// Right calf (knee).
    pub r_calf: Option<BoneAxes>,
    /// Left foot (ankle).
    pub l_foot: Option<BoneAxes>,
    /// Right foot (ankle).
    pub r_foot: Option<BoneAxes>,
}

impl GaitRig {
    /// Resolves every gait bone of `skeleton` (missing bones stay `None`).
    pub fn from_skeleton(skeleton: &Skeleton) -> Self {
        Self {
            pelvis: BoneAxes::resolve(skeleton, PELVIS_BONE),
            l_thigh: BoneAxes::resolve(skeleton, L_THIGH_BONE),
            r_thigh: BoneAxes::resolve(skeleton, R_THIGH_BONE),
            l_calf: BoneAxes::resolve(skeleton, L_CALF_BONE),
            r_calf: BoneAxes::resolve(skeleton, R_CALF_BONE),
            l_foot: BoneAxes::resolve(skeleton, L_FOOT_BONE),
            r_foot: BoneAxes::resolve(skeleton, R_FOOT_BONE),
        }
    }

    /// Number of gait bones found in the skeleton (`7` for the full actor
    /// skeleton).
    pub fn resolved(&self) -> usize {
        [
            self.pelvis,
            self.l_thigh,
            self.r_thigh,
            self.l_calf,
            self.r_calf,
            self.l_foot,
            self.r_foot,
        ]
        .iter()
        .filter(|b| b.is_some())
        .count()
    }

    /// `true` when no gait bone was found (the pose stays the bind pose).
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.resolved() == 0
    }
}

/// One smoothing step of a `0..=1` weight toward `target` (`k` is the frame
/// factor `1 - exp(-rate * dt)`); snaps to the target within 1e-3 so the
/// weight settles exactly and the idle frame reports "no change".
fn blend_weight(cur: f32, target: f32, k: f32) -> f32 {
    if (target - cur).abs() < 1.0e-3 {
        target
    } else if k <= 0.0 {
        cur
    } else {
        (cur + (target - cur) * k).clamp(0.0, 1.0)
    }
}

/// Procedural gait state: phase, smoothed weights and the current state.
#[derive(Clone, Debug)]
pub struct Gait {
    state: GaitState,
    /// Gait cycle phase (radians); one cycle = two steps.
    phase: f32,
    /// Smoothed stride amplitude (`0` = bind pose, `1` = full stride).
    amp: f32,
    /// Smoothed crouch weight (`0..=1`).
    crouch: f32,
    /// Smoothed airborne weight (`0..=1`).
    air: f32,
    /// Cycle frequency of the last update (Hz).
    freq: f32,
    /// Horizontal speed of the last update (m/s).
    speed: f32,
}

impl Default for Gait {
    fn default() -> Self {
        Self::new()
    }
}

impl Gait {
    /// Idle gait at phase 0 (the bind pose).
    pub fn new() -> Self {
        Self {
            state: GaitState::Idle,
            phase: 0.0,
            amp: 0.0,
            crouch: 0.0,
            air: 0.0,
            freq: 0.0,
            speed: 0.0,
        }
    }

    /// Current gait state.
    pub fn state(&self) -> GaitState {
        self.state
    }

    /// Gait cycle phase (radians).
    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Smoothed stride amplitude (`0..=1`).
    pub fn amplitude(&self) -> f32 {
        self.amp
    }

    /// Smoothed crouch weight (`0..=1`).
    pub fn crouch_weight(&self) -> f32 {
        self.crouch
    }

    /// Smoothed airborne weight (`0..=1`).
    #[allow(dead_code)]
    pub fn air_weight(&self) -> f32 {
        self.air
    }

    /// Cycle frequency of the last update (Hz).
    #[allow(dead_code)]
    pub fn frequency(&self) -> f32 {
        self.freq
    }

    /// Horizontal speed of the last update (m/s).
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// `true` while the gait moves the legs (amplitude, crouch or air weight
    /// above zero).
    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.amp > 0.0 || self.crouch > 0.0 || self.air > 0.0
    }

    /// Advances the gait by `dt` seconds for `input`.
    ///
    /// Returns `true` when the pose changed (the caller must re-apply the pose
    /// and re-upload the palette); `false` means the cached pose is still
    /// exact — the idle path costs a couple of float compares.
    pub fn update(&mut self, dt: f32, input: &GaitInput) -> bool {
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.1) } else { 0.0 };
        // Sub-deadzone speeds are the residual horizontal velocity of a
        // standing capsule: treating them as zero keeps the idle frame
        // bit-stable (no phase drift, the palette/instance upload is cached).
        let speed = if input.speed.is_finite() && input.speed > SPEED_DEADZONE {
            input.speed
        } else {
            0.0
        };
        // Crouch only shapes the standing/walking pose: at run/sprint speed
        // the same key is the sprint modifier (Shift + Ctrl) and the legs
        // keep the run cycle.
        let crouched = input.crouch && input.grounded && speed < RUN_SPEED;
        self.state = if !input.grounded {
            GaitState::Air
        } else if speed < WALK_SPEED {
            if crouched {
                GaitState::Crouch
            } else {
                GaitState::Idle
            }
        } else if speed < RUN_SPEED {
            GaitState::Walk
        } else if speed < SPRINT_SPEED {
            GaitState::Run
        } else {
            GaitState::Sprint
        };
        // Stride length grows with speed: ~1 m per cycle (two steps) at a
        // walk, ~2 m at a run; frequency = speed / stride.
        let stride = (0.95 + 0.16 * speed).clamp(1.0, 2.6);
        self.freq = if input.grounded { speed / stride } else { 0.0 };
        self.speed = speed;
        let amp_target = (speed / FULL_STRIDE_SPEED).clamp(0.0, 1.0);
        let crouch_target = if crouched { 1.0 } else { 0.0 };
        let air_target = if input.grounded { 0.0 } else { 1.0 };
        // Exponential smoothing (`1 - exp(-k dt)`) — frame-rate independent.
        // A weight within 1e-3 of its target snaps to it, so the idle state
        // settles exactly at zero and `update` can report "no change".
        let k = 1.0 - (-dt * 12.0).exp();
        let (phase0, amp0, crouch0, air0) = (self.phase, self.amp, self.crouch, self.air);
        self.phase = (self.phase + std::f32::consts::TAU * self.freq * dt)
            .rem_euclid(std::f32::consts::TAU);
        self.amp = blend_weight(self.amp, amp_target, k);
        self.crouch = blend_weight(self.crouch, crouch_target, k);
        self.air = blend_weight(self.air, air_target, k);
        (self.phase - phase0).abs() > 1.0e-4
            || (self.amp - amp0).abs() > 1.0e-4
            || (self.crouch - crouch0).abs() > 1.0e-4
            || (self.air - air0).abs() > 1.0e-4
    }

    /// Writes the current gait pose into `pose`: `pose` is first reset to
    /// `bind` (a `copy_from_slice`, no allocation) and then the pelvis, hips,
    /// knees and ankles are rotated in the sagittal plane.
    pub fn apply(&self, rig: &GaitRig, bind: &LocalPose, pose: &mut LocalPose) {
        if pose.bones.len() != bind.bones.len() || pose.bones.is_empty() {
            return;
        }
        pose.bones.copy_from_slice(&bind.bones);
        let a = self.amp;
        let cw = self.crouch;
        let aw = self.air;
        let (swing, knee_max) = self.state.stride();

        if let Some(pelvis) = &rig.pelvis {
            // Two vertical bobs per cycle (one per step) + a slight pelvis
            // yaw/roll sway; the crouch drops the hips, the feet stay planted
            // (the knee/thigh offsets below bring them back to the floor).
            let bob = -0.030 * a * (1.0 - (2.0 * self.phase).cos());
            let sway = 0.045 * a * self.phase.sin();
            pelvis.write(pose, 0.0, sway, 0.5 * sway, bob - CROUCH_DROP * cw);
        }

        let legs = [
            (&rig.l_thigh, &rig.l_calf, &rig.l_foot, self.phase, 0.0f32),
            (
                &rig.r_thigh,
                &rig.r_calf,
                &rig.r_foot,
                self.phase + std::f32::consts::PI,
                1.0f32,
            ),
        ];
        for (thigh, calf, foot, phase, side) in legs {
            let s = phase.sin();
            // Hip flexion (negative = forward), crouch / airborne offsets.
            let thigh_angle =
                -swing * a * s - CROUCH_THIGH * cw - AIR_THIGH * aw * (1.0 - 0.4 * side);
            // Knee bend peaks after the leg passes the body (heel lift).
            let knee_angle = knee_max * a * (0.5 - 0.5 * (phase + 0.9).cos())
                + CROUCH_KNEE * cw
                + AIR_KNEE * aw;
            // Ankle keeps the foot roughly level with the ground.
            let foot_angle = -0.55 * (thigh_angle + knee_angle) - 0.08 * a * s;
            if let Some(b) = thigh {
                b.write(pose, thigh_angle, 0.0, 0.0, 0.0);
            }
            if let Some(b) = calf {
                b.write(pose, knee_angle, 0.0, 0.0, 0.0);
            }
            if let Some(b) = foot {
                b.write(pose, foot_angle, 0.0, 0.0, 0.0);
            }
        }
    }
}

/// Model-space transform of the body rig: the model origin sits at the
/// player's **feet** (the actor models are modelled with the origin on the
/// floor and forward `+Z`), turned by the player yaw (`forward_xz(yaw) =
/// (-sin yaw, 0, -cos yaw)` in `gwe-net-session::player`, so the model `+Z`
/// needs a half turn: `rotation_y(yaw + PI)`).
pub fn body_model_matrix(feet: Vec3, yaw: f32) -> Mat4 {
    Mat4::from_translation(feet) * Mat4::from_rotation_y(yaw + std::f32::consts::PI)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `frames` frames of the same input into `g` and returns the state.
    fn run(g: &mut Gait, speed: f32, grounded: bool, crouch: bool, frames: usize) -> GaitState {
        for _ in 0..frames {
            g.update(1.0 / 60.0, &GaitInput { speed, grounded, crouch });
        }
        g.state()
    }

    #[test]
    fn state_selection_follows_speed_grounded_and_crouch() {
        let mut g = Gait::new();
        assert_eq!(g.state(), GaitState::Idle);
        assert!(!g.is_active());
        assert_eq!(run(&mut g, 0.0, true, false, 60), GaitState::Idle);
        assert_eq!(run(&mut g, 0.0, true, true, 60), GaitState::Crouch);
        assert_eq!(run(&mut g, 1.5, true, false, 60), GaitState::Walk);
        // The crouch key at run speed is the sprint modifier, not a crouch.
        assert_eq!(run(&mut g, 4.0, true, true, 60), GaitState::Run);
        assert_eq!(run(&mut g, 7.0, true, false, 60), GaitState::Sprint);
        assert_eq!(run(&mut g, 2.0, false, false, 60), GaitState::Air);
        // Back to idle: the amplitude decays to zero and the gait reports
        // "not active" again.
        assert_eq!(run(&mut g, 0.0, true, false, 180), GaitState::Idle);
        assert!(!g.is_active(), "amp/crouch/air must settle at zero: {:?}", g);
        assert_eq!(g.amplitude(), 0.0);
        assert_eq!(g.crouch_weight(), 0.0);
        assert_eq!(g.air_weight(), 0.0);
        // Every state has a distinct log name.
        let mut names: Vec<&str> = GaitState::ALL.iter().map(|s| s.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), GaitState::ALL.len());
    }

    #[test]
    fn idle_update_reports_no_change_and_the_phase_advances_only_when_moving() {
        let mut g = Gait::new();
        let idle = GaitInput { speed: 0.0, grounded: true, crouch: false };
        assert!(!g.update(1.0 / 60.0, &idle), "idle at rest changes nothing");
        assert!(!g.update(1.0 / 60.0, &idle));
        assert_eq!(g.phase(), 0.0);
        // Moving: the phase advances proportionally to the speed.
        let walk = GaitInput { speed: 1.5, grounded: true, crouch: false };
        let mut g1 = Gait::new();
        let mut g2 = Gait::new();
        for _ in 0..10 {
            g1.update(1.0 / 60.0, &walk);
        }
        let fast = GaitInput { speed: 3.0, grounded: true, crouch: false };
        for _ in 0..10 {
            g2.update(1.0 / 60.0, &fast);
        }
        assert!(g1.phase() > 0.0);
        // Short enough that the phase did not wrap around the cycle yet.
        assert!(g2.phase() > g1.phase(), "faster stride advances more phase");
        assert!(g2.frequency() > g1.frequency());
        assert!(g1.update(1.0 / 60.0, &walk));
    }

    #[test]
    fn gait_is_deterministic() {
        let mut a = Gait::new();
        let mut b = Gait::new();
        let inputs = [
            GaitInput { speed: 0.0, grounded: true, crouch: false },
            GaitInput { speed: 1.8, grounded: true, crouch: false },
            GaitInput { speed: 4.5, grounded: true, crouch: false },
            GaitInput { speed: 8.5, grounded: true, crouch: true },
            GaitInput { speed: 3.0, grounded: false, crouch: false },
            GaitInput { speed: 0.0, grounded: true, crouch: true },
        ];
        for _ in 0..10 {
            for input in &inputs {
                for _ in 0..7 {
                    assert_eq!(
                        a.update(1.0 / 60.0, input),
                        b.update(1.0 / 60.0, input)
                    );
                }
                assert_eq!(a.phase(), b.phase());
                assert_eq!(a.amplitude(), b.amplitude());
                assert_eq!(a.crouch_weight(), b.crouch_weight());
                assert_eq!(a.air_weight(), b.air_weight());
                assert_eq!(a.state(), b.state());
            }
        }
    }

    #[test]
    fn body_model_matrix_puts_the_feet_on_the_floor_and_faces_the_player_yaw() {
        let feet = Vec3::new(3.0, -1.5, 7.0);
        for yaw in [0.0f32, 0.7, -2.1, std::f32::consts::PI] {
            let m = body_model_matrix(feet, yaw);
            // Origin (model space) is at the feet.
            assert!((m.transform_point3(Vec3::ZERO) - feet).length() < 1e-5);
            // Model forward (+Z) points along the player look direction.
            let fwd = m.transform_vector3(Vec3::Z);
            let look = gwe_net_session::player::forward_xz(yaw);
            assert!(
                (fwd - look).length() < 1e-5,
                "yaw {yaw}: model forward {fwd:?} vs player forward {look:?}"
            );
            // Up stays up (the body never inherits the camera pitch).
            let up = m.transform_vector3(Vec3::Y);
            assert!((up - Vec3::Y).length() < 1e-5);
        }
    }
}
