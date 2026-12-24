//! Free camera (`--free-cam`): an inspection camera decoupled from the player
//! physics (`--play`) and from the orbit animation.
//!
//! The pose is a position plus look angles in the `--camera` / level
//! convention: `yaw = 0` looks along `+Z`, positive yaw turns towards `+X`
//! (right), positive pitch looks up. [`FreeCam::step`] is a pure function of
//! the frame delta and the movement axes, so the pose stays deterministic for
//! screenshots and unit tests (no input = the camera never moves).

use glam::Vec3;

use gwe_render::RenderView;

use crate::player::wrap_angle;

/// Flight speed without Shift (m/s).
pub const DEFAULT_SPEED: f32 = 8.0;
/// Slowest / fastest speed the mouse wheel can select (m/s).
pub const MIN_SPEED: f32 = 0.5;
pub const MAX_SPEED: f32 = 100.0;
/// Shift multiplies the flight speed.
pub const BOOST_MULTIPLIER: f32 = 4.0;
/// Maximum absolute pitch (degrees, `+-89`).
pub const MAX_PITCH_DEG: f32 = 89.0;
/// Mouse look sensitivity (radians per raw mouse unit), same as the player.
pub const MOUSE_SENSITIVITY: f32 = 0.002;
/// Per-notch speed factor of the mouse wheel.
const WHEEL_STEP: f32 = 1.25;
/// Startup log line describing the controls (logged once when the window
/// state is created).
pub const CONTROLS_HELP: &str =
    "free-cam: WASD move, Space/Ctrl up/down, mouse look, Shift x4, wheel speed, Esc release";

/// Movement axes of one frame (`from` the `gwe-input` gameplay action state:
/// `MoveForward/Back/Left/Right`, `Jump` = up, `Crouch` = down, `Sprint` =
/// boost).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FreeCamInput {
    /// `+1` = forward (W), `-1` = back (S); along the look direction.
    pub forward: f32,
    /// `+1` = right (D), `-1` = left (A); horizontal strafe.
    pub strafe: f32,
    /// `+1` = up (Space), `-1` = down (Ctrl/C); world `+Y`.
    pub up: f32,
    /// Shift held: [`BOOST_MULTIPLIER`] x speed.
    pub boost: bool,
}

/// Free camera state: position, look angles (radians) and flight speed (m/s).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreeCam {
    pub position: Vec3,
    /// Yaw around `+Y` in radians (`0` looks along `+Z`, positive turns right
    /// towards `+X`).
    pub yaw: f32,
    /// Pitch in radians (positive looks up), clamped to `+-89` degrees.
    pub pitch: f32,
    /// Flight speed in m/s (`0.5..=100`).
    pub speed: f32,
}

impl FreeCam {
    /// New camera at `position` looking at `yaw` / `pitch` (radians).
    pub fn new(position: Vec3, yaw: f32, pitch: f32) -> Self {
        let yaw = if yaw.is_finite() { wrap_angle(yaw) } else { 0.0 };
        let max_pitch = MAX_PITCH_DEG.to_radians();
        let pitch = if pitch.is_finite() {
            pitch.clamp(-max_pitch, max_pitch)
        } else {
            0.0
        };
        Self {
            position,
            yaw,
            pitch,
            speed: DEFAULT_SPEED,
        }
    }

    /// Start pose from `--camera x,y,z,yaw_deg,pitch_deg` (degrees).
    pub fn from_camera_pose(pose: [f32; 5]) -> Self {
        Self::new(
            Vec3::new(pose[0], pose[1], pose[2]),
            pose[3].to_radians(),
            pose[4].to_radians(),
        )
    }

    /// Start pose copied from a view camera (orbit / default level camera):
    /// position plus the look direction `target - position`.
    pub fn from_view(view: &RenderView) -> Self {
        let d = view.camera.target - view.camera.position;
        let len = d.length();
        let (yaw, pitch) = if len.is_finite() && len > 1e-4 && d.is_finite() {
            (d.x.atan2(d.z), (d.y / len).clamp(-1.0, 1.0).asin())
        } else {
            (0.0, 0.0)
        };
        Self::new(view.camera.position, yaw, pitch)
    }

    /// Unit look direction of the camera.
    pub fn dir(&self) -> Vec3 {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        Vec3::new(sy * cp, sp, cy * cp)
    }

    /// Horizontal right vector of the camera.
    pub fn right(&self) -> Vec3 {
        let (sy, cy) = self.yaw.sin_cos();
        Vec3::new(cy, 0.0, -sy)
    }

