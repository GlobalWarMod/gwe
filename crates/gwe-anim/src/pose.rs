//! Local poses, clip sampling, cross-fading and skinning matrices.
//!
//! Sampling follows `Dequantize` (`xrRender/AnimationKeyCalculate.h`): the
//! time is multiplied by `SAMPLE_FPS` (30), split into a frame index and a
//! `delta`, both key indices wrap inside `key_len` (`frame %= count;
//! next %= count;`) so the last key interpolates back into the first one —
//! that is how the engine gets seamless cycles. Rotation is interpolated with
//! a shortest-arc slerp (`Fquaternion::slerp`), translation linearly.
//!
//! Skinning follows `CKinematics::CLBone`: `mTransform = parent * local`
//! (animated keys, or the bind transform for a bone the clip does not drive)
//! and `skin = global * inverse(bind_global)` (`mTransform * m2b_transform`).

use glam::{Mat4, Quat, Vec3};

use crate::clip::AnimationClip;
use crate::skeleton::Skeleton;
use crate::SAMPLE_FPS;

/// Local transform of a bone: rotation and translation relative to its parent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// Unit quaternion.
    pub rotation: Quat,
    /// Offset in the parent's space (model units).
    pub translation: Vec3,
}

impl Transform {
    /// Identity transform.
    pub const IDENTITY: Transform = Transform {
        rotation: Quat::IDENTITY,
        translation: Vec3::ZERO,
    };

    /// Build a transform from a rotation and a translation.
    pub fn new(rotation: Quat, translation: Vec3) -> Self {
        Self {
            rotation,
            translation,
        }
    }

    /// Column-vector local matrix (`glam`).
    pub fn to_mat4(&self) -> Mat4 {
        Mat4::from_rotation_translation(self.rotation, self.translation)
    }

    /// Decompose a rigid local matrix back into rotation and translation.
    pub fn from_mat4(m: &Mat4) -> Self {
        let (_, rotation, translation) = m.to_scale_rotation_translation();
        Self {
            rotation,
            translation,
        }
    }
}

/// Per-bone local transforms, indexed like the [`Skeleton`] bones.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalPose {
    /// Local transform per bone.
    pub bones: Vec<Transform>,
}

impl LocalPose {
    /// Empty pose (no bones); resized on the first
    /// [`sample_clip_into`] call.
    pub fn new() -> Self {
        Self::default()
    }

    /// The bind pose of `skeleton`.
    pub fn bind(skeleton: &Skeleton) -> Self {
        Self {
            bones: skeleton
                .bones()
                .iter()
                .map(|b| Transform {
                    rotation: b.bind_rotation,
                    translation: b.bind_translation,
                })
                .collect(),
        }
    }

    /// Number of bones in the pose.
    pub fn len(&self) -> usize {
        self.bones.len()
    }

    /// Whether the pose has no bones.
    pub fn is_empty(&self) -> bool {
        self.bones.is_empty()
    }

    /// Resize the pose to `bone_count`, filling new bones with the bind
    /// transforms of `skeleton`.
    pub fn resize_to(&mut self, skeleton: &Skeleton) {
        let bind = skeleton.bones();
        if self.bones.len() != bind.len() {
            self.bones = (0..bind.len())
                .map(|i| {
                    bind.get(i).map_or(Transform::IDENTITY, |b| Transform {
                        rotation: b.bind_rotation,
                        translation: b.bind_translation,
                    })
                })
                .collect();
        }
    }

    /// Reset every bone to the bind pose of `skeleton` (in place once the
    /// pose has the skeleton's bone count; no allocation in a hot loop).
    pub fn reset_to_bind(&mut self, skeleton: &Skeleton) {
        let bind = skeleton.bones();
        if self.bones.len() != bind.len() {
            self.bones.clear();
            self.resize_to(skeleton);
            return;
        }
        for (dst, b) in self.bones.iter_mut().zip(bind.iter()) {
            dst.rotation = b.bind_rotation;
            dst.translation = b.bind_translation;
        }
    }

    /// Local transform of bone `index`.
    pub fn bone(&self, index: usize) -> Option<&Transform> {
        self.bones.get(index)
    }

