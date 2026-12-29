use glam::{Mat4, Vec3};

const NEAR: f32 = 0.05;

// Rows map forward distance to clip W and [near, far] to [0, W].
fn cone(pos: Vec3, dir: Vec3, up: Vec3, half: f32, far: f32) -> Mat4 {
    let row = |v: Vec3| v.extend(-v.dot(pos));
    let z = row(dir);
    Mat4::from_cols(
        row(dir.cross(up)) / half.tan(),
        row(up) / half.tan(),
        (z - glam::Vec4::W * NEAR) * (far / (far - NEAR)),
        z,
    )
    .transpose()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Projection {
    pub matrix: Mat4,
    pub eye: Vec3,
    pub range: f32,
    pub index: usize,
}

pub(super) fn projections(
    eye: Vec3,
    forward: Vec3,
    torch: bool,
    lamps: &[[f32; 8]],
) -> [Option<Projection>; 2] {
    if !eye.is_finite() {
        return [None; 2];
    }

    let flashlight = torch
        .then_some(forward)
        .and_then(Vec3::try_normalize)
        .map(|dir| {
            // Match lighting.wgsl's shoulder offset and torch_light's outer cone.
            let right = dir.cross(Vec3::Y).try_normalize().unwrap_or(Vec3::X);
            let shoulder = eye + right * 0.24;
            Projection {
                matrix: cone(shoulder, dir, right.cross(dir), 0.88_f32.acos(), 30.0),
                eye: shoulder,
                range: 30.,
                index: 0,
            }
        });

    // Approximate the lower hemisphere of a nearby indoor point light.
    let lamp = lamps
        .iter()
        .enumerate()
        .filter_map(|(index, l)| {
            let pos = Vec3::from_slice(l);
            let radius = l[3];
            let distance = pos.distance_squared(eye);
            if !l[..7].iter().all(|v| v.is_finite())
                || radius <= NEAR
                || !distance.is_finite()
                || distance >= radius * radius
                || !l[4..7].iter().any(|&v| v > 0.0)
            {
                return None;
            }
            Some((distance, pos, radius, index))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, pos, radius, index)| Projection {
            matrix: cone(pos, Vec3::NEG_Y, Vec3::Z, 60_f32.to_radians(), radius),
            eye: pos,
            range: radius,
            index,
        });
    [flashlight, lamp]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shoulder_cone_and_wgpu_depth() {
        let m = projections(Vec3::ZERO, Vec3::NEG_Z * 2.0, true, &[])[0]
            .unwrap()
            .matrix;
        let shoulder = Vec3::X * 0.24;
        assert!(m.project_point3(shoulder - Vec3::Z * NEAR).length() < 1e-5);
        assert!(m
            .project_point3(shoulder - Vec3::Z * 30.0)
            .abs_diff_eq(Vec3::Z, 1e-5));
        let edge = shoulder - Vec3::Z + Vec3::X * 0.88_f32.acos().tan();
        assert!((m.project_point3(edge).x - 1.0).abs() < 1e-5);
        assert!(projections(Vec3::ZERO, Vec3::Y, true, &[])[0]
            .unwrap()
            .matrix
            .is_finite());
    }

    #[test]
    fn nearest_active_lamp_projects_down_to_its_radius() {
        let lamps = [
            [0., 1., 0., 0.5, 1., 1., 1., 0.],
            [0., 1., 0., 5., 0., 0., 0., 0.],
            [0., 1., 0., f32::NAN, 1., 1., 1., 0.],
            [2., 3., 0., 6., 1., 1., 1., 0.],
            [1., 2., 0., 4., 1., 1., 1., 0.],
        ];
        assert_eq!(
            projections(Vec3::ZERO, Vec3::ZERO, true, &lamps[..3]),
            [None; 2]
        );
        let [torch, lamp] = projections(Vec3::ZERO, Vec3::Z, false, &lamps);
        assert!(torch.is_none());
        assert_eq!(lamp.unwrap().index, 4);
        assert!(lamp
            .unwrap()
            .matrix
            .project_point3(Vec3::new(1., -2., 0.))
            .abs_diff_eq(Vec3::Z, 1e-5));
    }
}
