//! Analytic two-bone IK (a hip → knee → end chain).
//!
//! The solve works on a [`LocalPose`] of a [`Skeleton`]: the chain lengths are
//! taken from the translations of the `lower` and `end` bones (the pose's
//! local offsets), the target and the pole are given in **model space** (the
//! same space as [`compute_global_matrices`]), and the solved local rotations
//! of `upper` and `lower` are written back into the pose. The `end` bone's
//! local rotation is left untouched.

use glam::{Mat4, Quat, Vec3};

use crate::pose::{compute_global_matrices, LocalPose};
use crate::skeleton::Skeleton;

/// Solve the two-bone IK of the chain `upper` → `lower` → `end` towards
/// `target` (model space), bending towards the `pole` point (model space).
///
/// `weight` blends between the current pose (`0.0`) and the solved pose
/// (`1.0`). Returns `false` when the bones are not such a chain, the chain has
/// zero lengths or the target is degenerate; the pose is then unchanged.
///
/// Allocates one temporary `Mat4` buffer per call (one per IK chain per tick);
/// an integration that solves many limbs per frame should cache the buffer and
/// call the `_with` variant.
#[allow(clippy::too_many_arguments)]
pub fn solve_two_bone_ik(
    skeleton: &Skeleton,
    pose: &mut LocalPose,
    upper: usize,
    lower: usize,
    end: usize,
    target: Vec3,
    pole: Vec3,
    weight: f32,
) -> bool {
    let mut globals = vec![Mat4::IDENTITY; skeleton.bone_count()];
    solve_two_bone_ik_with(
        skeleton, pose, upper, lower, end, target, pole, weight, &mut globals,
    )
}

