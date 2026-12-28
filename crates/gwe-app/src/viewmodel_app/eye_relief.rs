use glam::{Mat4, Quat, Vec3};
use gwe_render::Camera;

pub(super) fn height_fraction((width, height): (u32, u32)) -> f32 {
    0.45 * width.max(1).min(height.max(1)) as f32 / height.max(1) as f32
}

/// Rotate about the ocular centre by the shortest arc, preserving the
/// weapon's roll. Keep the whole rig on one transform, including the hands.
pub(super) fn align(
    camera: &Camera,
    viewport: (u32, u32),
    model: Mat4,
    (center, normal, radius): (Vec3, Vec3, f32),
    weight: f32,
) -> Mat4 {
    let (width, height) = viewport;
    if width == 0 || height == 0 || weight <= 0.0 || !radius.is_finite() || radius <= 0.0 {
        return model;
    }
    let Some(axis) = model.transform_vector3(normal).try_normalize() else {
        return model;
    };
    let Some(back) = (camera.position - camera.target).try_normalize() else {
        return model;
    };
    let tangent = (0.5 * camera.fov_y_deg.to_radians()).tan();
    if !tangent.is_finite() || tangent <= 0.0 || axis.dot(back) <= 0.0 {
        return model;
    }

    // At depth d the shorter viewport dimension spans 2*d*tan(fov/2)
    // times min(aspect, 1). Scale about the eye if a small ocular would
    // otherwise put the rim on the near plane.
    let depth = radius * model.x_axis.truncate().length() / (height_fraction(viewport) * tangent);
    let relief = depth.max(camera.near * 1.5);
    let t = weight.clamp(0.0, 1.0);
    let turn = Quat::IDENTITY.slerp(Quat::from_rotation_arc(axis, back), t);
    let scale = 1.0 + (relief / depth - 1.0) * t;
    let mut result =
        Mat4::from_scale_rotation_translation(Vec3::splat(scale), turn, Vec3::ZERO) * model;
    let target = camera.position - back * relief;
    let pivot = model.transform_point3(center).lerp(target, t);
    result.w_axis = (pivot - result.transform_vector3(center)).extend(1.0);
    if result.is_finite() {
        result
    } else {
        model
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewmodel_app::{camera_world, hud_rig_local};

    #[test]
    fn ocular_projects_to_center_with_near_clearance_and_constant_diameter() {
        let center = Vec3::new(0.04, 0.09, 0.13);
        let normal = Vec3::new(0.0, 0.06, -1.0).normalize();
        for (w, h, fov, radius) in [
            (1280, 720, 65.0, 0.021),
            (1024, 768, 48.0, 0.033),
            (720, 1280, 85.0, 0.011),
        ] {
            let camera = Camera::look_at(Vec3::new(12.0, 4.0, -5.0), Vec3::ZERO, fov);
            let model = camera_world(&camera) * hud_rig_local();
            let eye = (center, normal, radius);
            let aligned = align(&camera, (w, h), model, eye, 1.0);
            let world = aligned.transform_point3(center);
            assert!(world.distance(camera.position) > camera.near * 1.49);
            let axis = aligned.transform_vector3(normal).normalize();
            assert!(axis.dot((camera.position - world).normalize()) > 0.99999);
            let vp = camera.view_proj(w as f32 / h as f32);
            let ndc = vp.project_point3(world);
            assert!(ndc.truncate().length() < 0.0002);
            assert!((0.0..1.0).contains(&ndc.z));
            let edge = vp.project_point3(aligned.transform_point3(center + Vec3::X * radius));
            let diameter = (edge.x - ndc.x).abs() * w as f32 / w.min(h) as f32;
            assert!((diameter - 0.45).abs() < 0.001);
        }
    }

    #[test]
    fn blend_moves_about_the_lens_without_roll_or_a_hip_jump() {
        let camera = Camera::look_at(Vec3::ZERO, Vec3::NEG_Z, 60.0);
        let model = hud_rig_local();
        let center = Vec3::new(0.05, 0.1, 0.2);
        let pose = |normal, t| align(&camera, (800, 600), model, (center, normal, 0.02), t);
        let normal = Vec3::new(0.0, 0.1, -1.0);
        assert_eq!(pose(normal, 0.0), model);
        assert_eq!(pose(Vec3::ZERO, 1.0), model);
        assert_eq!(pose(Vec3::Z, 1.0), model);
        let start = model.transform_point3(center);
        let end = pose(normal, 1.0).transform_point3(center);
        for t in [0.1, 0.5, 0.9] {
            let frame = pose(normal, t);
            assert!(frame
                .transform_point3(center)
                .abs_diff_eq(start.lerp(end, t), 1e-5));
            assert!(frame.x_axis.truncate().normalize().dot(Vec3::NEG_X) > 0.99999);
        }
    }
}
