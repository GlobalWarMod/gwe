//! Math re-exports ([`glam`]) and a minimal affine [`Transform`].

pub use glam::{Mat3, Mat4, Quat, Vec2, Vec3, Vec4};

/// Affine transform: translation, rotation and non-uniform scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    /// World-space translation.
    pub translation: Vec3,
    /// Unit quaternion rotation.
    pub rotation: Quat,
    /// Per-axis scale.
    pub scale: Vec3,
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Transform {
    /// Identity transform.
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    };

    /// Translation-only transform.
    pub const fn from_translation(translation: Vec3) -> Self {
        Self {
            translation,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        }
    }

    /// Rotation-only transform.
    pub const fn from_rotation(rotation: Quat) -> Self {
        Self {
            translation: Vec3::ZERO,
            rotation,
            scale: Vec3::ONE,
        }
    }

    /// Scale-only transform.
    pub const fn from_scale(scale: Vec3) -> Self {
        Self {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale,
        }
    }

    /// Full transform.
    pub const fn new(translation: Vec3, rotation: Quat, scale: Vec3) -> Self {
        Self {
            translation,
            rotation,
            scale,
        }
    }

    /// Column-major 4x4 matrix equivalent (`T * R * S`).
    pub fn matrix(&self) -> Mat4 {
        Mat4::from_scale_rotation_translation(self.scale, self.rotation, self.translation)
    }

    /// Transforms a point (translation applied, scale, then rotation).
    pub fn transform_point(&self, point: Vec3) -> Vec3 {
        self.rotation * (self.scale * point) + self.translation
    }

    /// Transforms a direction (no translation applied).
    pub fn transform_vector(&self, vector: Vec3) -> Vec3 {
        self.rotation * (self.scale * vector)
    }

    /// Composes two transforms: `self` is applied first, then `other` (`other * self`).
    ///
    /// Translation and rotation compose exactly; scale composes as `other.scale * self.scale`, so
    /// the result matches the matrix product for uniform scales.
    pub fn mul_transform(&self, other: &Transform) -> Transform {
        Transform {
            translation: other.transform_point(self.translation),
            rotation: other.rotation * self.rotation,
            scale: other.scale * self.scale,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_matrix_is_identity() {
        assert_eq!(Transform::IDENTITY.matrix(), Mat4::IDENTITY);
    }

    #[test]
    fn translation_only() {
        let t = Transform::from_translation(Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(t.transform_point(Vec3::new(-1.0, 0.5, 0.0)), Vec3::new(0.0, 2.5, 3.0));
        assert_eq!(t.transform_vector(Vec3::X), Vec3::X);
    }

    #[test]
    fn compose_matches_matrix_product() {
        let a = Transform::new(
            Vec3::new(1.0, 2.0, 3.0),
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            Vec3::splat(2.0),
        );
        let b = Transform::new(Vec3::new(-4.0, 0.5, 1.0), Quat::from_rotation_x(0.3), Vec3::splat(1.5));
        let composed = a.mul_transform(&b);
        let p = Vec3::new(0.25, -0.5, 0.75);
        let via_matrix = composed.matrix().transform_point3(p);
        let via_direct = b.transform_point(a.transform_point(p));
        assert!((via_matrix - via_direct).length() < 1e-4, "{via_matrix:?} vs {via_direct:?}");
    }

    #[test]
    fn matrix_roundtrip_point() {
        let t = Transform::new(
            Vec3::new(5.0, -2.0, 7.0),
            Quat::from_rotation_y(0.7),
            Vec3::new(2.0, 1.0, 0.5),
        );
        let p = Vec3::new(1.0, 2.0, 3.0);
        let expected = t.transform_point(p);
        let actual = t.matrix().transform_point3(p);
        assert!((expected - actual).length() < 1e-4);
    }
}