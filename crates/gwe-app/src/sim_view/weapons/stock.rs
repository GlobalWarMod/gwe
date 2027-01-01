use glam::{Mat4, Quat, Vec3};
use gwe_anim::Skeleton;
use gwe_render::{SkinnedMesh, WorldTexture};

const REAR_SLICE: f32 = 0.015;
const MAX_SHIFT: f32 = 0.16;

#[derive(Clone, Copy)]
pub(super) struct StockContact(Vec3);

impl StockContact {
    pub(super) fn from_weapon(
        section: &str,
        parts: &[(SkinnedMesh, WorldTexture)],
    ) -> Option<Self> {
        if !matches!(section, "wpn_ak74_isg" | "wpn_svd_m1") {
            return None;
        }
        let positions = parts
            .iter()
            .flat_map(|(mesh, _)| &mesh.vertices)
            .map(|vertex| Vec3::from_array(vertex.position));
        Self::from_positions(positions)
    }

    fn from_positions(positions: impl Iterator<Item = Vec3> + Clone) -> Option<Self> {
        // The X-Ray world grip points forward along +Z. Measure the butt
        // face in the same model coordinates as the rendered vertices.
        let rear = positions
            .clone()
            .filter(|position| position.is_finite())
            .map(|position| position.z)
            .reduce(f32::min)?;
        let (min, max) = positions
            .filter(|position| position.is_finite() && position.z <= rear + REAR_SLICE)
            .fold(
                (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
                |(min, max), position| (min.min(position), max.max(position)),
            );
        let center = min.lerp(max, 0.5);
        Some(Self(Vec3::new(center.x, center.y, rear)))
    }
}

struct Arm {
    joints: [usize; 3],
    hand_bones: Vec<usize>,
}

impl Arm {
    fn new(skeleton: &Skeleton, names: [&str; 3]) -> Option<Self> {
        let [upper, lower, hand] = names.map(|name| skeleton.find_bone(name));
        let [upper, lower, hand] = [upper?, lower?, hand?];
        if skeleton.parent(lower) != Some(upper) || skeleton.parent(hand) != Some(lower) {
            return None;
        }
        let hand_bones = (0..skeleton.bone_count())
            .filter(|&bone| {
                std::iter::successors(Some(bone), |&parent| skeleton.parent(parent))
                    .any(|descendant| descendant == hand)
            })
            .collect();
        Some(Self {
            joints: [upper, lower, hand],
            hand_bones,
        })
    }

    fn positions(&self, skeleton: &Skeleton, skin: &[Mat4]) -> [Vec3; 3] {
        self.joints.map(|index| {
            (skin[index] * skeleton.bind_global(index))
                .w_axis
                .truncate()
        })
    }

    fn apply(&self, skin: &mut [Mat4], correction: [Mat4; 2], translate: Mat4) {
        let [upper, lower, _] = self.joints;
        skin[upper] = correction[0] * skin[upper];
        skin[lower] = correction[1] * skin[lower];
        for &bone in &self.hand_bones {
            skin[bone] = translate * skin[bone];
        }
    }
}

pub(super) struct StockArms {
    right: Arm,
    left: Arm,
}

impl StockArms {
    pub(super) fn new(skeleton: &Skeleton) -> Option<Self> {
        Some(Self {
            right: Arm::new(
                skeleton,
                ["bip01_r_upperarm", "bip01_r_forearm", "bip01_r_hand"],
            )?,
            left: Arm::new(
                skeleton,
                ["bip01_l_upperarm", "bip01_l_forearm", "bip01_l_hand"],
            )?,
        })
    }

