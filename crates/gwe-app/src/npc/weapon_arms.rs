use glam::{Mat4, Quat, Vec3};
use gwe_anim::Skeleton;

pub(crate) struct Arm {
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

    pub(crate) fn positions(&self, skeleton: &Skeleton, skin: &[Mat4]) -> [Vec3; 3] {
        self.joints.map(|index| {
            (skin[index] * skeleton.bind_global(index))
                .w_axis
                .truncate()
        })
    }

    pub(crate) fn apply(&self, skin: &mut [Mat4], correction: [Mat4; 2], translate: Mat4) {
        let [upper, lower, _] = self.joints;
        skin[upper] = correction[0] * skin[upper];
        skin[lower] = correction[1] * skin[lower];
        for &bone in &self.hand_bones {
            skin[bone] = translate * skin[bone];
        }
    }
}

pub(crate) struct WeaponArms {
    pub(crate) right: Arm,
    pub(crate) left: Arm,
    head: Option<usize>,
}

impl WeaponArms {
    pub(crate) fn new(skeleton: &Skeleton) -> Option<Self> {
        Some(Self {
            head: skeleton.find_bone("bip01_head"),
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

    /// Clear the head during weapon manipulation and authored cover poses.
    /// The wrists stay rigid and the elbow is solved at the original limb lengths.
    pub(crate) fn clear_head(&self, skeleton: &Skeleton, skin: &mut [Mat4]) -> f32 {
        let Some(head) = self.head else { return 0.0 };
        let head = (skin[head] * skeleton.bind_global(head)).w_axis.truncate();
        let right = self.right.positions(skeleton, skin);
        let left = self.left.positions(skeleton, skin);
        let Some(across) = (right[0] - left[0]).try_normalize() else {
            return 0.0;
        };
        let Some(front) = across.cross(Vec3::Y).try_normalize() else {
            return 0.0;
        };
        let mut clearance: f32 = 0.0;
        for (arm, joints) in [(&self.right, right), (&self.left, left)] {
            if let Some(shift) = wrist_clearance(head, front, joints) {
                if let Some(correction) = arm_correction(joints, shift) {
                    arm.apply(skin, correction, Mat4::from_translation(shift));
                    clearance = clearance.max(-shift.y);
                }
            }
        }
        clearance
    }

    pub(crate) fn level_raised_reload(
        &self,
        skeleton: &Skeleton,
        skin: &mut [Mat4],
        weapon: Mat4,
        clearance: f32,
    ) -> Mat4 {
        if clearance <= 0.0 {
            return weapon;
        }
        let forward = weapon.z_axis.truncate().normalize_or_zero();
        let pitch = forward.y.clamp(-1.0, 1.0).asin();
        let angle = (pitch - 0.45).clamp(0.0, clearance * 2.5);
        let Some(axis) = Vec3::Y.cross(forward).try_normalize() else {
            return weapon;
        };
        let rotation = Quat::from_axis_angle(axis, angle);
        let wrist = self.right.positions(skeleton, skin)[2];
        let turn = Mat4::from_rotation_translation(rotation, wrist - rotation * wrist);
        for &bone in &self.right.hand_bones {
            skin[bone] = turn * skin[bone];
        }
        turn * weapon
    }
}

fn wrist_clearance(head: Vec3, front: Vec3, [shoulder, elbow, wrist]: [Vec3; 3]) -> Option<Vec3> {
    // At shoulder height a fully extended weapon can pass above a lowered
    // head. Tighten the limit near the face and allow a higher distant aim.
    let forward = (wrist - head).dot(front);
    let separation = ((forward - 0.19) / 0.24).clamp(0.0, 1.0);
    let limit = head.y.min(shoulder.y + 0.11) - 0.10 + separation * 0.13;
    let excess = (wrist.y - limit).max(0.0);
    if !excess.is_finite() || excess < 0.001 {
        return None;
    }
    let target = wrist - Vec3::Y * excess + front * ((0.23 - forward).clamp(0.0, excess * 0.75));
    // Project into the arm's reach before solving. This is important if the
    // authored pose had a nearly straight arm behind the head.
    let upper = shoulder.distance(elbow);
    let lower = elbow.distance(wrist);
    let reach = target - shoulder;
    let direction = reach.try_normalize()?;
    let min = (upper - lower).abs() + 0.003;
    let max = upper + lower - 0.003;
    (min < max).then(|| shoulder + direction * reach.length().clamp(min, max) - wrist)
}

pub(crate) fn arm_correction(
    [shoulder, elbow, wrist]: [Vec3; 3],
    shift: Vec3,
) -> Option<[Mat4; 2]> {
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
    use gwe_anim::{sample_skinning_actor, ActorAnim, AnimationClip, PoseScratch};
    use gwe_assets::AssetRoot;
    use gwe_assets_xray::{ogf::OgfFile, OmfFile};

    #[test]
    fn raised_wrists_move_to_the_chest_inside_the_arm_reach() {
        let head = Vec3::new(0.0, 1.65, 0.02);
        let shoulder = Vec3::new(0.18, 1.45, 0.0);
        let elbow = Vec3::new(0.32, 1.61, 0.11);
        let overhead = Vec3::new(0.17, 1.80, 0.10);
        let joints = [shoulder, elbow, overhead];
        let shift = wrist_clearance(head, Vec3::Z, joints).unwrap();
        let target = overhead + shift;
        assert!(target.y <= shoulder.y + 0.02);
        assert!(target.z > overhead.z);
        let [upper, lower] = arm_correction(joints, shift).unwrap();
        assert!(upper
            .transform_point3(elbow)
            .abs_diff_eq(lower.transform_point3(elbow), 1e-5));
        assert!(lower.transform_point3(overhead).abs_diff_eq(target, 1e-5));
        assert!(wrist_clearance(head, Vec3::Z, [shoulder, elbow, target]).is_none());
    }

    #[test]
    #[ignore = "requires installed NPC motion assets"]
    fn rifle_reload_and_low_cover_clear_the_head_on_real_clips() {
        let root = AssetRoot::open(std::env::var("GWE_TEST_ROOT").unwrap()).unwrap();
        let data = root.read(super::super::HERO_OGF).unwrap();
        let ogf = OgfFile::parse(&data).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let arms = WeaponArms::new(&skeleton).unwrap();
        let mut scratch = PoseScratch::new();
        let mut palette = Vec::new();
        for (bank, name, phases) in [
            (
                "stalker_animation",
                "norm_torso_2_reload_0",
                [0.09, 0.13, 0.16, 0.19],
            ),
            (
                "stalker_smart_cover_animation",
                "loophole_8_attack_idle_0",
                [0.45, 0.50, 0.55, 0.60],
            ),
        ] {
            let data = root.read(&format!("meshes/actors/{bank}.omf")).unwrap();
            let bank = OmfFile::parse(&data).unwrap();
            let params = bank.smparams.as_ref().unwrap();
            let mut mapped = skeleton.clone();
            assert_eq!(mapped.apply_smparams(params), skeleton.bone_count());
            let motions = bank.motions.unwrap();
            let motion = motions.motions.iter().find(|m| m.name == name).unwrap();
            let clip = AnimationClip::from_motion_chunk_with_params(motion, Some(params), &mapped)
                .unwrap();
            let mut most_clearance = 0.0_f32;
            for phase in phases {
                sample_skinning_actor(
                    &ActorAnim {
                        skeleton: &skeleton,
                        clip: &clip,
                        time: phase * clip.duration / clip.speed,
                        fade_clip: None,
                        fade_time: 0.0,
                        fade: 0.0,
                    },
                    &mut scratch,
                    &mut palette,
                );
                let before = palette.clone();
                let clearance = arms.clear_head(&skeleton, &mut palette);
                most_clearance = most_clearance.max(clearance);
                let head = arms.head.unwrap();
                assert_eq!(palette[head], before[head]);
                for arm in [&arms.left, &arms.right] {
                    let original = arm.positions(&skeleton, &before);
                    let corrected = arm.positions(&skeleton, &palette);
                    assert!(
                        original[0].abs_diff_eq(corrected[0], 1e-5),
                        "{name} phase {phase}"
                    );
                    for index in 0..2 {
                        let length = |pose: [Vec3; 3]| pose[index].distance(pose[index + 1]);
                        assert!(
                            (length(original) - length(corrected)).abs() < 1e-5,
                            "{name} phase {phase}"
                        );
                    }
                }
            }
            // The unblended reload is already safe. It was the hit overlay
            // that displaced both hands in the live test.
            if name == "norm_torso_2_reload_0" {
                assert!(most_clearance <= 0.02, "unnecessary reload displacement {most_clearance}");
            } else {
                assert!(most_clearance > 0.02, "{name} should need head clearance");
            }
        }
    }
}
