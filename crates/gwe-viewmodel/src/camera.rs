//! HUD camera: world/view transform, perspective projection to NDC.
//!
//! Camera-local frame (right-handed, same as `glam`): `+X` right, `+Y` up,
//! `-Z` forward. [`HudCamera::world`] maps camera-local points to world and
//! [`HudCamera::view`] is its inverse.
//!
//! NDC (only x/y are ever used by the solver):
//!
//! ```text
//! f      = 1 / tan(fov_y / 2)
//! x_ndc  = (x_view * f / aspect) / -z_view
//! y_ndc  = (y_view * f)          / -z_view
//! ```
//!
//! That is the x/y mapping of `glam::camera::rh::proj::opengl::perspective`
//! (and of the `directx`/`vulkan` variants — only the clip z range differs),
//! i.e. the screen centre is NDC `(0, 0)`. A point at or behind the camera plane
//! has no projection (`None`).

use glam::{Mat4, Quat, Vec2, Vec3};

/// Smallest camera-space depth (`-z_view`) the solver treats as "in front".
///
/// Points closer than this (or behind the camera) fail the solve with
/// [`crate::AimStatus::BehindCamera`].
pub const MIN_DEPTH: f32 = 1e-3;

/// Perspective HUD camera (the camera the HUD weapon is rendered with).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudCamera {
    /// Camera-local → world transform.
    pub world: Mat4,
    /// World → camera-local transform (`world.inverse()`).
    pub view: Mat4,
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Viewport aspect ratio (`width / height`).
    pub aspect: f32,
}

impl HudCamera {
    /// Camera from a world transform, vertical FOV (radians) and aspect ratio.
    ///
    /// `view` is derived once here so the hot path never inverts a matrix.
    pub fn new(world: Mat4, fov_y: f32, aspect: f32) -> Self {
        Self {
            world,
            view: world.inverse(),
            fov_y,
            aspect,
        }
    }

    /// Camera at `eye` with orientation `rotation` (camera-local → world).
    pub fn from_pose(eye: Vec3, rotation: Quat, fov_y: f32, aspect: f32) -> Self {
        Self::new(Mat4::from_rotation_translation(rotation, eye), fov_y, aspect)
    }

    /// Camera at the world origin looking down `-Z` (identity view).
    pub fn identity(fov_y: f32, aspect: f32) -> Self {
        Self::new(Mat4::IDENTITY, fov_y, aspect)
    }

    /// Focal length in `1 / tan(fov_y / 2)` units.
    #[inline]
    pub fn focal(&self) -> f32 {
        1.0 / (0.5 * self.fov_y).tan()
    }

    /// Camera orientation (camera-local → world rotation, normalized).
    #[inline]
    pub fn rotation(&self) -> Quat {
        let (_, rot, _) = self.world.to_scale_rotation_translation();
        if rot.length_squared() > 0.0 {
            rot.normalize()
        } else {
            Quat::IDENTITY
        }
    }

    /// Whether the camera parameters are usable (finite matrices, FOV in
    /// `(0, π)`, positive aspect).
    pub fn is_valid(&self) -> bool {
        self.world.is_finite()
            && self.view.is_finite()
            && self.fov_y.is_finite()
            && self.fov_y > 0.0
            && self.fov_y < std::f32::consts::PI
            && self.aspect.is_finite()
            && self.aspect > 0.0
    }

    /// World point → camera-local point.
    #[inline]
    pub fn to_view(&self, p_world: Vec3) -> Vec3 {
        self.view.transform_point3(p_world)
    }

    /// Project a camera-local point to NDC x/y; `None` at or behind the camera plane.
    #[inline]
    pub fn project_view(&self, p_view: Vec3) -> Option<Vec2> {
        if !p_view.is_finite() || p_view.z >= -MIN_DEPTH {
            return None;
        }
        let f = self.focal();
        let inv_depth = -1.0 / p_view.z;
        Some(Vec2::new(
            p_view.x * f / self.aspect * inv_depth,
            p_view.y * f * inv_depth,
        ))
    }