    /// Mutable local transform of bone `index`.
    pub fn bone_mut(&mut self, index: usize) -> Option<&mut Transform> {
        self.bones.get_mut(index)
    }
}

/// How a sample time outside the clip is mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeWrap {
    /// Loop with the clip duration: `t.rem_euclid(duration)`; the last key
    /// interpolates back into the first one (cycle motions).
    Loop,
    /// Hold the last key: the time is clamped to `duration - 1/30 s`, the
    /// engine's `end_time` for one-shot (FX) motions.
    Clamp,
}

/// Interpolate inside a key array; returns `(key_a, key_b, delta)`.
#[inline]
fn frame_pair(time: f32, clip: &AnimationClip, wrap: TimeWrap) -> (usize, usize, f32) {
    let count = clip.key_len as usize;
    if count == 0 {
        return (0, 0, 0.0);
    }
    // Authored speed multiplier (`MotionDef::speed`) scales the clip timeline
    // once, here; callers never apply it a second time (plan 57/A4).
    let time = time * clip.speed;
    let duration = clip.duration;
    let t = if duration > 0.0 {
        match wrap {
            TimeWrap::Loop => time.rem_euclid(duration),
            TimeWrap::Clamp => time.clamp(0.0, (duration - 1.0 / SAMPLE_FPS).max(0.0)),
        }
    } else {
        0.0
    };
    let ftime = t * SAMPLE_FPS;
    let frame_f = ftime.floor();
    let mut frame = frame_f.max(0.0) as usize;
    let delta = (ftime - frame_f).clamp(0.0, 1.0);
    let mut next = frame + 1;
    // `Dequantize`: `if (count && frame >= count - 1) { frame %= count; next %= count; }`
    if frame >= count - 1 {
        frame %= count;
        next %= count;
    }
    (frame, next, delta)
}

/// Index key `frame` of an array with the engine's wrapping: one key repeats,
/// otherwise `frame % len`.
#[inline]
fn key_index(len: usize, frame: usize) -> usize {
    if len <= 1 {
        0
    } else {
        frame % len
    }
}

/// Shortest-arc slerp with a guard for degenerate inputs (always unit length).
#[inline]
fn slerp(a: Quat, b: Quat, t: f32) -> Quat {
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    let q = a.slerp(b, t);
    let len_sq = q.length_squared();
    if len_sq > 1e-12 {
        q * (1.0 / len_sq.sqrt())
    } else {
        a
    }
}

/// Sample `clip` at `time` (seconds) into a fresh pose, using the clip's
/// default wrap ([`AnimationClip::wrap`]: loop for cycles, clamp for FX).
///
/// Bones the clip does not drive keep their bind transform.
pub fn sample_clip(skeleton: &Skeleton, clip: &AnimationClip, time: f32) -> LocalPose {
    sample_clip_with(skeleton, clip, time, clip.wrap())
}

/// [`sample_clip`] with an explicit [`TimeWrap`].
pub fn sample_clip_with(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    time: f32,
    wrap: TimeWrap,
) -> LocalPose {
    let mut pose = LocalPose::bind(skeleton);
    sample_clip_into(skeleton, clip, time, wrap, &mut pose);
    pose
}

/// Sample `clip` at `time` into `out` (reused between ticks; resized to the
/// skeleton's bone count when needed).
pub fn sample_clip_into(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    time: f32,
    wrap: TimeWrap,
    out: &mut LocalPose,
) {
    out.resize_to(skeleton);
    let (frame, next, delta) = frame_pair(time, clip, wrap);
    let bind = skeleton.bones();
    for (i, dst) in out.bones.iter_mut().enumerate() {
        let Some(track) = clip.track(i) else {
            *dst = bind.get(i).map_or(Transform::IDENTITY, |b| Transform {
                rotation: b.bind_rotation,
                translation: b.bind_translation,
            });
            continue;
        };
        let ra = track.rotation_at(key_index(track.rotations.len(), frame));
        let rb = track.rotation_at(key_index(track.rotations.len(), next));
        let pa = track.translation_at(key_index(track.translations.len(), frame));
        let pb = track.translation_at(key_index(track.translations.len(), next));
        dst.rotation = slerp(ra, rb, delta);
        dst.translation = pa.lerp(pb, delta);
    }
}

