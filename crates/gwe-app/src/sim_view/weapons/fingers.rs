use glam::Mat4;
use gwe_anim::{quat_from_key, Skeleton};

// First-frame local rotation keys from actors/stalker_animation.omf.
// The dominant hand is shared by norm_torso_1_aim_0 and norm_torso_2_aim_0.
// A rifle uses the support hand from norm_torso_2_aim_0. The pistol keeps the
// live animation's free hand.
fn grip_key(name: &str, pistol: bool) -> Option<[i16; 4]> {
    if let Some(joint) = name.strip_prefix("bip01_r_finger") {
        return match joint {
            "0" => Some([-27081, 3144, -7153, 16708]),
            "01" => Some([0, 4696, 0, 32428]),
            "02" => Some([0, 423, 0, 32764]),
            // Preserve the pivot of finger11, which defines the pistol's axis
            // together with finger1. The middle and tip joints can still curl.
            "11" | "12" => Some([0, 20952, 0, 25193]),
            "2" => Some([719, 21442, 3603, 24503]),
            "21" => Some([0, 20391, 0, 25648]),
            "22" => Some([0, 19325, 0, 26461]),
            _ => None,
        };
    }

    if pistol {
        return None;
    }
    match name.strip_prefix("bip01_l_finger")? {
        "0" => Some([26809, 2545, 8116, 16810]),
        "01" => Some([0, 1988, 0, 32706]),
        "02" => Some([0, -2297, 0, 32686]),
        "1" => Some([-5623, 4329, -2481, 31892]),
        "11" | "12" => Some([0, 11792, 0, 30571]),
        "2" => Some([-7263, 14011, -8538, 27417]),
        "21" => Some([0, 13829, 0, 29705]),
        "22" => Some([0, 12603, 0, 30246]),
        _ => None,
    }
}