/// [`solve_two_bone_ik`] with a caller provided global-matrix scratch buffer.
#[allow(clippy::too_many_arguments)]
pub fn solve_two_bone_ik_with(
    skeleton: &Skeleton,
    pose: &mut LocalPose,
    upper: usize,
    lower: usize,
    end: usize,
    target: Vec3,
    pole: Vec3,
    weight: f32,
    globals: &mut [Mat4],
) -> bool {
    let n = skeleton.bone_count();
    if upper >= n || lower >= n || end >= n || pose.bones.len() != n || globals.len() < n {
        return false;
    }
    if skeleton.parent(lower) != Some(upper) || skeleton.parent(end) != Some(lower) {
        return false;
    }
    if upper == lower || lower == end || upper == end {
        return false;
    }
    compute_global_matrices(skeleton, pose, globals);
    let parent_global = skeleton
        .parent(upper)
        .map_or(Mat4::IDENTITY, |p| globals[p]);
    let parent_inv = parent_global.inverse();

    let upper_tr = pose.bones[upper];
    let lower_tr = pose.bones[lower];
    let end_tr = pose.bones[end];

    // Chain segment lengths and their local directions.
    let l1 = lower_tr.translation.length();
    let l2 = end_tr.translation.length();
    if l1 < 1e-5 || l2 < 1e-5 {
        return false;
    }
    let a_local = lower_tr.translation / l1;
    let b_local = end_tr.translation / l2;

    // Everything below is in the parent space of `upper`: the local transform
    // of `upper` maps its own frame into that space.
    let origin = upper_tr.translation;
    let target_p = parent_inv.transform_point3(target);
    let pole_p = parent_inv.transform_point3(pole);
    let to_target = target_p - origin;
    let raw_dist = to_target.length();
    if raw_dist < 1e-5 {
        return false;
    }
    let dir = to_target / raw_dist;
    // Keep the triangle solvable.
    let dist = raw_dist.clamp((l1 - l2).abs() + 1e-4, l1 + l2 - 1e-4);

    // Bend plane: component of the pole direction perpendicular to `dir`.
    let to_pole = pole_p - origin;
    let mut bend = to_pole - dir * to_pole.dot(dir);
    if bend.length_squared() < 1e-8 {
        bend = dir.cross(Vec3::Y);
        if bend.length_squared() < 1e-8 {
            bend = dir.cross(Vec3::X);
        }
    }
    let bend = bend.normalize();

    // Law of cosines: angle between `dir` and the upper segment.
    let cos_a = ((l1 * l1 + dist * dist - l2 * l2) / (2.0 * l1 * dist)).clamp(-1.0, 1.0);
    let sin_a = (1.0 - cos_a * cos_a).max(0.0).sqrt();
    let knee_dir = (dir * cos_a + bend * sin_a).normalize();

    // `upper` local rotation maps `a_local` onto `knee_dir`.
    let r_upper = Quat::from_rotation_arc(a_local, knee_dir);
    let knee = origin + knee_dir * l1;
    let end_target = origin + dir * dist;
    let end_dir = end_target - knee;
    let end_dir = if end_dir.length_squared() > 1e-10 {
        end_dir.normalize()
    } else {
        knee_dir
    };
    // `lower` local rotation maps `b_local` onto the end direction in the
    // upper's frame.
    let end_dir_upper = r_upper.inverse() * end_dir;
    let r_lower = Quat::from_rotation_arc(b_local, end_dir_upper.normalize());

    let w = weight.clamp(0.0, 1.0);
    pose.bones[upper].rotation = if w >= 1.0 {
        r_upper
    } else {
        upper_tr.rotation.slerp(r_upper, w)
    };
    pose.bones[lower].rotation = if w >= 1.0 {
        r_lower
    } else {
        lower_tr.rotation.slerp(r_lower, w)
    };
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pose::compute_global_matrices;

    fn chain_skeleton() -> Skeleton {
        // root -> upper (0, 1, 0) -> lower (0, 0.5, 0) -> end (0, 0.5, 0)
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("upper", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("lower", "upper", [0.0; 3], [0.0, 0.5, 0.0]),
            ("end", "lower", [0.0; 3], [0.0, 0.5, 0.0]),
        ]);
        Skeleton::from_ogf(&ogf).expect("skeleton")
    }

    #[test]
    fn reaches_target_within_arm_reach() {
        let skel = chain_skeleton();
        let mut pose = LocalPose::bind(&skel);
        // Target 0.6 to the +X side and 0.4 lower than the chain root:
        // upper origin is (0, 1, 0); reach = 0.5 + 0.5 = 1.
        let target = Vec3::new(0.6, 0.6, 0.0);
        let pole = Vec3::new(1.0, 1.0, 0.0);
        let ok = solve_two_bone_ik(&skel, &mut pose, 1, 2, 3, target, pole, 1.0);
        assert!(ok);
        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_global_matrices(&skel, &pose, &mut globals);
        let end_pos = globals[3].transform_point3(Vec3::ZERO);
        assert!(
            (end_pos - target).length() < 1e-4,
            "end at {end_pos:?}, target {target:?}"
        );
        // The knee stays on the pole side (+X).
        let knee = globals[2].transform_point3(Vec3::ZERO);
        assert!(knee.x > 0.0, "knee bends away from the pole: {knee:?}");
        // Segment lengths are preserved.
        let upper_pos = globals[1].transform_point3(Vec3::ZERO);
        assert!(((knee - upper_pos).length() - 0.5).abs() < 1e-4);
        assert!(((end_pos - knee).length() - 0.5).abs() < 1e-4);
    }

    #[test]
    fn out_of_reach_extends_and_zero_weight_keeps_pose() {
        let skel = chain_skeleton();
        let mut pose = LocalPose::bind(&skel);
        let bind = pose.clone();
        assert!(!solve_two_bone_ik(
            &skel,
            &mut pose,
            1,
            2,
            3,
            Vec3::new(0.6, 0.6, 0.0),
            Vec3::new(1.0, 1.0, 0.0),
            0.0
        ) == false);
        assert_eq!(pose, bind, "weight 0 keeps the pose");
        // A far target: the chain straightens towards it.
        let target = Vec3::new(5.0, 1.0, 0.0);
        assert!(solve_two_bone_ik(
            &skel,
            &mut pose,
            1,
            2,
            3,
            target,
            Vec3::new(0.0, 1.0, 1.0),
            1.0
        ));
        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_global_matrices(&skel, &pose, &mut globals);
        let end_pos = globals[3].transform_point3(Vec3::ZERO);
        assert!((end_pos - Vec3::new(1.0, 1.0, 0.0)).length() < 1e-3, "end at {end_pos:?}");
        // Invalid chain: the call is rejected and the pose is unchanged.
        let before = pose.clone();
        assert!(!solve_two_bone_ik(
            &skel,
            &mut pose,
            2,
            1,
            3,
            target,
            Vec3::ZERO,
            1.0
        ));
        assert_eq!(pose, before);
    }
}