/// Cross-fade `pose` towards `other`: `weight` 0 keeps `pose`, 1 takes
/// `other`, values in between slerp rotations and lerp translations.
///
/// Mirrors the two-blend case of `MixInterlerp` / `KEY_Interp`
/// (`AnimationKeyCalculate.h`); the weighted average `w1 / (w0 + w1)` is the
/// caller's `weight`. Bones beyond the shorter pose are left untouched.
pub fn blend(pose: &mut LocalPose, other: &LocalPose, weight: f32) {
    let w = weight.clamp(0.0, 1.0);
    for (a, b) in pose.bones.iter_mut().zip(other.bones.iter()) {
        a.rotation = slerp(a.rotation, b.rotation, w);
        a.translation = a.translation.lerp(b.translation, w);
    }
}

/// Blend one local transform `a` towards `b` by `weight` (same shortest-arc
/// slerp and linear translation as [`blend`]).
#[inline]
pub fn blend_transform(a: &mut Transform, b: &Transform, weight: f32) {
    let w = weight.clamp(0.0, 1.0);
    if w <= 0.0 {
        return;
    }
    a.rotation = slerp(a.rotation, b.rotation, w);
    a.translation = a.translation.lerp(b.translation, w);
}

/// Per-bone masked cross-fade: `pose[i]` is blended towards `other[i]` by
/// `weight * mask[i]` (`mask` shorter than the pose leaves the tail
/// untouched). Used by the layered player (plan 57/L3): the mask marks the
/// bones an upper-body layer owns (`1.0`) and the ones the base layer keeps
/// (`0.0`).
pub fn blend_masked(pose: &mut LocalPose, other: &LocalPose, weight: f32, mask: &[f32]) {
    let w = weight.clamp(0.0, 1.0);
    if w <= 0.0 {
        return;
    }
    for (i, (a, b)) in pose.bones.iter_mut().zip(other.bones.iter()).enumerate() {
        let mi = mask.get(i).copied().unwrap_or(0.0);
        let wi = w * mi;
        if wi > 0.0 {
            blend_transform(a, b, wi);
        }
    }
}

/// Additive masked correction: `base[i] *= (target[i] * reference[i]^-1)`
/// scaled by `weight * mask[i]` in local space, rotation by slerp from
/// identity and translation by lerp. The rest of `base` keeps animating
/// underneath (plan 57/L3: static `esmFX` flinch poses such as
/// `norm_damage_0` are a reaction relative to the reference pose, not a
/// whole-body replacement that freezes the legs).
pub fn apply_additive_masked(
    base: &mut LocalPose,
    target: &LocalPose,
    reference: &LocalPose,
    weight: f32,
    mask: &[f32],
) {
    let w = weight.clamp(0.0, 1.0);
    if w <= 0.0 {
        return;
    }
    for (i, ((a, t), r)) in base
        .bones
        .iter_mut()
        .zip(target.bones.iter())
        .zip(reference.bones.iter())
        .enumerate()
    {
        let mi = mask.get(i).copied().unwrap_or(0.0);
        let wi = w * mi;
        if wi <= 0.0 {
            continue;
        }
        let delta = t.rotation * r.rotation.conjugate();
        let scaled = slerp(Quat::IDENTITY, delta, wi);
        a.rotation = a.rotation * scaled;
        a.translation += (t.translation - r.translation) * wi;
    }
}

/// Global (model space) bone matrices of a pose: `global = parent * local`
/// in parents-first order.
///
/// `out` must hold at least `skeleton.bone_count()` matrices; `pose` must have
/// one transform per bone (true for every pose produced by
/// [`LocalPose::bind`] / [`sample_clip`]).
pub fn compute_global_matrices(skeleton: &Skeleton, pose: &LocalPose, out: &mut [Mat4]) {
    let n = skeleton.bone_count();
    assert!(
        out.len() >= n,
        "global matrix buffer holds {} matrices, the skeleton has {n} bones",
        out.len()
    );
    assert_eq!(
        pose.bones.len(),
        n,
        "pose has {} bones, the skeleton has {n}",
        pose.bones.len()
    );
    for &i in skeleton.topo_order() {
        let local = pose.bones[i].to_mat4();
        out[i] = match skeleton.parent(i) {
            Some(p) => out[p] * local,
            None => local,
        };
    }
}

