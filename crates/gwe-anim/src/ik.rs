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
///
/// Degenerate input is rejected (returns `false`, pose unchanged): non-finite
/// target/pole/weight or pose transforms, a chain with a near-zero or
/// non-finite segment, a target sitting on the chain origin, or intermediate
/// math that turns non-finite. The reach clamp uses a tolerance relative to
/// the shorter segment, so a short bone next to a long one cannot invert the
/// clamp bounds. Both bones are written only after every check passed; a
/// straight leg reuses the current knee offset as its bend direction before
/// falling back to a deterministic perpendicular.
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
    // Inputs must be finite before any math (a NaN weight or target would
    // otherwise leak into the pose).
    if !weight.is_finite() || !target.is_finite() || !pole.is_finite() {
        return false;
    }
    for i in [upper, lower, end] {
        let tr = &pose.bones[i];
        if !tr.rotation.is_finite() || !tr.translation.is_finite() {
            return false;
        }
    }
    let w = weight.clamp(0.0, 1.0);
    // Zero weight keeps the pose untouched and skips the hierarchy walk.
    if w == 0.0 {
        return true;
    }
    compute_global_matrices(skeleton, pose, globals);
    let parent_global = skeleton
        .parent(upper)
        .map_or(Mat4::IDENTITY, |p| globals[p]);
    let parent_inv = parent_global.inverse();
    if !parent_inv.is_finite() {
        return false;
    }

    let upper_tr = pose.bones[upper];
    let lower_tr = pose.bones[lower];
    let end_tr = pose.bones[end];

    // Chain segment lengths and their local directions.
    let l1 = lower_tr.translation.length();
    let l2 = end_tr.translation.length();
    if !l1.is_finite() || !l2.is_finite() {
        return false;
    }
    let min_len = l1.min(l2);
    if min_len < 1e-5 {
        return false;
    }
    let a_local = lower_tr.translation / l1;
    let b_local = end_tr.translation / l2;

    // Everything below is in the parent space of `upper`: the local transform
    // of `upper` maps its own frame into that space.
    let origin = upper_tr.translation;
    let target_p = parent_inv.transform_point3(target);
    let pole_p = parent_inv.transform_point3(pole);
    if !target_p.is_finite() || !pole_p.is_finite() {
        return false;
    }
    let to_target = target_p - origin;
    let raw_dist = to_target.length();
    if !raw_dist.is_finite() || raw_dist < 1e-5 {
        return false;
    }
    let dir = to_target / raw_dist;
    // Keep the triangle solvable; the tolerance follows the shorter segment so
    // a very short bone next to a long one never inverts the clamp bounds.
    let tol = (min_len * 1e-4).max(1e-8);
    let lower_bound = (l1 - l2).abs() + tol;
    let upper_bound = (l1 + l2) - tol;
    if !lower_bound.is_finite() || !upper_bound.is_finite() || lower_bound > upper_bound {
        return false;
    }
    let dist = raw_dist.clamp(lower_bound, upper_bound);

    // Bend plane: component of the pole direction perpendicular to `dir`.
    // When the pole is collinear with the target, keep the current knee offset
    // as the bend direction (the last reliable one of the pose) before using a
    // deterministic perpendicular.
    let to_pole = pole_p - origin;
    let mut bend = to_pole - dir * to_pole.dot(dir);
    if bend.length_squared() < 1e-8 {
        let knee_now = parent_inv.transform_point3(globals[lower].transform_point3(Vec3::ZERO));
        let knee_rel = knee_now - origin;
        bend = knee_rel - dir * knee_rel.dot(dir);
    }
    if bend.length_squared() < 1e-8 {
        bend = dir.cross(Vec3::Y);
        if bend.length_squared() < 1e-8 {
            bend = dir.cross(Vec3::X);
        }
    }
    let bend_len = bend.length();
    if !bend_len.is_finite() || bend_len < 1e-6 {
        return false;
    }
    let bend = bend / bend_len;

    // Law of cosines: angle between `dir` and the upper segment.
    let cos_a = ((l1 * l1 + dist * dist - l2 * l2) / (2.0 * l1 * dist)).clamp(-1.0, 1.0);
    let sin_a = (1.0 - cos_a * cos_a).max(0.0).sqrt();
    let knee_dir_raw = dir * cos_a + bend * sin_a;
    let knee_len = knee_dir_raw.length();
    if !cos_a.is_finite() || !knee_len.is_finite() || knee_len < 1e-6 {
        return false;
    }
    let knee_dir = knee_dir_raw / knee_len;

    // `upper` local rotation maps `a_local` onto `knee_dir`.
    let r_upper = Quat::from_rotation_arc(a_local, knee_dir);
    let knee = origin + knee_dir * l1;
    let end_target = origin + dir * dist;
    let end_dir_raw = end_target - knee;
    let end_dir = {
        let len = end_dir_raw.length();
        if !len.is_finite() {
            return false;
        }
        if len > 1e-5 {
            end_dir_raw / len
        } else {
            knee_dir
        }
    };
    // `lower` local rotation maps `b_local` onto the end direction in the
    // upper's frame.
    let end_dir_upper = r_upper.inverse() * end_dir;
    let end_len = end_dir_upper.length();
    if !r_upper.is_finite() || !end_len.is_finite() || end_len < 1e-6 {
        return false;
    }
    let r_lower = Quat::from_rotation_arc(b_local, end_dir_upper / end_len);
    if !r_lower.is_finite() {
        return false;
    }

    // Both bones are written only after every check succeeded.
    let new_upper = if w >= 1.0 {
        r_upper
    } else {
        upper_tr.rotation.slerp(r_upper, w)
    };
    let new_lower = if w >= 1.0 {
        r_lower
    } else {
        lower_tr.rotation.slerp(r_lower, w)
    };
    if !new_upper.is_finite() || !new_lower.is_finite() {
        return false;
    }
    pose.bones[upper].rotation = new_upper;
    pose.bones[lower].rotation = new_lower;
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

    #[test]
    fn degenerate_segment_lengths_do_not_panic_and_keep_pose() {
        // l1 = 5e-5, l2 = 1: the old absolute 1e-4 clamp margin produced
        // lower > upper and panicked inside `f32::clamp`.
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("upper", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("lower", "upper", [0.0; 3], [0.0, 5e-5, 0.0]),
            ("end", "lower", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        let skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let mut pose = LocalPose::bind(&skel);
        let target = Vec3::new(0.6, 0.6, 0.0);
        let pole = Vec3::new(1.0, 1.0, 0.0);
        let before = pose.clone();
        // Must not panic; either solves finitely or rejects with the pose kept.
        let ok = solve_two_bone_ik(&skel, &mut pose, 1, 2, 3, target, pole, 1.0);
        if ok {
            assert!(pose
                .bones
                .iter()
                .all(|b| b.rotation.is_finite() && b.translation.is_finite()));
        } else {
            assert_eq!(pose, before);
        }
        // A zero-length segment is rejected with the pose unchanged.
        let zero_ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("upper", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("lower", "upper", [0.0; 3], [0.0, 0.0, 0.0]),
            ("end", "lower", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        let zero = Skeleton::from_ogf(&zero_ogf).expect("skeleton");
        let mut zero_pose = LocalPose::bind(&zero);
        let zero_before = zero_pose.clone();
        assert!(!solve_two_bone_ik(
            &zero, &mut zero_pose, 1, 2, 3, target, pole, 1.0
        ));
        assert_eq!(zero_pose, zero_before);
    }

    #[test]
    fn non_finite_inputs_are_rejected_without_changing_the_pose() {
        let skel = chain_skeleton();
        let mut pose = LocalPose::bind(&skel);
        let before = pose.clone();
        let target = Vec3::new(0.6, 0.6, 0.0);
        let pole = Vec3::new(1.0, 1.0, 0.0);
        let bad = f32::NAN;
        let inf = f32::INFINITY;
        for (t, p, w) in [
            (Vec3::new(bad, 0.0, 0.0), pole, 1.0),
            (Vec3::new(inf, 0.0, 0.0), pole, 1.0),
            (target, Vec3::new(0.0, bad, 0.0), 1.0),
            (target, pole, bad),
            (target, pole, inf),
        ] {
            assert!(
                !solve_two_bone_ik(&skel, &mut pose, 1, 2, 3, t, p, w),
                "input ({t:?}, {p:?}, {w}) must be rejected"
            );
            assert_eq!(pose, before, "rejected solve must keep the pose");
        }
        // Non-finite pose transform is rejected before any math.
        let mut bad_pose = LocalPose::bind(&skel);
        bad_pose.bones[2].translation = Vec3::new(f32::NAN, 0.0, 0.0);
        let bad_before = bad_pose.clone();
        assert!(!solve_two_bone_ik(
            &skel,
            &mut bad_pose,
            1,
            2,
            3,
            target,
            pole,
            1.0
        ));
        assert_eq!(bad_pose.len(), bad_before.len());
        for (a, b) in bad_pose.bones.iter().zip(bad_before.bones.iter()) {
            assert_eq!(a.rotation.to_array().map(f32::to_bits), b.rotation.to_array().map(f32::to_bits));
            assert_eq!(a.translation.to_array().map(f32::to_bits), b.translation.to_array().map(f32::to_bits));
        }
    }

    #[test]
    fn straight_leg_and_collinear_pole_stay_finite() {
        let skel = chain_skeleton();
        let mut pose = LocalPose::bind(&skel);
        // `upper` is at (0, 1, 0), chain points +Y; straighten towards +Y with
        // a pole on the same line (degenerate bend plane).
        let target = Vec3::new(0.0, 5.0, 0.0);
        let pole = Vec3::new(0.0, 2.0, 0.0);
        let ok = solve_two_bone_ik(&skel, &mut pose, 1, 2, 3, target, pole, 1.0);
        assert!(ok, "straight target must solve");
        assert!(pose
            .bones
            .iter()
            .all(|b| b.rotation.is_finite() && b.translation.is_finite()));
        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_global_matrices(&skel, &pose, &mut globals);
        assert!(globals.iter().all(|m| m.is_finite()));
        // Target exactly on the chain origin is degenerate: rejected, unchanged.
        let mut origin_pose = LocalPose::bind(&skel);
        let before = origin_pose.clone();
        let origin = Vec3::new(0.0, 1.0, 0.0);
        assert!(!solve_two_bone_ik(
            &skel,
            &mut origin_pose,
            1,
            2,
            3,
            origin,
            pole,
            1.0
        ));
        assert_eq!(origin_pose, before);
    }
}
