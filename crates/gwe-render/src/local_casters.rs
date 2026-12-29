use glam::Vec3;

const LIMIT: usize = 12;
const RADIUS: f32 = 0.26;

pub(super) fn update(out: &mut Vec<[f32; 4]>, eye: Vec3, feet: impl Iterator<Item = Vec3>) {
    // Sort on the stack and reuse the renderer staging allocation.
    let mut nearest = [(0.0_f32, Vec3::ZERO); LIMIT];
    let mut len = 0;
    for p in feet {
        let d = eye - p;
        let dist = d.length_squared();
        if !dist.is_finite() || dist > 20.0 * 20.0 {
            continue;
        }
        // Without actor IDs, exclude bodies enclosing the camera.
        if (0.0..=2.0).contains(&d.y) && d.x * d.x + d.z * d.z <= RADIUS * RADIUS {
            continue;
        }
        let index = nearest[..len].partition_point(|&(other, q)| {
            other
                .total_cmp(&dist)
                .then_with(|| q.x.total_cmp(&p.x))
                .then_with(|| q.y.total_cmp(&p.y))
                .then_with(|| q.z.total_cmp(&p.z))
                .is_le()
        });
        if index < LIMIT {
            len = (len + 1).min(LIMIT);
            nearest[index..len].rotate_right(1);
            nearest[index] = (dist, p);
        }
    }
    out.clear();
    out.extend(
        nearest[..len]
            .iter()
            .map(|&(_, p)| p.extend(RADIUS).to_array()),
    );
}

pub(super) fn source(
    feet: [f32; 4],
    lamps: &[[f32; 8]],
    blockers: Option<&super::lamp_blockers::Blockers>,
) -> [f32; 4] {
    let center = Vec3::from_slice(&feet) + Vec3::Y;
    let mut best = [0.; 4];
    for (i, lamp) in lamps.iter().enumerate() {
        let d2 = center.distance_squared(Vec3::from_slice(lamp));
        if d2 >= lamp[3] * lamp[3] {
            continue;
        }
        let fade = 1. - d2 / (lamp[3] * lamp[3]);
        let power =
            fade * fade * Vec3::from_slice(&lamp[4..]).dot(Vec3::new(0.2126, 0.7152, 0.0722));
        if power > best[3] && !blockers.is_some_and(|b| b.blocked(i, center)) {
            best = [lamp[0], lamp[1], lamp[2], power];
        }
    }
    best
}

#[cfg(test)]
fn select(eye: Vec3, feet: impl Iterator<Item = Vec3>) -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    update(&mut out, eye, feet);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_self_and_distant_bodies() {
        let feet = [
            Vec3::NAN,
            Vec3::splat(f32::INFINITY),
            Vec3::ZERO,
            -Vec3::Y * 1.7,
            Vec3::X * 20.01,
            Vec3::X * 20.0,
        ];
        assert_eq!(select(Vec3::ZERO, feet.into_iter()), [[20., 0., 0., 0.26]]);
        assert!(select(Vec3::NAN, feet.into_iter()).is_empty());
    }

    #[test]
    fn nearest_twelve_break_cutoff_ties_by_position() {
        let feet = (1..=16)
            .map(|x| Vec3::X * x as f32)
            .chain([-Vec3::X * 12.0]);
        let result = select(Vec3::ZERO, feet.clone());
        assert_eq!(result, select(Vec3::ZERO, feet.rev()));
        assert_eq!(result.len(), 12);
        assert_eq!(result[0][0], 1.0);
        assert_eq!(result[11][0], -12.0);
    }
}