    /// Project a world point to NDC x/y; `None` at or behind the camera plane.
    #[inline]
    pub fn project(&self, p_world: Vec3) -> Option<Vec2> {
        self.project_view(self.to_view(p_world))
    }

    /// World-space translation of a rig offset expressed in cam_base space
    /// (`cam_base_rot` — rotation of the base frame relative to the camera-local
    /// frame, identity for [`crate::RotationMode::Off`]).
    #[inline]
    pub fn cam_base_to_world_delta(&self, cam_base_rot: Quat, offset: Vec3) -> Vec3 {
        self.rotation() * (cam_base_rot * offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec4;

    #[test]
    fn projection_matches_glam_perspective_xy() {
        let cam = HudCamera::identity(60.0_f32.to_radians(), 16.0 / 9.0);
        let proj = glam::camera::rh::proj::opengl::perspective(
            60.0_f32.to_radians(),
            16.0 / 9.0,
            0.05,
            100.0,
        );
        for p in [
            Vec3::new(0.0, 0.0, -0.5),
            Vec3::new(0.1, -0.2, -0.7),
            Vec3::new(-0.4, 0.3, -2.0),
        ] {
            let clip = proj * p.extend(1.0);
            let expected = Vec2::new(clip.x / clip.w, clip.y / clip.w);
            let got = cam.project_view(p).expect("in front");
            assert!((got - expected).length() < 1e-6, "{got:?} vs {expected:?}");
        }
    }

    #[test]
    fn center_and_behind_camera() {
        let cam = HudCamera::identity(70.0_f32.to_radians(), 4.0 / 3.0);
        assert_eq!(cam.project_view(Vec3::new(0.0, 0.0, -0.5)), Some(Vec2::ZERO));
        assert_eq!(cam.project_view(Vec3::new(0.0, 0.0, 0.5)), None);
        assert_eq!(cam.project_view(Vec3::new(0.0, 0.0, 0.0)), None);
        assert_eq!(cam.project_view(Vec3::new(0.0, 0.0, -1e-4)), None);
        assert!(!HudCamera::identity(0.0, 1.0).is_valid());
        assert!(!HudCamera::identity(1.0, 0.0).is_valid());
        assert!(!HudCamera::identity(f32::NAN, 1.0).is_valid());
        assert!(cam.is_valid());
    }

    #[test]
    fn world_pose_round_trip() {
        let rot = Quat::from_euler(glam::EulerRot::YXZ, 0.7, -0.3, 0.2);
        let cam = HudCamera::from_pose(Vec3::new(1.0, 2.0, 3.0), rot, 1.0, 1.5);
        let local = Vec3::new(0.25, -0.5, -2.0);
        let world = cam.world.transform_point3(local);
        let back = cam.to_view(world);
        assert!((back - local).length() < 1e-5, "{back:?}");
        // A point straight ahead in camera space projects to the centre.
        let ahead = cam.world.transform_point3(Vec3::new(0.0, 0.0, -3.0));
        assert!(cam.project(ahead).expect("ahead").length() < 1e-6);
        // The camera rotation recovers `rot`.
        let q = cam.rotation();
        let dot = (q * rot.conjugate()).xyz().length().min(1.0);
        assert!(2.0 * dot.asin() < 1e-5);
        // A camera-local offset maps back through the world rotation.
        let delta = cam.cam_base_to_world_delta(Quat::IDENTITY, Vec3::new(0.1, 0.2, 0.3));
        let view_delta = cam.view.transform_vector3(delta);
        assert!((view_delta - Vec3::new(0.1, 0.2, 0.3)).length() < 1e-5);
        // Homogeneous sanity: the view matrix is the inverse of world.
        let m = cam.view * cam.world;
        let v = Vec4::new(1.0, 2.0, 3.0, 1.0);
        let r = m * v;
        assert!((r - v).length() < 1e-5);
    }
}
