//! `gwe-anim` — skeleton animation for GWE (X-Ray / GlobalWar MT models).
//!
//! Phase 1 of the "animations MT" milestone (`gwe/plans/02-tech-research.md`
//! §5): a Rust sampler for the X-Ray skeleton formats, no engine dependency.
//!
//! | Type | Source (`xray-16/src`) |
//! |---|---|
//! | [`Skeleton`] | `OGF_S_BONE_NAMES` + `OGF_S_IKDATA` (`xrRender/SkeletonCustom.cpp`) |
//! | [`AnimationClip`] | `OGF_S_MOTIONS` / `.omf` (`xrCore/Animation/SkeletonMotions.cpp`) |
//! | [`LocalPose`], [`sample_clip`] | `Dequantize` (`xrRender/AnimationKeyCalculate.h`) |
//! | [`compute_skin_matrices`] | `CKinematics::CLBone` (`xrRender/SkeletonRigid.cpp`) |
//!
//! Conventions: column-vector math with `glam`. An X-Ray `Fmatrix` stores the
//! basis vectors in its rows (`i, j, k`) and the translation in row 3, and
//! transforms vectors as `v * M`, so the equivalent `Mat4` has the basis
//! vectors as **columns** (`M^T`) and the animation keys (`mk_xform(q, t)`)
//! become the conjugated quaternion — see [`skeleton::bind_local_from_ik`] and
//! [`clip::quat_from_key`].
//!
//! ```
//! # use gwe_anim::{AnimationClip, LocalPose, Skeleton};
//! # fn demo(skeleton: &Skeleton, clip: &AnimationClip) {
//! // Sample a clip, cross-fade and build the skinning matrices.
//! let pose = gwe_anim::sample_clip(skeleton, clip, 0.25);
//! let mut skin = vec![glam::Mat4::IDENTITY; skeleton.bone_count()];
//! gwe_anim::compute_skin_matrices(skeleton, &pose, &mut skin);
//! # }
//! ```

pub mod batch;
pub mod clip;
pub mod direction;
pub mod error;
pub mod ik;
pub mod layers;
pub mod pose;
pub mod skeleton;
pub mod state;
#[cfg(test)]
pub(crate) mod tests_support;

pub use batch::{
    sample_skinning_actor, sample_skinning_batch, sample_skinning_batch_seq,
    sample_skinning_batch_with_threshold, uses_parallel_path, ActorAnim, PoseScratch,
    PARALLEL_THRESHOLD,
};
pub use clip::{
    quat_from_key, resolve_motion_def, AnimationClip, BoneTrack, ClipEndMode, ClipEventRange,
    ClipLayer,
};
pub use direction::{
    check_directional_clips, measure_stance_travel, DirectionCheck, DirectionSelector,
    DirectionalClipSet, LocomotionDirection, LocomotionGait, StanceTravel,
};
pub use error::AnimError;
pub use ik::{solve_two_bone_ik, solve_two_bone_ik_with};
pub use layers::{
    interpolate_layered_view, interpolate_layer_view, layer_clip, lerp_clip_time,
    sample_layer_pose_into, sample_layered_skinning_batch,
    sample_layered_skinning_batch_with_threshold, sample_view_pose_into,
    transform_rotation_delta, transform_translation_delta, LayerMask, LayerPoseView, LayerProfile,
    LayeredAnimator, LayeredPoseView, LayeredScratch,
};
pub use pose::{
    apply_additive_masked, blend, blend_masked, blend_transform, compute_global_matrices,
    compute_skin_matrices, sample_clip, sample_clip_into, sample_clip_with, LocalPose, TimeWrap,
    Transform,
};
pub use skeleton::{bind_local_from_ik, BindPoseSource, Skeleton, SkeletonBone};
pub use state::{
    stride_rate, transfer_clip_phase, AnimClipSet, AnimEvent, AnimLibrary, AnimSignals, AnimState,
    AnimTransition, AnimTrigger, AnimationStateMachine, LocomotionProfile, DEFAULT_FADE_TIME,
    MAX_EVENTS, MAX_STRIDE_RATE, MIN_STRIDE_RATE, RUN_ALT_STRIDE_SPEED, RUN_STRIDE_SPEED,
    WALK_ALT_STRIDE_SPEED, WALK_STRIDE_SPEED,
};

/// Key sampling rate of the X-Ray skeleton motions (`SAMPLE_FPS`).
pub const SAMPLE_FPS: f32 = 30.0;