    /// Pose in the `--camera` tuple form (degrees).
    #[allow(dead_code)] // tests / parity with the `--camera` tuple
    pub fn pose(&self) -> [f32; 5] {
        [
            self.position.x,
            self.position.y,
            self.position.z,
            self.yaw.to_degrees(),
            self.pitch.to_degrees(),
        ]
    }

    /// Applies a mouse look delta (raw device units): moving the mouse right
    /// turns right, moving it down looks down; pitch is clamped to `+-89`
    /// degrees.
    pub fn look(&mut self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let max_pitch = MAX_PITCH_DEG.to_radians();
        self.yaw = wrap_angle(self.yaw + dx * MOUSE_SENSITIVITY);
        self.pitch = (self.pitch - dy * MOUSE_SENSITIVITY).clamp(-max_pitch, max_pitch);
    }

    /// Mouse wheel: increases / decreases the flight speed (`0.5..=100` m/s).
    pub fn speed_step(&mut self, notches: f32) {
        if !notches.is_finite() || notches == 0.0 {
            return;
        }
        self.speed = (self.speed * WHEEL_STEP.powf(notches)).clamp(MIN_SPEED, MAX_SPEED);
    }

    /// Advances the camera by one frame: `dt` seconds and the movement axes.
    /// Non-finite / non-positive `dt` is a no-op.
    pub fn step(&mut self, dt: f32, input: &FreeCamInput) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let fwd = input.forward.clamp(-1.0, 1.0);
        let strafe = input.strafe.clamp(-1.0, 1.0);
        let up = input.up.clamp(-1.0, 1.0);
        let wish = self.dir() * fwd + self.right() * strafe + Vec3::Y * up;
        let speed = self.speed * if input.boost { BOOST_MULTIPLIER } else { 1.0 };
        let delta = wish * speed * dt;
        if delta.is_finite() {
            self.position += delta;
        }
    }

    /// Places every view camera at this pose (position + look direction, same
    /// projection as `--camera` / [`crate::apply_camera_override`]).
    pub fn apply(&self, views: &mut [RenderView]) {
        let dir = self.dir();
        for v in views.iter_mut() {
            v.camera.position = self.position;
            v.camera.target = self.position + dir * 10.0;
            v.camera.up = Vec3::Y;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn forward_strafe_and_up_follow_yaw_pitch() {
        // yaw = 0 looks along +Z, right is +X.
        let mut cam = FreeCam::new(Vec3::ZERO, 0.0, 0.0);
        cam.step(
            1.0,
            &FreeCamInput {
                forward: 1.0,
                ..Default::default()
            },
        );
        assert!(close(cam.position.z, DEFAULT_SPEED), "W moves along +Z: {:?}", cam.position);
        assert!(close(cam.position.x, 0.0) && close(cam.position.y, 0.0));
        cam.position = Vec3::ZERO;
        cam.step(
            1.0,
            &FreeCamInput {
                strafe: 1.0,
                ..Default::default()
            },
        );
        assert!(close(cam.position.x, DEFAULT_SPEED), "D strafes right (+X)");
        assert!(close(cam.position.z, 0.0));
        cam.position = Vec3::ZERO;
        cam.step(
            1.0,
            &FreeCamInput {
                up: 1.0,
                ..Default::default()
            },
        );
        assert!(close(cam.position.y, DEFAULT_SPEED), "up moves along +Y");
        // S / A go backwards.
        cam.position = Vec3::ZERO;
        cam.step(
            1.0,
            &FreeCamInput {
                forward: -1.0,
                strafe: -1.0,
                ..Default::default()
            },
        );
        assert!(close(cam.position.z, -DEFAULT_SPEED) && close(cam.position.x, -DEFAULT_SPEED));
        // yaw = 90 deg turns towards +X: forward is +X, right is -Z.
        let mut turned = FreeCam::new(Vec3::ZERO, 90.0_f32.to_radians(), 0.0);
        turned.step(
            1.0,
            &FreeCamInput {
                forward: 1.0,
                ..Default::default()
            },
        );
        assert!(close(turned.position.x, DEFAULT_SPEED) && close(turned.position.z, 0.0));
        turned.position = Vec3::ZERO;
        turned.step(
            1.0,
            &FreeCamInput {
                strafe: 1.0,
                ..Default::default()
            },
        );
        assert!(close(turned.position.z, -DEFAULT_SPEED) && close(turned.position.x, 0.0));
        // Looking 45 deg up: forward gains height (fly along the view ray).
        let mut up = FreeCam::new(Vec3::ZERO, 0.0, 45.0_f32.to_radians());
        up.step(
            1.0,
            &FreeCamInput {
                forward: 1.0,
                ..Default::default()
            },
        );
        assert!(close(up.position.y, DEFAULT_SPEED * 0.70710678));
        assert!(close(up.position.z, DEFAULT_SPEED * 0.70710678));
    }

    #[test]
    fn shift_boost_scales_speed_and_dt_scales_the_step() {
        let mut cam = FreeCam::new(Vec3::ZERO, 0.0, 0.0);
        cam.step(
            0.5,
            &FreeCamInput {
                forward: 1.0,
                boost: true,
                ..Default::default()
            },
        );
        assert!(close(cam.position.z, DEFAULT_SPEED * BOOST_MULTIPLIER * 0.5));
        // Zero / negative / non-finite dt and zero input do not move the camera.
        let before = cam.position;
        for dt in [0.0f32, -1.0, f32::NAN, f32::INFINITY] {
            cam.step(dt, &FreeCamInput { forward: 1.0, ..Default::default() });
        }
        cam.step(1.0, &FreeCamInput::default());
        assert_eq!(cam.position, before);
    }

    #[test]
    fn mouse_look_turns_clamps_pitch_and_wraps_yaw() {
        let mut cam = FreeCam::new(Vec3::ZERO, 0.0, 0.0);
        // Mouse right (+dx): yaw grows towards +X (turns right).
        cam.look(500.0, 0.0);
        assert!(cam.yaw > 0.0, "mouse right turns right");
        assert!(close(cam.yaw, 500.0 * MOUSE_SENSITIVITY));
        // Mouse down (+dy) looks down.
        cam.look(0.0, 1000.0);
        assert!(cam.pitch < 0.0);
        // Pitch clamps at +-89 deg however far the mouse moves.
        let max = MAX_PITCH_DEG.to_radians();
        cam.look(0.0, -1.0e6);
        assert_eq!(cam.pitch, max);
        cam.look(0.0, 1.0e6);
        assert_eq!(cam.pitch, -max);
        // Yaw wraps into (-PI, PI].
        let mut spun = FreeCam::new(Vec3::ZERO, 0.0, 0.0);
        for _ in 0..100 {
            spun.look(1000.0, 0.0);
        }
        assert!(spun.yaw > -std::f32::consts::PI && spun.yaw <= std::f32::consts::PI);
        // Garbage deltas are ignored.
        let before = cam;
        cam.look(f32::NAN, f32::INFINITY);
        assert_eq!(cam, before);
    }

    #[test]
    fn camera_pose_roundtrip_and_view_start_pose() {
        let pose = [185.8f32, 18.9, 5.0, 30.0, -15.0];
        let cam = FreeCam::from_camera_pose(pose);
        let back = cam.pose();
        for i in 0..5 {
            assert!(close(back[i], pose[i]), "component {i}: {back:?} vs {pose:?}");
        }
        // -45 deg yaw looks towards (-X, +Z) in the `--camera` convention.
        let d = FreeCam::from_camera_pose([0.0, 0.0, 0.0, -45.0, 0.0]).dir();
        assert!(close(d.x, -0.70710678) && close(d.z, 0.70710678));
        // Start pose from a view camera aims along its target direction.
        let views = gwe_render::view::default_views((128, 72));
        let from_view = FreeCam::from_view(&views[0]);
        let want = (views[0].camera.target - views[0].camera.position).normalize();
        let got = from_view.dir();
        assert!(close(got.x, want.x) && close(got.y, want.y) && close(got.z, want.z));
        assert_eq!(from_view.position, views[0].camera.position);
        // `apply` puts every view at the free camera pose.
        let mut views = gwe_render::view::default_views((128, 72));
        cam.apply(&mut views);
        for v in &views {
            assert_eq!(v.camera.position, cam.position);
            let d = (v.camera.target - v.camera.position).normalize();
            let want = cam.dir();
            assert!(close(d.x, want.x) && close(d.y, want.y) && close(d.z, want.z));
            assert_eq!(v.camera.up, Vec3::Y);
        }
    }

    #[test]
    fn wheel_speed_stays_in_range() {
        let mut cam = FreeCam::new(Vec3::ZERO, 0.0, 0.0);
        assert_eq!(cam.speed, DEFAULT_SPEED);
        cam.speed_step(1.0);
        assert!(cam.speed > DEFAULT_SPEED);
        for _ in 0..100 {
            cam.speed_step(10.0);
        }
        assert_eq!(cam.speed, MAX_SPEED, "speed clamps to 100 m/s");
        for _ in 0..100 {
            cam.speed_step(-10.0);
        }
        assert_eq!(cam.speed, MIN_SPEED, "speed clamps to 0.5 m/s");
        let before = cam.speed;
        cam.speed_step(0.0);
        cam.speed_step(f32::NAN);
        assert_eq!(cam.speed, before);
        assert!(CONTROLS_HELP.contains("free-cam:"));
    }
}