/// Skinning matrices of a pose: `skin[i] = global[i] * inverse(bind_global[i])`
/// (`CKinematics::CLBone`: `mRenderTransform = mTransform * m2b_transform`).
///
/// Applying `skin[i]` to a vertex stored in bind-pose model space moves it
/// with bone `i`. The global matrices are computed in place first, then
/// multiplied by the inverse bind matrices of the skeleton.
pub fn compute_skin_matrices(skeleton: &Skeleton, pose: &LocalPose, out: &mut [Mat4]) {
    compute_global_matrices(skeleton, pose, out);
    for i in 0..skeleton.bone_count() {
        out[i] *= skeleton.inv_bind(i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::BoneTrack;

    /// Rotation difference in radians (avoids `Quat::angle_between`, which
    /// turns NaN for rounding-level dot products above 1).
    fn quat_angle(a: Quat, b: Quat) -> f32 {
        let v = (a * b.conjugate()).xyz().length().min(1.0);
        2.0 * v.asin()
    }

    fn test_skeleton() -> Skeleton {
        // 3 bones built through `Skeleton::from_ogf` is covered in the
        // integration tests; here the hierarchy is trivial:
        // root -> mid (0, 1, 0) -> tip (0, 1, 0).
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        Skeleton::from_ogf(&ogf).expect("skeleton")
    }

    fn spin_clip() -> AnimationClip {
        // 2 frames: mid turns 90 degrees about Z and slides +1 in X.
        let half = std::f32::consts::FRAC_PI_4;
        let track = BoneTrack::new(
            vec![
                Quat::IDENTITY,
                Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            ],
            vec![Vec3::new(0.0, 1.0, 0.0), Vec3::new(1.0, 1.0, 0.0)],
        );
        let mut tracks = vec![None; 3];
        tracks[1] = Some(track);
        tracks[0] = Some(BoneTrack::constant(
            Quat::from_rotation_z(half * 0.0),
            Vec3::ZERO,
        ));
        AnimationClip::from_tracks("spin", 2, tracks)
    }

    #[test]
    fn bind_pose_has_identity_skin_matrices() {
        let skel = test_skeleton();
        let pose = LocalPose::bind(&skel);
        let mut out = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_skin_matrices(&skel, &pose, &mut out);
        for (i, m) in out.iter().enumerate() {
            let diff = (*m - Mat4::IDENTITY).to_cols_array();
            assert!(
                diff.iter().all(|v| v.abs() < 1e-5),
                "bone {i} skin at bind = {m:?}"
            );
        }
    }

    #[test]
    fn sample_interpolates_rotation_and_translation() {
        let skel = test_skeleton();
        let clip = spin_clip();
        // duration = 2/30 s. Half way between frame 0 and frame 1:
        let t_mid = 0.5 / SAMPLE_FPS;
        let pose = sample_clip(&skel, &clip, t_mid);
        let mid = pose.bone(1).unwrap();
        let expected_rot = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        assert!(quat_angle(mid.rotation, expected_rot) < 1e-4, "{:?}", mid.rotation);
        assert!((mid.translation - Vec3::new(0.5, 1.0, 0.0)).length() < 1e-5);
        // Frame 0 exactly:
        let pose0 = sample_clip(&skel, &clip, 0.0);
        let mid0 = pose0.bone(1).unwrap();
        assert!(quat_angle(mid0.rotation, Quat::IDENTITY) < 1e-5);
        assert!((mid0.translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-6);
        // Bone without a track keeps the bind transform.
        let tip = pose0.bone(2).unwrap();
        assert!((tip.translation - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-6);
        assert!(quat_angle(tip.rotation, Quat::IDENTITY) < 1e-6);
        // Bone 0 has a constant track.
        assert!(quat_angle(pose.bone(0).unwrap().rotation, Quat::IDENTITY) < 1e-6);
    }

    #[test]
    fn sample_wraps_and_clamps() {
        let skel = test_skeleton();
        let clip = spin_clip();
        let dur = clip.duration;
        // Loop: time = duration wraps to 0.
        let pose = sample_clip_with(&skel, &clip, dur, TimeWrap::Loop);
        assert!(quat_angle(pose.bone(1).unwrap().rotation, Quat::IDENTITY) < 1e-5);
        // Loop: the last frame interpolates back into the first key.
        let pose = sample_clip_with(&skel, &clip, dur * 0.75, TimeWrap::Loop);
        let expected = Quat::IDENTITY.slerp(
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            0.5,
        );
        assert!(quat_angle(pose.bone(1).unwrap().rotation, expected) < 1e-4);
        // Clamp: a time past the end holds the last key (frame 1).
        let pose = sample_clip_with(&skel, &clip, dur * 3.0, TimeWrap::Clamp);
        let last = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
        let got = pose.bone(1).unwrap().rotation;
        assert!(quat_angle(got, last) < 1e-4, "clamped pose = {got:?}, last = {last:?}");
        assert!((pose.bone(1).unwrap().translation - Vec3::new(1.0, 1.0, 0.0)).length() < 1e-5);
        // Negative time wraps into the cycle too.
        let pose = sample_clip_with(&skel, &clip, -dur * 0.25, TimeWrap::Loop);
        let expected = Quat::IDENTITY.slerp(
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            0.5,
        );
        assert!(quat_angle(pose.bone(1).unwrap().rotation, expected) < 1e-4);
    }

    #[test]
    fn blend_endpoints_and_middle() {
        let skel = test_skeleton();
        let clip = spin_clip();
        let a = sample_clip_with(&skel, &clip, 0.0, TimeWrap::Loop);
        let b = sample_clip_with(&skel, &clip, 1.0 / SAMPLE_FPS, TimeWrap::Loop);
        let mut p = a.clone();
        blend(&mut p, &b, 0.0);
        assert_eq!(p, a);
        let mut p = a.clone();
        blend(&mut p, &b, 1.0);
        assert_eq!(p, b);
        let mut p = a.clone();
        blend(&mut p, &b, 0.5);
        let mid = p.bone(1).unwrap();
        let expected = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        assert!(quat_angle(mid.rotation, expected) < 1e-4);
        assert!((mid.translation - Vec3::new(0.5, 1.0, 0.0)).length() < 1e-5);
    }

    #[test]
    fn hierarchy_and_skin_matrices_manual_check() {
        let skel = test_skeleton();
        // Rotate `mid` 90 degrees about Z, keep its offset (0,1,0).
        let mut pose = LocalPose::bind(&skel);
        pose.bones[1].rotation = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);

        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_global_matrices(&skel, &pose, &mut globals);
        // mid origin stays at (0,1,0); tip origin = mid + R_z(90) * (0,1,0)
        // = (0,1,0) + (-1,0,0).
        assert!((globals[1].transform_point3(Vec3::ZERO) - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-5);
        assert!((globals[2].transform_point3(Vec3::ZERO) - Vec3::new(-1.0, 1.0, 0.0)).length() < 1e-5);

        let mut skin = vec![Mat4::IDENTITY; skel.bone_count()];
        compute_skin_matrices(&skel, &pose, &mut skin);
        // A vertex bound at the tip origin (0, 2, 0) follows the tip bone.
        let v = skin[2].transform_point3(Vec3::new(0.0, 2.0, 0.0));
        assert!((v - Vec3::new(-1.0, 1.0, 0.0)).length() < 1e-5, "tip vertex -> {v:?}");
        // A vertex bound at the root origin stays put.
        let v = skin[0].transform_point3(Vec3::new(0.0, 0.0, 0.0));
        assert!(v.length() < 1e-6);
        // A vertex bound at the mid origin follows mid (unchanged).
        let v = skin[1].transform_point3(Vec3::new(0.0, 1.0, 0.0));
        assert!((v - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-5, "mid vertex -> {v:?}");
        // mid rotation is transmitted: a vertex 1 unit above mid in the bind
        // pose (0, 2, 0) attached to mid lands at mid + R_z90 * (0, 1, 0).
        let v = skin[1].transform_point3(Vec3::new(0.0, 2.0, 0.0));
        assert!((v - Vec3::new(-1.0, 1.0, 0.0)).length() < 1e-5, "mid vertex -> {v:?}");
    }
}
