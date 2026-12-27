//! Parallel skinning batch: sample a clip, optionally cross-fade a second
//! clip, and build the skinning matrices for many actors at once.
//!
//! Actors are independent, so the batch is a plain `rayon` parallel map over
//! the actor slice; the per-thread pose scratch lives in a thread-local, so a
//! tick performs no allocation while the bone count stays the same. Results do
//! not depend on the thread count: every actor writes only its own output
//! slice.

use std::cell::RefCell;

use glam::Mat4;
use rayon::prelude::*;

use crate::clip::AnimationClip;
use crate::pose::{blend, compute_skin_matrices, sample_clip_into, LocalPose, TimeWrap};
use crate::skeleton::Skeleton;

/// Animation state of one actor for one tick.
#[derive(Debug, Clone, Copy)]
pub struct ActorAnim<'a> {
    /// Skeleton of the actor (shared between actors of the same model).
    pub skeleton: &'a Skeleton,
    /// Primary clip.
    pub clip: &'a AnimationClip,
    /// Time inside `clip`, seconds; wrapped by the clip's [`TimeWrap`].
    pub time: f32,
    /// Second clip to cross-fade into, if any.
    pub fade_clip: Option<&'a AnimationClip>,
    /// Time inside `fade_clip`, seconds.
    pub fade_time: f32,
    /// Cross-fade weight: `0.0` = primary clip only, `1.0` = fade clip only.
    pub fade: f32,
}

/// Reusable pose buffers of one actor (avoids the per-tick allocation).
#[derive(Debug, Clone, Default)]
pub struct PoseScratch {
    /// Pose of the primary clip.
    pub pose: LocalPose,
    /// Pose of the fade clip (only used when fading).
    pub fade: LocalPose,
}

impl PoseScratch {
    /// Empty scratch; the poses grow to the skeleton size on first use.
    pub fn new() -> Self {
        Self::default()
    }
}

thread_local! {
    static TL_SCRATCH: RefCell<PoseScratch> = RefCell::new(PoseScratch::default());
}

/// Sample and skin one actor into `out` (which is resized to the skeleton's
/// bone count), reusing `scratch` between ticks.
pub fn sample_skinning_actor(actor: &ActorAnim<'_>, scratch: &mut PoseScratch, out: &mut Vec<Mat4>) {
    let WrapScratch { pose, fade } = WrapScratch::from(scratch);
    skin_actor(actor, pose, fade, out);
}

/// Internal adapter so the same code path serves the caller scratch and the
/// thread-local one.
struct WrapScratch<'a> {
    pose: &'a mut LocalPose,
    fade: &'a mut LocalPose,
}

impl<'a> WrapScratch<'a> {
    fn from(s: &'a mut PoseScratch) -> Self {
        Self {
            pose: &mut s.pose,
            fade: &mut s.fade,
        }
    }
}

fn skin_actor(
    actor: &ActorAnim<'_>,
    pose: &mut LocalPose,
    fade: &mut LocalPose,
    out: &mut Vec<Mat4>,
) {
    let skeleton = actor.skeleton;
    sample_clip_into(skeleton, actor.clip, actor.time, actor.clip.wrap(), pose);
    if let Some(fade_clip) = actor.fade_clip {
        if actor.fade > 0.0 {
            sample_clip_into(skeleton, fade_clip, actor.fade_time, fade_clip.wrap(), fade);
            blend(pose, fade, actor.fade);
        }
    }
    if out.len() != skeleton.bone_count() {
        out.resize(skeleton.bone_count(), Mat4::IDENTITY);
    }
    compute_skin_matrices(skeleton, pose, out);
}

/// `rayon` wake-up overhead dominates tiny batches: up to this many
/// instances are sampled sequentially on the calling thread (the default of
/// [`sample_skinning_batch_with_threshold`]). The decorative NPC ring
/// (`--npcs`, default 6..50) and the sim render cap (`--sim-render 64`) sit
/// below it, so they never spin up the thread pool for one frame.
pub const PARALLEL_THRESHOLD: usize = 128;

/// `true` when a batch of `instances` actors takes the `rayon` path with the
/// given threshold (`instances > threshold`).
pub fn uses_parallel_path(instances: usize, threshold: usize) -> bool {
    instances > threshold
}

/// Sample and skin `actors` in parallel (`rayon`), writing the skinning
/// matrices into `out`.
///
/// `out` must hold one entry per actor (`out[i]` is resized to the skeleton's
/// bone count when needed). The ambient `rayon` thread pool is used, so a
/// caller can pick the thread count with `rayon::ThreadPoolBuilder` +
/// `pool.install(|| sample_skinning_batch(..))`. The result is identical for
/// any thread count.
///
/// Small batches (`actors.len() <= PARALLEL_THRESHOLD`) run sequentially on
/// the calling thread: waking the pool costs more than the work itself at
/// those counts. The result is identical either way.
///
/// # Panics
///
/// Panics when `out.len() < actors.len()`.
pub fn sample_skinning_batch(actors: &[ActorAnim<'_>], out: &mut [Vec<Mat4>]) {
    sample_skinning_batch_with_threshold(actors, out, PARALLEL_THRESHOLD);
}

/// [`sample_skinning_batch`] with an explicit sequential threshold
/// (`actors.len() <= threshold` runs [`sample_skinning_batch_seq`], a larger
/// batch runs on `rayon`). `0` forces the parallel path for any non-empty
/// batch; `usize::MAX` forces the sequential one.
pub fn sample_skinning_batch_with_threshold(
    actors: &[ActorAnim<'_>],
    out: &mut [Vec<Mat4>],
    threshold: usize,
) {
    assert!(
        out.len() >= actors.len(),
        "output holds {} entries, the batch has {} actors",
        out.len(),
        actors.len()
    );
    if actors.is_empty() {
        return;
    }
    if !uses_parallel_path(actors.len(), threshold) {
        let _z = gwe_profiler::tracy_zone!("anim/skin_serial");
        sample_skinning_batch_seq(actors, out);
        return;
    }
    let _z = gwe_profiler::tracy_zone!("anim/skin_parallel");
    actors
        .par_iter()
        .zip(out[..actors.len()].par_iter_mut())
        .for_each_init(
            || gwe_profiler::tracy_zone!(rayon, "worker/anim/skin"),
            |_, (actor, dest)| {
                TL_SCRATCH.with(|cell| {
                    let mut scratch = cell.borrow_mut();
                    let WrapScratch { pose, fade } = WrapScratch::from(&mut scratch);
                    skin_actor(actor, pose, fade, dest);
                });
            },
        );
}

/// Sample and skin `actors` sequentially (same result as
/// [`sample_skinning_batch`], useful for single-threaded callers and tests).
///
/// Reuses the calling thread's pose scratch, so after the first call a batch
/// of the same bone count allocates nothing.
pub fn sample_skinning_batch_seq(actors: &[ActorAnim<'_>], out: &mut [Vec<Mat4>]) {
    assert!(
        out.len() >= actors.len(),
        "output holds {} entries, the batch has {} actors",
        out.len(),
        actors.len()
    );
    if actors.is_empty() {
        return;
    }
    TL_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let WrapScratch { pose, fade } = WrapScratch::from(&mut scratch);
        for (actor, dest) in actors.iter().zip(out.iter_mut()) {
            skin_actor(actor, pose, fade, dest);
        }
    });
}

/// Convenience: time wrap of a clip (same as [`AnimationClip::wrap`]).
pub fn clip_wrap(clip: &AnimationClip) -> TimeWrap {
    clip.wrap()
}