/// Restore the authored curl in the final live NPC skin palette. Keep the
/// animated joint offsets and inherit the final arm pose, including any IK.
pub(super) fn apply(skeleton: &Skeleton, pose: &mut [Mat4], original: &[Mat4], pistol: bool) {
    let Some(pose) = pose.get_mut(..skeleton.bone_count()) else {
        return;
    };
    debug_assert!(original.len() >= pose.len());
    for &index in skeleton.topo_order() {
        let Some(parent) = skeleton.parent(index) else {
            continue;
        };
        let key = grip_key(skeleton.bone_name(index), pistol);
        if key.is_none() && pose[parent] == original[parent] {
            continue;
        }

        // Skinning matrices are animated global transforms times inverse bind.
        // Recover the original local transform, then rebuild under the updated
        // parent so the curled joints carry their descendants with them.
        let bind = skeleton.bind_global(index);
        let parent_bind = skeleton.bind_global(parent);
        let old_parent = original[parent] * parent_bind;
        let mut local = old_parent.inverse() * original[index] * bind;
        if let Some(key) = key {
            let (scale, _, translation) = local.to_scale_rotation_translation();
            let rotation = quat_from_key(key.map(|value| f32::from(value) / 32767.0));
            local = Mat4::from_scale_rotation_translation(scale, rotation, translation);
        }
        pose[index] = pose[parent] * parent_bind * local * skeleton.inv_bind(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec3;
    use gwe_assets_xray::ogf::{OgfBone, OgfBoneIk, OgfFile};

    const RIGHT_HAND: usize = 0;
    const RIGHT_INDEX: usize = 1;
    const RIGHT_INDEX_MIDDLE: usize = 2;
    const RIGHT_INDEX_TIP: usize = 3;
    const RIGHT_INDEX_END: usize = 4;
    const LEFT_HAND: usize = 5;
    const LEFT_INDEX: usize = 6;
    const LEFT_INDEX_MIDDLE: usize = 7;

    fn skeleton() -> Skeleton {
        let joints = [
            ("bip01_r_hand", "", [0.2, 0.0, 0.0]),
            ("bip01_r_finger1", "bip01_r_hand", [0.1, 0.03, 0.0]),
            ("bip01_r_finger11", "bip01_r_finger1", [0.037, 0.0, 0.0]),
            ("bip01_r_finger12", "bip01_r_finger11", [0.022, 0.0, 0.0]),
            ("right_index_end", "bip01_r_finger12", [0.018, 0.0, 0.0]),
            ("bip01_l_hand", "", [-0.2, 0.0, 0.0]),
            ("bip01_l_finger1", "bip01_l_hand", [0.1, -0.03, 0.0]),
            ("bip01_l_finger11", "bip01_l_finger1", [0.037, 0.0, 0.0]),
        ];
        let ogf = OgfFile {
            bones: joints
                .iter()
                .map(|&(name, parent, _)| OgfBone {
                    name: name.into(),
                    parent: parent.into(),
                    ..Default::default()
                })
                .collect(),
            ikdata: joints
                .iter()
                .map(|&(_, _, rest_translate)| OgfBoneIk {
                    rest_translate,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        Skeleton::from_ogf(&ogf).unwrap()
    }

    fn joint(skeleton: &Skeleton, pose: &[Mat4], index: usize) -> Mat4 {
        pose[index] * skeleton.bind_global(index)
    }

    #[test]
    fn pistol_curls_right_index_without_moving_weapon_anchors_or_left_hand() {
        let skeleton = skeleton();
        let hand = Mat4::from_translation(Vec3::new(1.0, 0.5, 0.25)) * Mat4::from_rotation_x(0.7);
        let mut pose = vec![hand; skeleton.bone_count()];
        let original = pose.clone();
        let weapon = Mat4::from_translation(Vec3::new(0.0, 1.0, 2.0));
        pose.push(weapon);
        apply(&skeleton, &mut pose, &original, true);

        assert_eq!(pose[RIGHT_HAND], hand);
        assert_eq!(pose[RIGHT_INDEX], hand);
        let original_pivot = joint(&skeleton, &original, RIGHT_INDEX_MIDDLE).w_axis;
        let pivot = joint(&skeleton, &pose, RIGHT_INDEX_MIDDLE).w_axis;
        assert!(pivot.abs_diff_eq(original_pivot, 1e-5));
        assert_ne!(pose[RIGHT_INDEX_TIP], original[RIGHT_INDEX_TIP]);

        let tip = joint(&skeleton, &pose, RIGHT_INDEX_TIP);
        let expected_end = tip.transform_point3(Vec3::new(0.018, 0.0, 0.0));
        let end = joint(&skeleton, &pose, RIGHT_INDEX_END).w_axis.truncate();
        assert!(end.abs_diff_eq(expected_end, 1e-5));
        assert_eq!(&pose[LEFT_HAND..=LEFT_INDEX_MIDDLE], &original[LEFT_HAND..]);
        assert_eq!(pose[skeleton.bone_count()], weapon);
    }

    #[test]
    fn rifle_curls_support_fingers_at_their_animated_offsets() {
        let skeleton = skeleton();
        let mut pose = vec![Mat4::IDENTITY; skeleton.bone_count()];
        let palm = Mat4::from_rotation_z(0.4) * Mat4::from_translation(Vec3::Y);
        pose[LEFT_HAND..].fill(palm);
        let offset = Vec3::new(0.005, -0.002, 0.003);
        let animated_index = palm * Mat4::from_translation(offset);
        pose[LEFT_INDEX..].fill(animated_index);
        let index_pivot = joint(&skeleton, &pose, LEFT_INDEX).w_axis;

        let original = pose.clone();
        apply(&skeleton, &mut pose, &original, false);

        assert_eq!(pose[LEFT_HAND], palm);
        assert!(joint(&skeleton, &pose, LEFT_INDEX)
            .w_axis
            .abs_diff_eq(index_pivot, 1e-5));
        let index = joint(&skeleton, &pose, LEFT_INDEX);
        let middle = joint(&skeleton, &pose, LEFT_INDEX_MIDDLE);
        let local = index.inverse() * middle;
        let expected = quat_from_key([0.0, 11792.0 / 32767.0, 0.0, 30571.0 / 32767.0]);
        assert!(local.abs_diff_eq(
            Mat4::from_rotation_translation(expected, Vec3::new(0.037, 0.0, 0.0)),
            1e-5,
        ));
    }
}