    /// Apply to a private per-instance palette after other pose corrections.
    pub(super) fn apply(
        &self,
        contact: StockContact,
        skeleton: &Skeleton,
        skin: &mut [Mat4],
        weapon: Mat4,
    ) -> Mat4 {
        if skin.len() < skeleton.bone_count() || !weapon.is_finite() {
            return weapon;
        }
        let right = self.right.positions(skeleton, skin);
        let left = self.left.positions(skeleton, skin);
        let Some(across) = (right[0] - left[0]).try_normalize() else {
            return weapon;
        };
        let Some(front) = across.cross(Vec3::Y).try_normalize() else {
            return weapon;
        };
        let up = front.cross(across);
        // Approximate the shoulder pocket from the animated shoulder joints.
        let pocket = right[0] - 0.065 * across + 0.065 * front - 0.03 * up;
        let error = pocket - weapon.transform_point3(contact.0);
        let distance = error.length();
        if !(0.001..0.32).contains(&distance) {
            return weapon;
        }
        // Fade out on poses where the rifle is away from the shoulder.
        let fade = ((0.32 - distance) / 0.12).clamp(0.0, 1.0);
        let shift = error * (fade * MAX_SHIFT.min(distance) / distance);
        for weight in [1.0, 0.5, 0.25] {
            let shift = weight * shift;
            if let (Some(right_fix), Some(left_fix)) =
                (arm_correction(right, shift), arm_correction(left, shift))
            {
                let translate = Mat4::from_translation(shift);
                self.right.apply(skin, right_fix, translate);
                self.left.apply(skin, left_fix, translate);
                return translate * weapon;
            }
        }
        weapon
    }
}

fn arm_correction([shoulder, elbow, wrist]: [Vec3; 3], shift: Vec3) -> Option<[Mat4; 2]> {
    let a = elbow - shoulder;
    let b = wrist - elbow;
    let l1 = a.length();
    let l2 = b.length();
    let target = wrist + shift;
    let reach = target - shoulder;
    let distance = reach.length();
    // Reduce the common shift if either wrist is outside its reach interval.
    if l1.min(l2) < 0.001 || !((l1 - l2).abs() + 0.001..l1 + l2 - 0.001).contains(&distance) {
        return None;
    }
    let direction = reach / distance;
    let along = (l1 * l1 - l2 * l2 + distance * distance) / (2.0 * distance);
    let bend = (a - direction * direction.dot(a)).try_normalize()?;
    let new_upper = along * direction + (l1 * l1 - along * along).max(0.0).sqrt() * bend;
    let new_elbow = shoulder + new_upper;
    let upper = Quat::from_rotation_arc(a / l1, new_upper / l1);
    let lower = Quat::from_rotation_arc((upper * b) / l2, (target - new_elbow) / l2) * upper;
    let around = |rotation: Quat, old: Vec3, new: Vec3| {
        Mat4::from_rotation_translation(rotation, new - rotation * old)
    };
    Some([
        around(upper, shoulder, shoulder),
        around(lower, elbow, new_elbow),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn butt_location_uses_the_rear_face_of_each_mesh() {
        let ak = [
            Vec3::new(-0.02, -0.07, -0.28),
            Vec3::new(0.02, 0.03, -0.272),
            Vec3::new(0.09, 0.2, 0.55),
        ];
        let svd = [
            Vec3::new(-0.015, -0.04, -0.211),
            Vec3::new(0.015, 0.04, -0.209),
            Vec3::new(0.05, 0.3, 0.77),
        ];
        let ak = StockContact::from_positions(ak.into_iter()).unwrap().0;
        let svd = StockContact::from_positions(svd.into_iter()).unwrap().0;
        assert!(ak.abs_diff_eq(Vec3::new(0.0, -0.02, -0.28), 1e-6));
        assert!(svd.abs_diff_eq(Vec3::new(0.0, 0.0, -0.211), 1e-6));
        assert!(StockContact::from_positions([Vec3::NAN].into_iter()).is_none());
    }

    #[test]
    fn correction_preserves_arm_lengths_and_reaches_the_translated_grip() {
        let shoulder = Vec3::new(0.2, 1.5, 0.0);
        let elbow = shoulder + Vec3::new(0.1, -0.2, 0.16);
        let wrist = elbow + Vec3::new(-0.13, 0.1, 0.12);
        let shift = Vec3::new(0.05, 0.02, -0.07);
        let [upper, lower] = arm_correction([shoulder, elbow, wrist], shift).unwrap();
        assert!(upper.transform_point3(shoulder).abs_diff_eq(shoulder, 1e-6));
        assert!(upper
            .transform_point3(elbow)
            .abs_diff_eq(lower.transform_point3(elbow), 1e-6));
        assert!(lower
            .transform_point3(wrist)
            .abs_diff_eq(wrist + shift, 1e-6));
        assert!(arm_correction([shoulder, elbow, wrist], Vec3::Z).is_none());
    }
}
