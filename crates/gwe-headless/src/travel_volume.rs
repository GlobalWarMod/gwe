//! Shared local-space level changer predicates.
use glam::{Mat3, Vec3};
use gwe_alife::spawn::TriggerShape;
pub fn contains(shape: &TriggerShape, local: Vec3) -> bool {
    if !local.is_finite() {
        return false;
    }
    match shape {
        TriggerShape::Sphere(c, r) => {
            r.is_finite() && *r > 0. && local.distance(Vec3::from(*c)) <= *r
        }
        TriggerShape::Box(m) => {
            let basis = Mat3::from_cols(m[0].into(), m[1].into(), m[2].into());
            let det = basis.determinant();
            if !det.is_finite() || det.abs() < 1e-12 {
                return false;
            }
            let p = basis.inverse() * (local - Vec3::from(m[3]));
            p.is_finite() && p.abs().max_element() <= 0.5
        }
    }
}

pub fn crosses(shape: &TriggerShape, start: Vec3, end: Vec3) -> bool {
    match shape {
        TriggerShape::Sphere(c, r) => {
            let d = end - start;
            let t = ((Vec3::from(*c) - start).dot(d) / d.length_squared()).clamp(0., 1.);
            *r > 0. && r.is_finite() && (start + d * t).distance(Vec3::from(*c)) <= *r
        }
        TriggerShape::Box(m) => {
            let b = Mat3::from_cols(m[0].into(), m[1].into(), m[2].into());
            if !b.determinant().is_finite() || b.determinant().abs() < 1e-12 {
                return false;
            }
            let inv = b.inverse();
            let a = inv * (start - Vec3::from(m[3]));
            let d = inv * (end - start);
            if !a.is_finite() || !d.is_finite() {
                return false;
            }
            let (mut near, mut far) = (0f32, 1f32);
            for axis in 0..3 {
                if d[axis] == 0. {
                    if a[axis].abs() > 0.5 {
                        return false;
                    }
                    continue;
                }
                let l = (-0.5 - a[axis]) / d[axis];
                let h = (0.5 - a[axis]) / d[axis];
                near = near.max(l.min(h));
                far = far.min(l.max(h));
            }
            near <= far
        }
    }
}
