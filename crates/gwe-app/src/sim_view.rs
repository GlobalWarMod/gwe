//! Sim-driven skinned NPCs: renders the agents of a published world view
//! with the hero model and the idle/run clips already used by the decorative
//! [`crate::npc::NpcSystem`]: the same state-clip library (`gwe-anim`
//! `AnimLibrary` decoded from `stalker_animation.omf`; idle/walk/run/aim/fire/
//! reload/hit/death/jump) and one `AnimationStateMachine` per agent, fed with
//! the agent's movement speed and (when `--combat` is on) its combat signals
//! (alive, hp drop, magazine drop, target).
//!
//! Active cameras and cascades build independent nearest-first queues.
//! Their union is limited to `--sim-render` unique poses. Their state machines
//! advance and their skinning palettes are sampled with the cross-faded state
//! clips. All selected instances share one pose upload. The renderer groups
//! meshes by visible LOD separately for each camera and shadow cascade.
//!
//! Steady-state updates reuse the actor state/selection/palette/model buffers
//! and build the transient `ActorAnim`/`SkinnedInstance` views on the stack
//! (`STACK_INSTANCES` = 256) so a cull/update performs no heap allocation for
//! the typical render budget.

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_anim::layers::LayerMaskCache;
use gwe_anim::{
    interpolate_layered_view, sample_layered_skinning_batch, AnimLibrary, AnimSignals, AnimState,
    DirectionSelector, LayerMask, LayerProfile, LayeredAnimator, LayeredPoseView,
    LocomotionDirection, MIN_STRIDE_RATE, WALK_STRIDE_SPEED,
};
use gwe_assets_xray::skeleton::SmParams;
use crate::world_view::WorldView;
use gwe_headless::sim::{AgentSnapshotPair, AgentTickSnapshot};
use gwe_render::{Camera, Renderer, SkinnedInstance, ViewId, WorldTexture};
use rayon::prelude::*;
use crate::npc::{state_counts_line, NpcModel};
use crate::player::CAPSULE_CENTER;

/// Agent tints (same palette as the decorative NPC system).
const TINTS: [[f32; 4]; 8] = [
    [1.35, 0.95, 0.75, 1.0],
    [0.70, 1.05, 1.35, 1.0],
    [1.35, 1.20, 0.60, 1.0],
    [0.75, 1.30, 0.80, 1.0],
    [1.30, 0.70, 1.10, 1.0],
    [0.95, 0.85, 1.35, 1.0],
    [1.35, 0.80, 0.55, 1.0],
    [0.80, 1.30, 1.25, 1.0],
];

/// Walk -> Run threshold (m/s) of the state hysteresis (`AnimSignals::walk_speed`).
const RUN_ENTER_SPEED: f32 = 2.3;
/// Run -> Walk threshold (m/s): lower than [`RUN_ENTER_SPEED`], so a speed
/// hovering around 2 m/s does not chatter between the walk and run clips
/// (each change costs a 0.2 s cross-fade).
const RUN_EXIT_SPEED: f32 = 1.7;
/// Duration of the fire signal after an authoritative shot, in simulation seconds.
const FIRE_PULSE: f32 = 0.30;
/// Duration of the `Hit` state after a hp drop, seconds.
const HIT_PULSE: f32 = 0.45;
/// Frame interval of the animation-state log line.
const STATE_LOG_FRAMES: u64 = 120;
/// Maximum completed ticks one render frame replays into an actor before the
/// snapshot history snaps instead (plan 57 T1: long cull span / hitch).
const MAX_CATCHUP_TICKS: u64 = 8;
/// Maximum simulation time (s) the combat pulse timers decay in one frame.
const MAX_PULSE_DECAY: f32 = 1.0;

/// Default culling distance from the camera (`--sim-distance`).
pub const DEFAULT_CULL_DISTANCE: f32 = 100.0;
/// Bounding sphere radius of one agent for the frustum-cone test (m).
// Pre-pose envelope includes feet, prone poses and carried gear. The
// renderer refines each mesh independently using its current bone palette.
pub const CULL_RADIUS: f32 = 2.25;
/// Height of the culling sphere centre above the feet (m, ~torso).
const CHEST_HEIGHT: f32 = 1.1;
/// A few dot products per NPC are cheaper than dispatching a Rayon job for
/// ordinary rooms. Keep coarse batches for large populations.
const PARALLEL_THRESHOLD: usize = 2048;
// Use up to six balanced jobs per view before increasing the job count
// for large crowds. Avoid a single 8k job and a tiny tail for 10k agents.
const CLASSIFY_BATCH: usize = 8192;

fn camera_batch_size(n: usize) -> usize {
    let jobs = n.div_ceil(PARALLEL_THRESHOLD).clamp(1, 6);
    n.div_ceil(jobs).clamp(1, CLASSIFY_BATCH)
}
/// Up to this many instances the anim/instance views live on the stack.
const STACK_INSTANCES: usize = 256;

/// Classification of one agent position against the culling volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CullClass {
    /// Inside the distance limit and the frustum cone.
    Visible = 0,
    /// Beyond the culling distance.
    Distance = 1,
    /// Inside the distance but outside the frustum cone.
    Frustum = 2,
}

/// Culling volume built from the Primary camera: a max-distance sphere shell
/// around the eye and a rectangular frustum cone (vertical + horizontal FOV)
/// inflated by the agent sphere radius.
#[derive(Clone, Copy, Debug)]
pub struct SimCull {
    pub eye: Vec3,
    pub forward: Vec3,
    pub right: Vec3,
    pub up: Vec3,
    /// Tangent of the horizontal half-FOV.
    pub tan_half_h: f32,
    /// Tangent of the vertical half-FOV.
    pub tan_half_v: f32,
    /// Maximum distance from the eye (m).
    pub max_distance: f32,
    /// Agent bounding sphere radius (m).
    pub radius: f32,
    near: f32,
    far: f32,
    slack_x: f32,
    slack_y: f32,
}

impl SimCull {
    /// Builds the culling volume from a camera and the target aspect ratio.
    pub fn from_view(camera: &Camera, aspect: f32, max_distance: f32, radius: f32) -> Self {
        let forward = (camera.target - camera.position)
            .try_normalize()
            .unwrap_or(Vec3::NEG_Z);
        let up_hint = camera.up.try_normalize().unwrap_or(Vec3::Y);
        let right = forward
            .cross(up_hint)
            .try_normalize()
            .unwrap_or(Vec3::X);
        let up = right.cross(forward).try_normalize().unwrap_or(Vec3::Y);
        let half_v = (camera.fov_y_deg.clamp(1.0, 179.0) * 0.5).to_radians();
        let tan_half_v = half_v.tan();
        let tan_half_h = tan_half_v * aspect.max(0.01);
        Self {
            eye: camera.position,
            forward,
            right,
            up,
            tan_half_h,
            tan_half_v,
            max_distance: max_distance.max(0.0),
            radius: radius.max(0.0),
            near: camera.near,
            far: camera.far,
            slack_x: radius.max(0.) * tan_half_h.hypot(1.),
            slack_y: radius.max(0.) * tan_half_v.hypot(1.),
        }
    }

    /// Builds the culling volume from the Primary view of `renderer`.
    pub fn from_primary(renderer: &Renderer, max_distance: f32) -> Self {
        let (pw, ph) = renderer.primary_size();
        let aspect = pw.max(1) as f32 / ph.max(1) as f32;
        let camera = renderer
            .views()
            .iter()
            .find(|v| v.id == ViewId::PRIMARY)
            .or_else(|| renderer.views().first())
            .map(|v| v.camera)
            .unwrap_or_else(|| Camera::look_at(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), 60.0));
        Self::from_view(&camera, aspect, max_distance, CULL_RADIUS)
    }

    /// Distance-culls then frustum-culls a world-space sphere centre.
    pub fn classify(&self, center: Vec3) -> CullClass {
        let d = center - self.eye;
        let along = d.dot(self.forward);
        // Far plane of the culling sphere shell: reject centres whose sphere
        // cannot reach inside `max_distance`.
        if d.length_squared() > (self.max_distance + self.radius).powi(2) {
            return CullClass::Distance;
        }
        // Behind the eye (with the sphere radius as slack).
        if along < self.near - self.radius || along > self.far + self.radius {
            return CullClass::Frustum;
        }
        // Cone test in the camera basis, inflated by the sphere radius (a
        // conservative slab test: a sphere crossing a side plane is kept).
        let lateral_x = d.dot(self.right).abs();
        let lateral_y = d.dot(self.up).abs();
        let along = along.max(0.0);
        if lateral_x > self.tan_half_h * along + self.slack_x
            || lateral_y > self.tan_half_v * along + self.slack_y
        {
            return CullClass::Frustum;
        }
        CullClass::Visible
    }
}

/// Result of one selection pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectStats {
    /// Agents with a finite position.
    pub total: usize,
    /// Agents kept after the `--sim-render` limit (rendered this frame).
    pub visible: usize,
    /// Agents inside the distance limit and the frustum cone (before the limit).
    pub in_cone: usize,
    /// Agents culled by the distance limit.
    pub culled_distance: usize,
    /// Agents culled by the frustum cone.
    pub culled_frustum: usize,
}

// Keep only agents that survive the broad cull. Each part belongs to
// one camera and a disjoint range of the immutable position buffer.
#[derive(Default)]
struct CameraPart {
    inside: Vec<(f32, usize)>,
    fringe: Vec<(f32, usize)>,
    stats: SelectStats,
}

impl CameraPart {
    fn classify(&mut self, positions: &[(usize, Vec3)], cull: &SimCull) {
        self.inside.clear();
        self.fringe.clear();
        self.stats = SelectStats { total: positions.len(), ..Default::default() };
        for &(agent, feet) in positions {
            let center = feet + Vec3::Y * CHEST_HEIGHT;
            match cull.classify(center) {
                CullClass::Distance => self.stats.culled_distance += 1,
                CullClass::Frustum => self.stats.culled_frustum += 1,
                CullClass::Visible => {
                    self.stats.in_cone += 1;
                    // A sphere touching a plane must not displace a centre
                    // that is actually inside the camera.
                    let d = center - cull.eye;
                    let d2 = d.length_squared();
                    let z = d.dot(cull.forward);
                    let fringe = z < cull.near || z > cull.far
                        || d.dot(cull.right).abs() > cull.tan_half_h * z
                        || d.dot(cull.up).abs() > cull.tan_half_v * z
                        || d2 > cull.max_distance * cull.max_distance;
                    if fringe {
                        self.fringe.push((d2, agent));
                    } else {
                        self.inside.push((d2, agent));
                    }
                }
            }
        }
    }
}

// One handoff for all active cameras. Reuse high-water capacity when
// the scope opens and closes. Only return parts written this frame.
fn classify_views<'a>(
    positions: &[(usize, Vec3)],
    volumes: &[SimCull],
    scratch: &'a mut Vec<CameraPart>,
) -> impl Iterator<Item = &'a [CameraPart]> {
    let n = positions.len();
    let batch = camera_batch_size(n);
    let per_view = n.div_ceil(batch).max(1);
    let used = volumes.len() * per_view;
    if scratch.len() < used {
        scratch.resize_with(used, CameraPart::default);
    }
    let parts = &mut scratch[..used];
    let classify = |(i, part): (usize, &mut CameraPart)| {
        let start = (i % per_view) * batch;
        part.classify(&positions[start..(start + batch).min(n)], &volumes[i / per_view]);
    };
    if used > 1 && n > PARALLEL_THRESHOLD && rayon::current_num_threads() > 1 {
        let _z = gwe_profiler::zone!("npc/classify_parallel");
        parts.par_iter_mut().enumerate().for_each(|entry| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/npc/classify");
            classify(entry);
        });
    } else {
        parts.iter_mut().enumerate().for_each(classify);
    }
    parts.chunks_exact(per_view)
}

fn select_camera(
    parts: &[CameraPart],
    limit: usize,
    candidates: &mut Vec<(f32, usize)>,
) -> SelectStats {
    let mut stats = SelectStats::default();
    candidates.clear();
    for part in parts {
        stats.total += part.stats.total;
        stats.in_cone += part.stats.in_cone;
        stats.culled_distance += part.stats.culled_distance;
        stats.culled_frustum += part.stats.culled_frustum;
        candidates.extend_from_slice(&part.inside);
    }
    nearest(candidates, limit);
    if candidates.len() < limit && stats.in_cone > candidates.len() {
        let start = candidates.len();
        for part in parts {
            candidates.extend_from_slice(&part.fringe);
        }
        nearest_prefix(&mut candidates[start..], limit - start);
        candidates.truncate(limit);
    }
    stats.visible = candidates.len();
    stats
}

fn nearest(candidates: &mut Vec<(f32, usize)>, limit: usize) {
    nearest_prefix(candidates, limit);
    candidates.truncate(limit);
}

fn nearest_prefix(candidates: &mut [(f32, usize)], limit: usize) {
    if limit == 0 {
        return;
    }
    let order = |a: &(f32, usize), b: &(f32, usize)| {
        a.0.total_cmp(&b.0).then(a.1.cmp(&b.1))
    };
    let n = candidates.len().min(limit);
    if candidates.len() > n {
        candidates.select_nth_unstable_by(n, order);
    }
    candidates[..n].sort_unstable_by(order);
}

/// One nearest-first queue per active camera and light volume. Merge equal
/// ranks before moving farther away so the first camera cannot fill the
/// whole pose budget by itself. Shared actors consume only one pose.
#[derive(Default)]
struct PoseQueues {
    lists: Vec<Vec<(f32, usize)>>,
    used: usize,
    seen: Vec<bool>,
}

impl PoseQueues {
    fn next(&mut self) -> &mut Vec<(f32, usize)> {
        if self.used == self.lists.len() {
            self.lists.push(Vec::new());
        }
        let list = &mut self.lists[self.used];
        self.used += 1;
        list.clear();
        list
    }

    fn casters(&mut self, positions: &[(usize, Vec3)], light: Mat4, eye: Vec3, limit: usize) {
        let list = self.next();
        // Orthographic light projection, z in [0,1]. Do not apply the
        // receiver's distance or frustum here.
        let margin = Vec3::new(
            light.row(0).truncate().length(),
            light.row(1).truncate().length(),
            light.row(2).truncate().length(),
        ) * CULL_RADIUS + Vec3::splat(1e-4);
        for &(id, feet) in positions {
            let p = feet + Vec3::Y * CHEST_HEIGHT;
            let clip = light.transform_point3(p);
            if clip.x.abs() > 1. + margin.x || clip.y.abs() > 1. + margin.y
                || clip.z < -margin.z || clip.z > 1. + margin.z
            {
                continue;
            }
            list.push((p.distance_squared(eye), id));
        }
        nearest(list, limit);
    }

    fn merge(&mut self, slots: usize, limit: usize, cameras: usize, selected: &mut Vec<usize>) {
        self.seen.clear();
        self.seen.resize(slots, false);
        selected.clear();
        let (colors, lights) = self.lists[..self.used].split_at(cameras);
        // K is the hard, shared pose budget. Interleave active cameras
        // (Primary wins ties), spending only unused slots on extra casters.
        for lists in [colors, lights] {
            for rank in 0..lists.iter().map(Vec::len).max().unwrap_or(0) {
                for list in lists {
                    if selected.len() >= limit {
                        return;
                    }
                    if let Some(&(_, id)) = list.get(rank) {
                        if !self.seen[id] {
                            self.seen[id] = true;
                            selected.push(id);
                        }
                    }
                }
            }
        }
    }
}

use gwe_net_session::net_app::players::{RemotePlayerView, EXTRAP_MAX_SPEED, MAX_EXTRAPOLATION_MS};

// Drive direction and locomotion from the same interpolated displacement.
// A newly visible peer or a network correction must not generate a stride.
fn remote_contact(frame: u64, grounded: bool, alive: bool, extrapolated_ms: f32, feet: Vec3) -> Option<u64> {
    (grounded && alive && feet.is_finite() && (0.0..MAX_EXTRAPOLATION_MS).contains(&extrapolated_ms))
        .then_some(frame)
}

fn remote_continuous(previous: Option<u64>, current: Option<u64>) -> bool {
    matches!((previous, current), (Some(a), Some(b)) if a.checked_add(1) == Some(b))
}

fn remote_step(from: Vec3, to: Vec3, dt: f32, ground_pair: bool) -> f32 {
    if !ground_pair || dt <= 0.0 || !dt.is_finite() {
        return 0.;
    }
    let distance = Vec3::new(to.x - from.x, 0., to.z - from.z).length();
    if distance <= EXTRAP_MAX_SPEED * dt.min(0.25) + 0.001 {
        distance
    } else {
        0.
    }
}

/// Per-frame CPU timing of the sim-driven NPC renderer.
#[derive(Clone, Copy, Debug, Default)]
pub struct SimNpcFrameStats {
    /// Number of agents rendered this frame.
    pub count: usize,
    /// Agents with a valid position this frame.
    pub total_agents: usize,
    /// Agents inside the distance limit + frustum cone (before the limit).
    pub in_cone: usize,
    /// Agents culled by the distance limit.
    pub culled_distance: usize,
    /// Agents culled by the frustum cone.
    pub culled_frustum: usize,
    /// Population submissions (actual draws are reported by Renderer::crowd_stats).
    pub draw_calls: u32,
    /// Time spent animating/skinning the palettes (`gwe-anim` batch).
    pub sample_ms: f64,
    /// Time spent uploading palettes/instance storage buffers.
    pub upload_ms: f64,
}

impl SimNpcFrameStats {
    pub fn prep_ms(&self) -> f64 {
        self.sample_ms + self.upload_ms
    }
}

/// Animation pose of one actor at a completed snapshot (plan 57 T1): the
/// layered pose view (base locomotion layer plus upper-body overlay, plan 57
/// L3) captured from the actor's [`LayeredAnimator`], independent from the
/// mutable player so two completed ticks can be interpolated at render time.
type SimPose = LayeredPoseView;
pub(crate) mod stance;
mod cover;
mod weapons;

// Preserve batch parallelism while skipping identical palettes throughout the batch.
// Local skin matrices depend on pose and layer mask, not the actor's root.
fn cache_pose<T: PartialEq>(poses: &mut Vec<T>, index: usize, pose: T, dirty: &mut Vec<usize>) {
    if poses.get(index) == Some(&pose) {
        return;
    }
    if index == poses.len() {
        poses.push(pose);
    } else {
        poses[index] = pose;
    }
    dirty.push(index);
}

// Gather changed slots in place, keeping the GPU-facing actor order stable
// after sampling. Only Vec headers move; skeleton matrices stay allocated.
fn with_changed_slots<T,U>(dirty: &[usize], poses: &mut [T], palettes: &mut [U],
    sample: impl FnOnce(&[T], &mut [U])) {
    let n = dirty.len();
    if n == 0 { return; }
    if dirty[n - 1] - dirty[0] == n - 1 {
        let start = dirty[0];
        sample(&poses[start..start+n], &mut palettes[start..start+n]);
        return;
    }
    for (i,&slot) in dirty.iter().enumerate() {
        poses.swap(i,slot);
        palettes.swap(i,slot);
    }
    sample(&poses[..n], &mut palettes[..n]);
    for (i,&slot) in dirty.iter().enumerate().rev() {
        poses.swap(i,slot);
        palettes.swap(i,slot);
    }
}

#[test]
fn pose_cache_preserves_clean_islands_and_actor_order() {
    for slots in [&[1,2,4][..], &[0,2,4], &[1,2,3], &[]] {
        let mut poses = [0,1,2,3,4];
        let mut out = [10,11,12,13,14];
        with_changed_slots(slots, &mut poses, &mut out, |p,o| {
            assert_eq!(p,slots);
            for (a,b) in p.iter().zip(o) { *b += a+1; }
        });
        assert_eq!(poses,[0,1,2,3,4]);
        for i in poses {
            assert_eq!(out[i], 10+i+if slots.contains(&i) { i+1 } else {0});
        }
    }
}

#[test]
fn pose_cache_skips_unchanged_slots_and_resamples_after_eviction() {
    let mut poses = vec![1, 2, 3];
    let mut dirty = Vec::new();
    for (i, p) in [1, 2, 3].into_iter().enumerate() {
        cache_pose(&mut poses, i, p, &mut dirty);
    }
    assert!(dirty.is_empty());
    cache_pose(&mut poses, 1, 4, &mut dirty);
    assert_eq!(dirty, [1]);
    poses.clear();
    dirty.clear();
    cache_pose(&mut poses, 0, 1, &mut dirty);
    assert_eq!(dirty, [0]);
}

/// Rendered state of one actor at one completed simulation snapshot: feet
/// position (model origin), facing yaw and animation pose.
#[derive(Clone, Copy, Debug, Default)]
struct SimActorFrame {
    feet: Vec3,
    yaw: f32,
    pose: SimPose,
}

/// One simulation agent's persistent animation state (indexed by agent).
#[derive(Clone, Debug)]
struct SimActor {
    /// World epoch and NPC ID/generation. Remote actors have no local source.
    source: Option<(u64, (u32, u32))>,
    remote_key: Option<(u16, u32)>,
    remote_ground_frame: Option<u64>,
    remote_ground_m: f64,
    tint: [f32; 4],
    /// Layered animation player (plan 57 L3): base locomotion layer with its
    /// own phase plus the upper-body overlay (aim/fire/reload/hit); with
    /// [`LayerProfile::LEGACY`] it delegates to the single-clip machine.
    sm: LayeredAnimator,
    /// Direction selection with hysteresis over the local velocity (plan 57
    /// L5): forward / strafe / backward locomotion cycle.
    direction: DirectionSelector,
    /// Body yaw (model forward `+Z`) at the last processed tick: the frame of
    /// the local velocity fed into `direction`.
    yaw: f32,
    /// Capsule-centre position at the last processed tick (splits the
    /// displacement of batched ticks evenly for the direction per tick).
    last_position: Vec3,
    /// Plan 57 T1: last completed simulation tick processed into `sm`.
    anim_tick: u64,
    shot_tick: Option<u64>,
    air_since_tick: Option<u64>,
    /// Motion discontinuity epoch observed at `anim_tick`.
    motion_epoch: u32,
    /// Cumulative horizontal path (m) consumed into `sm` at `anim_tick`.
    last_path: f32,
    /// Short-filtered actual horizontal speed (m/s) used for start/stop.
    actual_speed: f32,
    /// Requested travel speed of the acceleration ramp (m/s, diagnostics).
    intent_speed: f32,
    /// Snapshot of the previous completed tick (render `alpha = 0`).
    prev_frame: SimActorFrame,
    /// Snapshot of the current completed tick (render `alpha = 1`).
    curr_frame: SimActorFrame,
    /// At least one snapshot pair is installed.
    primed: bool,
    cover: Option<Box<cover::State>>,
}

impl SimActor {
    fn new(
        agent: usize,
        own_texture: bool,
        lib: &AnimLibrary,
        skeleton: &gwe_anim::Skeleton,
        sm_params: Option<&SmParams>,
        profile: LayerProfile,
    ) -> Self {
        let mask = match (profile.enabled, sm_params) {
            (true, Some(sm)) => LayerMask::from_smparams(skeleton, sm, profile.upper_parts),
            _ => LayerMask::empty(skeleton),
        };
        Self::with_mask(agent, own_texture, lib, profile, Arc::new(mask))
    }

    /// Builds an actor around the shared immutable mask of its model/profile
    /// combination (plan 63/W8): only the mutable animation state is per actor.
    fn with_mask(
        agent: usize,
        own_texture: bool,
        lib: &AnimLibrary,
        profile: LayerProfile,
        mask: Arc<LayerMask>,
    ) -> Self {
        let fi = agent as f32;
        let tint = if own_texture {
            const SHADES: [f32; 6] = [1.0, 0.94, 0.90, 0.97, 0.86, 0.93];
            let s = SHADES[agent % SHADES.len()];
            [s, s, s, 1.0]
        } else {
            TINTS[agent % TINTS.len()]
        };
        let mut sm = LayeredAnimator::with_mask(lib, profile, mask);
        // Decorrelate the actors: spread them over the idle clip.
        sm.seek(lib, 0.37 * fi);
        Self {
            source: None,
            remote_key: None,
            remote_ground_frame: None,
            remote_ground_m: 0.,
            tint,
            sm,
            direction: DirectionSelector::default(),
            yaw: 0.0,
            last_position: Vec3::ZERO,
            anim_tick: 0,
            shot_tick: None,
            air_since_tick: None,
            motion_epoch: 0,
            last_path: 0.0,
            actual_speed: 0.0,
            intent_speed: 0.0,
            prev_frame: SimActorFrame::default(),
            curr_frame: SimActorFrame::default(),
            primed: false,
            cover: None,
        }
    }

    /// Snapshot frame to render at `alpha` (`0..=1`) between the two
    /// completed snapshots: root position lerp, short-arc yaw, interpolated
    /// clip phase across the cycle boundary (plan 57 T1).
    fn rendered_frame(&self, lib: &AnimLibrary, alpha: f32) -> SimActorFrame {
        let a = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let feet = self.prev_frame.feet.lerp(self.curr_frame.feet, a);
        let yaw = lerp_angle(self.prev_frame.yaw, self.curr_frame.yaw, a);
        let pose =
            interpolate_layered_view(lib, &self.prev_frame.pose, &self.curr_frame.pose, a);
        SimActorFrame { feet, yaw, pose }
    }
}

/// Shortest-arc interpolation between two angles.
fn lerp_angle(from: f32, to: f32, t: f32) -> f32 {
    let mut delta = (to - from) % TAU;
    if delta > std::f32::consts::PI {
        delta -= TAU;
    } else if delta < -std::f32::consts::PI {
        delta += TAU;
    }
    from + delta * t.clamp(0.0, 1.0)
}

/// Captures the layered pose view of an actor's animation player (plan 57
/// L3/T1): base locomotion layer plus the upper-body overlay weights.
fn capture_pose(sm: &LayeredAnimator, lib: &AnimLibrary) -> SimPose {
    sm.capture_view(lib)
}

/// Frame of one completed snapshot (capsule centre -> feet, yaw, pose).
fn frame_from_snapshot(snapshot: &AgentTickSnapshot, pose: SimPose) -> SimActorFrame {
    SimActorFrame {
        feet: Vec3::new(
            snapshot.position.x,
            snapshot.position.y - CAPSULE_CENTER,
            snapshot.position.z,
        ),
        yaw: if snapshot.yaw.is_finite() {
            snapshot.yaw
        } else {
            0.0
        },
        pose,
    }
}

/// Finite non-negative value (path/speed sanitation).
fn finite_nonneg(v: f32) -> f32 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        0.0
    }
}

impl SimActor {
    /// One accepted simulation tick (plan 57 L2/T1/L5): selects the local
    /// gait direction from the achieved displacement and advances the
    /// layered player by the achieved path (`delta_path / v_ref` of the
    /// locomotion cycles, real `dt` for one-shots and cross-fades).
    fn step_tick(
        &mut self,
        lib: &AnimLibrary,
        sig: &AnimSignals,
        tick_dt: f32,
        delta_path: f32,
        from: Vec3,
        to: Vec3,
    ) {
        self.update_direction(lib, tick_dt, delta_path, from, to);
        let _ = self
            .sm
            .update_with_step(lib, sig, tick_dt, delta_path.max(0.0));
    }

    /// Feeds the horizontal displacement `from -> to` of one tick and the
    /// achieved path into the [`DirectionSelector`], in the model frame of
    /// the current body yaw (`+Z` forward, `+X` right), and applies its
    /// hysteretic choice to the locomotion layer.
    fn update_direction(
        &mut self,
        lib: &AnimLibrary,
        dt: f32,
        delta_path: f32,
        from: Vec3,
        to: Vec3,
    ) {
        let d = Vec3::new(to.x - from.x, 0.0, to.z - from.z);
        let dist = d.length();
        let speed = if dt > 0.0 && delta_path.is_finite() {
            delta_path.max(0.0) / dt
        } else {
            0.0
        };
        let (forward, right) = if dist > 1e-6 && speed > 0.0 {
            let dir = d / dist;
            let fwd = Vec3::new(self.yaw.sin(), 0.0, self.yaw.cos());
            let rgt = Vec3::new(self.yaw.cos(), 0.0, -self.yaw.sin());
            (dir.dot(fwd) * speed, dir.dot(rgt) * speed)
        } else {
            (0.0, 0.0)
        };
        let chosen = self.direction.update(forward, right);
        self.sm.set_direction(lib, chosen);
    }

    /// Teleport / respawn / F9 load (plan 57 L2/T1): drops the stale gait
    /// direction, upper overlay and clip phase, restarting at the state
    /// `sig` selects with phase `0` and no cross-fade from the old history.
    fn reset_history(&mut self, lib: &AnimLibrary, sig: &AnimSignals) {
        self.direction.reset();
        self.sm.set_direction(lib, None);
        self.sm.reset_signals(lib, sig);
    }

    // A skipped publication can span the death. The simulation owns its
    // start tick, so seek to that age without emitting skipped clip events.
    fn advance_published(&mut self, lib: &AnimLibrary, pair: &AgentSnapshotPair,
                         sig: &AnimSignals, dt: f32, death_tick: u64,
                         reload_window: Option<(u64, u64)>) {
        let resume_death = sig.dead && (!self.primed || self.motion_epoch != pair.epoch
            || pair.curr.tick < self.anim_tick || pair.curr.tick.saturating_sub(self.anim_tick) > 1);
        if !resume_death {
            self.advance_sim_pair(lib, pair, sig, dt, reload_window);
            return;
        }

        self.reset_history(lib, sig);
        let tick_dt = if dt.is_finite() && dt > 0. { dt } else { 1. / 60. };
        let last = (lib.clip(AnimState::Death).duration - 1. / gwe_anim::SAMPLE_FPS).max(0.);
        let age = |tick: u64| {
            if death_tick == u64::MAX {
                last
            } else {
                (tick.saturating_sub(death_tick) as f32 * tick_dt).min(last)
            }
        };
        let consecutive = pair.prev.tick.checked_add(1) == Some(pair.curr.tick);
        if consecutive && pair.prev.tick >= death_tick {
            self.sm.seek(lib, age(pair.prev.tick));
            self.prev_frame = frame_from_snapshot(&pair.prev, capture_pose(&self.sm, lib));
        }
        self.sm.seek(lib, age(pair.curr.tick));
        self.curr_frame = frame_from_snapshot(&pair.curr, capture_pose(&self.sm, lib));
        if !consecutive || pair.prev.tick < death_tick {
            self.prev_frame = self.curr_frame;
        }
        self.primed = true;
        self.anim_tick = pair.curr.tick;
        self.last_path = finite_nonneg(pair.curr.path);
        self.motion_epoch = pair.epoch;
        self.actual_speed = finite_nonneg(pair.actual_speed);
        self.intent_speed = finite_nonneg(pair.intent_speed);
        self.last_position = capsule_center(&pair.curr);
        self.yaw = self.curr_frame.yaw;
    }

    /// Advances the actor's animation from the simulation's completed-tick
    /// snapshot pair (plan 57 L2/T1). Frames are shifted to the pair's
    /// `prev`/`curr` snapshots on every accepted tick, including frames that
    /// caught up several ticks; a history break (teleport, respawn, load,
    /// long cull span) installs two identical snapshots, resets the stale
    /// phase/overlay/direction and never replays the skipped phase.
    fn advance_sim_pair(
        &mut self,
        lib: &AnimLibrary,
        pair: &AgentSnapshotPair,
        sig: &AnimSignals,
        tick_dt: f32,
        reload_window: Option<(u64, u64)>,
    ) {
        let tick_dt = if tick_dt.is_finite() && tick_dt > 0.0 {
            tick_dt
        } else {
            1.0 / 60.0
        };
        let reload_phase = |tick| reload_window.and_then(|(start, end)| {
            (start..end).contains(&tick)
                .then(|| (tick - start) as f32 / (end - start) as f32)
        });
        let shot = self.shot_tick;
        let air = self.air_since_tick;
        let was_falling = self.sm.state() == AnimState::Fall;
        let fire_age = |tick: u64| shot.and_then(|start| tick.checked_sub(start))
            .map(|age| age as f32 * tick_dt);
        let sync_action = |actor: &mut Self, tick: u64| {
            if let Some(start) = air {
                actor.sm.sync_air_age(lib, tick.saturating_sub(start) as f32 * tick_dt);
            }
            if let Some(age) = fire_age(tick) {
                actor.sm.sync_fire_age(lib, age);
            }
            if let Some(phase) = reload_phase(tick) {
                actor.sm.sync_reload_phase(lib, phase);
            }
        };
        let signals_at = |tick| AnimSignals {
            grounded: sig.grounded || air.is_some_and(|start| tick < start),
            // Between publications the exact apex is unknown. Use the new
            // descent signal on the tick for which it was measured.
            falling: sig.falling && (was_falling || tick == pair.curr.tick),
            firing: sig.firing && (shot.is_none() || fire_age(tick).is_some_and(|age| age < FIRE_PULSE)),
            reloading: sig.reloading && (reload_window.is_none() || reload_phase(tick).is_some()),
            ..*sig
        };
        let step = |actor: &mut Self, tick, path, from, to| {
            actor.step_tick(lib, &signals_at(tick), tick_dt, path, from, to);
            sync_action(actor, tick);
        };
        let resume_action = (air.is_some() || reload_window.is_some() || sig.firing && shot.is_some()) && !self.primed;
        if !self.primed && !resume_action {
            // First pair seen by this actor: start from the simulation origin
            // (tick 0, path 0), run the state selection once and then replay
            // every accepted tick up to the pair (a first frame that batched
            // several ticks keeps the same phase as one tick per frame).
            self.anim_tick = 0;
            self.last_path = 0.0;
            self.motion_epoch = pair.epoch;
            self.primed = true;
            self.reset_history(lib, sig);
            if pair.prev.tick >= pair.curr.tick {
                let pose = capture_pose(&self.sm, lib);
                let frame = frame_from_snapshot(&pair.curr, pose);
                self.prev_frame = frame;
                self.curr_frame = frame;
                self.anim_tick = pair.curr.tick;
                self.last_path = finite_nonneg(pair.curr.path);
                self.actual_speed = finite_nonneg(pair.actual_speed);
                self.intent_speed = finite_nonneg(pair.intent_speed);
                self.last_position = capsule_center(&pair.curr);
                self.yaw = frame.yaw;
                return;
            }
        }
        if !resume_action && pair.curr.tick == self.anim_tick && pair.epoch == self.motion_epoch {
            // Frame without a completed tick: keep the pose, refresh readouts.
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            return;
        }
        let history_break = resume_action || pair.epoch != self.motion_epoch
            || pair.curr.tick < self.anim_tick
            || pair.curr.tick - self.anim_tick > MAX_CATCHUP_TICKS;
        if history_break {
            // Teleport / recovery / respawn / F9 load: two identical snapshots,
            // the stale phase, overlay and direction are dropped.
            self.reset_history(lib, sig);
            sync_action(self, pair.curr.tick);
            let pose = capture_pose(&self.sm, lib);
            let frame = frame_from_snapshot(&pair.curr, pose);
            self.prev_frame = if pair.prev.tick.checked_add(1) == Some(pair.curr.tick)
                && reload_phase(pair.prev.tick).is_some() && self.sm.state() == AnimState::Reload
            {
                sync_action(self, pair.prev.tick);
                let prev = frame_from_snapshot(&pair.prev, capture_pose(&self.sm, lib));
                sync_action(self, pair.curr.tick);
                prev
            } else {
                frame
            };
            self.curr_frame = frame;
            self.primed = true;
            self.anim_tick = pair.curr.tick;
            self.last_path = finite_nonneg(pair.curr.path);
            self.motion_epoch = pair.epoch;
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            self.last_position = capsule_center(&pair.curr);
            self.yaw = frame.yaw;
            return;
        }
        if pair.prev.tick >= pair.curr.tick {
            // Identical snapshot pair (history snapped by the sim): advance the
            // accepted ticks once, then both render frames are the same.
            let ticks = pair.curr.tick.saturating_sub(self.anim_tick);
            if ticks > 0 {
                let delta = (finite_nonneg(pair.curr.path) - self.last_path).max(0.0);
                let per_tick = delta / ticks as f32;
                let pos = capsule_center(&pair.curr);
                self.yaw = if pair.curr.yaw.is_finite() {
                    pair.curr.yaw
                } else {
                    self.yaw
                };
                for tick in self.anim_tick + 1..=pair.curr.tick {
                    step(self, tick, per_tick, pos, pos);
                }
            }
            let pose = capture_pose(&self.sm, lib);
            let frame = frame_from_snapshot(&pair.curr, pose);
            self.prev_frame = frame;
            self.curr_frame = frame;
            self.anim_tick = pair.curr.tick;
            self.last_path = finite_nonneg(pair.curr.path);
            self.motion_epoch = pair.epoch;
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            self.last_position = capsule_center(&pair.curr);
            self.yaw = frame.yaw;
            return;
        }
        // Hidden ticks between the last processed tick and `pair.prev` (a
        // frame that ran several ticks): distributed evenly; the render pair
        // itself always uses the exact last tick `prev -> curr`.
        let hidden = pair.prev.tick.saturating_sub(self.anim_tick);
        if hidden > 0 {
            let hidden_delta = (finite_nonneg(pair.prev.path) - self.last_path).max(0.0);
            let per_tick = hidden_delta / hidden as f32;
            let start = self.last_position;
            let end = capsule_center(&pair.prev);
            let n = hidden as f32;
            let prev_yaw = if pair.prev.yaw.is_finite() {
                pair.prev.yaw
            } else {
                self.yaw
            };
            for k in 1..=hidden {
                let t = k as f32 / n;
                let from = start.lerp(end, (k - 1) as f32 / n);
                let to = start.lerp(end, t);
                self.yaw = prev_yaw;
                let tick = self.anim_tick + k;
                step(self, tick, per_tick, from, to);
            }
            self.last_position = end;
        }
        let pose_prev = capture_pose(&self.sm, lib);
        self.prev_frame = frame_from_snapshot(&pair.prev, pose_prev);
        let last_delta =
            (finite_nonneg(pair.curr.path) - finite_nonneg(pair.prev.path)).max(0.0);
        let from = capsule_center(&pair.prev);
        let to = capsule_center(&pair.curr);
        self.yaw = if pair.curr.yaw.is_finite() {
            pair.curr.yaw
        } else {
            self.yaw
        };
        step(self, pair.curr.tick, last_delta, from, to);
        let pose_curr = capture_pose(&self.sm, lib);
        self.curr_frame = frame_from_snapshot(&pair.curr, pose_curr);
        self.anim_tick = pair.curr.tick;
        self.last_path = finite_nonneg(pair.curr.path);
        self.motion_epoch = pair.epoch;
        self.actual_speed = finite_nonneg(pair.actual_speed);
        self.intent_speed = finite_nonneg(pair.intent_speed);
        self.last_position = to;
    }
}

/// Capsule-centre position of a completed snapshot as a glam vector.
fn capsule_center(snapshot: &AgentTickSnapshot) -> Vec3 {
    Vec3::new(snapshot.position.x, snapshot.position.y, snapshot.position.z)
}


/// Maximum number of instances one skinned batch can hold for a mesh with
/// `bones` bones: both the instance and the palette storage buffers are bound
/// as single storage buffers limited to 128 MiB (57/R5, plan 63/G4). Pure
/// checked arithmetic, no allocation — callers validate a requested limit
/// before creating any per-instance buffers.
pub(crate) fn max_skinned_batch_instances(bones: usize) -> usize {
    use gwe_render::skinned::{
        SKIN_INSTANCE_BYTES, SKIN_MATRIX_BYTES, SKIN_MAX_STORAGE_BINDING_BYTES,
    };
    if bones == 0 || bones > gwe_render::SKIN_MAX_BONES {
        return 0;
    }
    let per_pose = match (bones as u64).checked_mul(SKIN_MATRIX_BYTES as u64) {
        Some(v) if v > 0 => v,
        _ => return 0,
    };
    let by_instances = SKIN_MAX_STORAGE_BINDING_BYTES / SKIN_INSTANCE_BYTES;
    let by_palettes = SKIN_MAX_STORAGE_BINDING_BYTES / per_pose;
    by_instances.min(by_palettes).min(usize::MAX as u64) as usize
}

/// Validates that `instances` poses of a `bones`-bone mesh fit the skinned
/// batch storage-buffer limits (57/R5, plan 63/G4) before any palette
/// allocation or pose sampling happens.
pub(crate) fn check_skinned_batch_need(instances: usize, bones: usize) -> Result<(), String> {
    let bones_u32 = u32::try_from(bones)
        .map_err(|_| format!("skinned batch: {bones} bones do not fit u32"))?;
    if bones == 0 || bones > gwe_render::SKIN_MAX_BONES {
        return Err(format!(
            "skinned batch: {bones} bones, the limit is {}",
            gwe_render::SKIN_MAX_BONES
        ));
    }
    gwe_render::skinned::skin_batch_bytes(instances, bones_u32)
        .map(|_| ())
        .map_err(|e| {
            format!(
                "{e} ({} instances requested, {bones} bones, at most {} poses fit)",
                instances,
                max_skinned_batch_instances(bones)
            )
        })
}

/// Upper-body bone mask of `profile` over the model's OMF partitions
/// (plan 57 L3), cached per `(skeleton, OMF, profile)` and shared by every
/// actor (plan 63/W8).
fn layer_mask_for(
    cache: &mut LayerMaskCache,
    model: &NpcModel,
    profile: LayerProfile,
) -> Arc<LayerMask> {
    cache.get_or_build(&model.skeleton, model.sm_params.as_ref(), profile)
}

/// A dense combat mirror is enough for unselected actors. Keep skeletons and
/// animation state out of the all-slot pass, including the first publication.
#[derive(Clone, Copy, Default)]
struct Pulse {
    death_tick: u64,
    shot_tick: Option<u64>,
    key: Option<(u32, u32)>,
    hp: f32,
    ammo: u32,
    alive: bool,
    fire: f32,
    hit: f32,
}

impl Pulse {
    fn observe(&mut self, agent: &crate::world_view::AgentView, dt: f32, tick_dt: f32) {
        let new_death = !agent.alive && (self.alive || self.key != Some(agent.identity));
        if self.key != Some(agent.identity) {
            *self = Self { key: Some(agent.identity), ..Self::default() };
        } else if self.alive && agent.alive {
            if agent.last_shot_tick.is_none() && agent.ammo < self.ammo {
                self.fire = FIRE_PULSE;
                self.shot_tick = Some(agent.pair.curr.tick);
            }
            if agent.hp + 0.5 < self.hp { self.hit = HIT_PULSE; }
        }
        if new_death {
            self.death_tick = if agent.death_age == u32::MAX {
                u64::MAX
            } else {
                agent.pair.curr.tick.saturating_sub(u64::from(agent.death_age))
            };
        }
        self.hp = agent.hp;
        self.ammo = agent.ammo;
        self.alive = agent.alive;
        if let Some(start) = agent.last_shot_tick {
            let age = agent.pair.curr.tick.checked_sub(start).map(|t| t as f32 * tick_dt);
            self.fire = age.map_or(0.0, |s| (FIRE_PULSE - s).max(0.0));
            self.shot_tick = age.map(|_| start);
        }
        if agent.downed || !agent.alive {
            self.fire = 0.0;
            self.shot_tick = None;
            self.hit = 0.0;
        }
        if agent.last_shot_tick.is_none() { self.fire = (self.fire - dt).max(0.0); }
        self.hit = (self.hit - dt).max(0.0);
    }
}

fn wounded_target<'a>(
    agent: &crate::world_view::AgentView,
    clip: Option<&'a gwe_anim::AnimationClip>,
    seconds: f32,
    yaw: f32,
) -> Option<cover::Target<'a>> {
    let clip = clip?;
    (agent.alive && agent.downed).then(|| cover::Target {
        clip,
        time: (seconds * clip.speed).rem_euclid(clip.duration),
        hold: true,
        since_tick: 0,
        yaw,
    })
}

/// Inputs shared by frames that consume the same immutable publication.
/// Keep no Arc or Weak here: the owner must be able to recycle its buffers.
#[derive(Default)]
struct NpcInputs {
    // A tick can be republished. Compare the epoch, publication sequence
    // and capture instant instead of the tick or the address of a recycled slot.
    version: Option<(u64, u64, Instant, u32)>,
    local_len: usize,
    last_tick: u64,
    pulses: Vec<Pulse>,
    positions: Vec<(usize, Vec3)>,
}

impl NpcInputs {
    /// Returns true if both positions and combat mirrors need a refresh.
    /// The caller always appends the current network actors afterwards.
    fn refresh(&mut self, world: Option<&WorldView>) -> bool {
        let version = world.and_then(|view| {
            let h = view.header();
            Some((h.epoch, h.seq, view.captured_at()?, h.alpha.to_bits()))
        });
        if version.is_some() && self.version == version {
            self.positions.truncate(self.local_len);
            return false;
        }
        let _zone = gwe_profiler::zone!("npc/positions/local");
        if self.version.map(|v| v.0) != version.map(|v| v.0) {
            self.pulses.clear();
        }
        let dt = world.map_or(0.0, |w| {
            let h = w.header();
            self.pulses.resize(h.slots, Pulse::default());
            let ticks = h.tick.saturating_sub(self.last_tick);
            self.last_tick = h.tick;
            (ticks as f32 * h.dt).min(MAX_PULSE_DECAY)
        });
        let tick_dt = world.map_or(0., |w| w.header().dt);
        let alpha = world.map_or(1., |w| w.header().alpha);
        let position = |agent: &crate::world_view::AgentView| {
            if let Some(pos) = agent.capsule {
                if pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite() {
                    // Match the root interpolation of rendered_frame in the
                    // same pass as the combat mirrors. Keep the actual capsule
                    // for first publication, teleports and missing history.
                    let mut feet = Vec3::new(pos.x, pos.y - CAPSULE_CENTER, pos.z);
                    let pair = &agent.pair;
                    if alpha < 1. && !agent.history_reset && pair.prev.tick < pair.curr.tick {
                        let shift = Vec3::Y * CAPSULE_CENTER;
                        let prev = capsule_center(&pair.prev) - shift;
                        let curr = capsule_center(&pair.curr) - shift;
                        if prev.is_finite() && curr.is_finite() {
                            feet = prev.lerp(curr, alpha);
                        }
                    }
                    return Some((agent.index as usize, feet));
                }
            }
            None
        };
        let agents = world.map_or(&[][..], WorldView::agents);
        // Publications are ordered by slot with missing entries removed.
        // Equal lengths therefore give a one-to-one mapping. Preserve order
        // through parallel writes and compact missing capsules only at join.
        if agents.len() >= 24_000 && agents.len() == self.pulses.len()
            && rayon::current_num_threads() >= 4
        {
            let _z = gwe_profiler::zone!("npc/positions/dense");
            self.positions.resize(agents.len(), (usize::MAX, Vec3::ZERO));
            // Publish independent blocks without a recursive join tree.
            // Keep the first block on the caller, outside the shared pool.
            let fill = |rows: &mut [(usize, Vec3)], pulses: &mut [Pulse],
                        agents: &[crate::world_view::AgentView]| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/npc/positions");
                for ((row, pulse), agent) in rows.iter_mut().zip(pulses).zip(agents) {
                    pulse.observe(agent, dt, tick_dt);
                    *row = position(agent).unwrap_or((usize::MAX, Vec3::ZERO));
                }
            };
            let mut chunks = self.positions.chunks_mut(1024)
                .zip(self.pulses.chunks_mut(1024))
                .zip(agents.chunks(1024));
            let ((rows, pulses), agents) = chunks.next().expect("dense publication");
            rayon::in_place_scope(|scope| {
                for ((rows, pulses), agents) in chunks {
                    scope.spawn(move |_| fill(rows, pulses, agents));
                }
                fill(rows, pulses, agents);
            });
            self.positions.retain(|row| row.0 != usize::MAX);
        } else {
            self.positions.clear();
            for agent in agents {
                self.pulses[agent.index as usize].observe(agent, dt, tick_dt);
                if let Some(row) = position(agent) {
                    self.positions.push(row);
                }
            }
        }
        self.local_len = self.positions.len();
        self.version = version;
        true
    }
}

/// Sim-driven skinned NPC renderer (owns the loaded model + actor states).
pub struct SimNpcView {
    pub(crate) model: NpcModel,
    /// `true` when the model's own DDS textures were loaded (neutral tints).
    own_texture: bool,
    max_instances: usize,
    /// Per-agent animation state (grows with the simulation agent count).
    states: Vec<Option<Box<SimActor>>>,
    inputs: NpcInputs,
    /// Active camera volumes and per-camera batches of visible candidates.
    volumes: Vec<SimCull>,
    classified: Vec<CameraPart>,
    /// Reused scratch: nearest visible `(distance_sq, agent)` pairs.
    candidates: PoseQueues,
    /// Agents selected for rendering this frame (nearest first).
    selected: Vec<usize>,
    /// Skinning palettes, one reusable `Vec<Mat4>` per render slot.
    palettes: Vec<Vec<Mat4>>,
    stance: stance::Batch,
    ragdoll_rig: Option<crate::moving_prop::ragdolls::Rig>,
    override_palettes: Vec<(usize, Vec<Mat4>)>,
    weapons: Option<weapons::Weapons>,
    /// Reusable model matrices of the selected agents.
    models: Vec<Mat4>,
    /// Last selection / cull result.
    last_select: SelectStats,
    /// Last culling distance used (for the report).
    last_distance: f32,
    elapsed: f32,
    placed: bool,
    updates: u64,
    last_sample_ms: f64,
    sample_ms_sum: f64,
    upload_ms_sum: f64,
    rendered_sum: u64,
    distance_sum: u64,
    frustum_sum: u64,
    /// State transitions since attach per state (index = `AnimState::index`).
    transitions: [u64; AnimState::COUNT],
    /// Selected agent count per current animation state (last update).
    /// Selected agent count per current animation state (last update).
    frame_states: [u32; AnimState::COUNT],
    /// Reused rendered pose per selected slot (plan 57 T1).
    render_poses: Vec<SimPose>,
    dirty_slots: Vec<usize>,
    /// Minimum actual speed (m/s) at which the walk clip leaves the stride
    /// clamp floor (`v_ref * MIN_STRIDE_RATE`); below it the actor stands.
    walk_min_speed: f32,
    /// Layer profile of the simulation actors (plan 57 L3):
    /// [`LayerProfile::UPPER_BODY`] by default for `--sim`, switchable to
    /// [`LayerProfile::LEGACY`] with [`Self::set_layer_profile`].
    layer_profile: LayerProfile,
    /// Upper-body bone mask of `layer_profile` over the model OMF partitions;
    /// shared by every actor (plan 63/W8).
    layer_mask: Arc<LayerMask>,
    /// Immutable masks keyed by `(skeleton, OMF, profile)` (plan 63/W8).
    mask_cache: LayerMaskCache,
}

impl SimNpcView {
    /// Loads the hero model (mesh + skeleton + idle/run clips) once.
    pub fn load(root_path: &str, max_instances: usize) -> Result<Self, String> {
        Self::load_equipped(root_path, max_instances, crate::world_view::live_npc_grip_enabled())
    }

    pub fn load_equipped(root_path: &str, max_instances: usize, equipped: bool) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        let own_texture = model.has_own_texture();
        let walk_vref = model
            .library
            .locomotion_profile()
            .v_ref(AnimState::Walk)
            .unwrap_or(WALK_STRIDE_SPEED);
        let walk_min_speed = (walk_vref * MIN_STRIDE_RATE).max(0.05);
        // Plan 63/G4: the requested render limit is validated against the
        // skinned batch storage limits before any per-instance palette buffer
        // is created. `palettes` grows lazily to the actually selected count
        // instead of reserving `max_instances` slots up front.
        if max_instances > 0 {
            check_skinned_batch_need(max_instances, model.skeleton.bone_count()).map_err(
                |e| {
                    format!(
                        "sim render limit {max_instances} rejected: {e}"
                    )
                },
            )?;
        }
        let layer_profile = LayerProfile::UPPER_BODY;
        let mut mask_cache = LayerMaskCache::new();
        let layer_mask = layer_mask_for(&mut mask_cache, &model, layer_profile);
        let ragdoll_rig = crate::moving_prop::ragdolls::Rig::new(&model.skeleton);
        let weapons = if equipped {
            check_skinned_batch_need(max_instances, model.skeleton.bone_count() + 2)?;
            let root = gwe_assets::AssetRoot::open(root_path).map_err(|e| e.to_string())?;
            Some(weapons::Weapons::new(root, &model.skeleton)?)
        } else {
            None
        };
        Ok(Self {
            model,
            own_texture,
            max_instances,
            states: Vec::new(),
            inputs: NpcInputs::default(),
            volumes: Vec::new(),
            classified: Vec::new(),
            candidates: PoseQueues::default(),
            selected: Vec::new(),
            palettes: Vec::new(),
            stance: Default::default(),
            ragdoll_rig,
            override_palettes: Vec::new(),
            weapons,
            models: Vec::new(),
            last_select: SelectStats::default(),
            last_distance: DEFAULT_CULL_DISTANCE,
            elapsed: 0.0,
            placed: false,
            updates: 0,
            last_sample_ms: 0.0,
            sample_ms_sum: 0.0,
            upload_ms_sum: 0.0,
            rendered_sum: 0,
            distance_sum: 0,
            frustum_sum: 0,
            transitions: [0; AnimState::COUNT],
            frame_states: [0; AnimState::COUNT],
            render_poses: Vec::new(),
            dirty_slots: Vec::new(),
            walk_min_speed,
            layer_profile,
            layer_mask,
            mask_cache,
        })
    }

    /// Layer profile of the simulation actors (plan 57 L3).
    pub fn layer_profile(&self) -> LayerProfile {
        self.layer_profile
    }

    /// Switches the layer profile of every simulation actor (plan 57 L3).
    /// [`LayerProfile::UPPER_BODY`] (the default) runs the upper-body overlay
    /// over the base locomotion layer; [`LayerProfile::LEGACY`] reproduces the
    /// previous single-clip playback. The actors' players are rebuilt and the
    /// current phase is dropped (a switch is a debug/rollback action).
    pub fn set_layer_profile(&mut self, profile: LayerProfile) {
        if profile.enabled == self.layer_profile.enabled {
            return;
        }
        self.inputs.version = None; // Rebuilt actors need fresh combat mirrors.
        self.layer_profile = profile;
        self.render_poses.clear();
        self.layer_mask = layer_mask_for(&mut self.mask_cache, &self.model, profile);
        // Plan 63/W8: drop the superseded mask versions once no actor holds
        // them (the actors are rebuilt below with the shared new mask).
        self.mask_cache.retain_profile(profile);
        self.states.clear();
        self.selected.clear();
        self.inputs.pulses.clear();
    }

    /// Number of bones owned by the upper-body layer (`0` in legacy mode).
    pub fn layer_mask_bones(&self) -> usize {
        self.layer_mask.len()
    }

    /// Number of masks built by the shared mask cache (plan 63/W8 test
    /// counter: proportional to the unique `(skeleton, OMF, profile)`
    /// combinations, never to the actor count).
    #[allow(dead_code)]
    pub fn layer_mask_builds(&self) -> u64 {
        self.mask_cache.builds()
    }

    /// Number of skeleton name lookups performed while building masks
    /// (plan 63/W8: independent of the actor count).
    #[allow(dead_code)]
    pub fn layer_mask_name_lookups(&self) -> u64 {
        self.mask_cache.name_lookups()
    }

    /// Number of cached masks currently held (old profiles are released on
    /// [`Self::set_layer_profile`]).
    pub fn layer_mask_cache_len(&self) -> usize {
        self.mask_cache.len()
    }

    /// Configured render limit (`--sim-render`).
    pub fn max_instances(&self) -> usize {
        self.max_instances
    }

    /// Number of per-slot palette buffers currently materialised (grows with
    /// the actually selected count, not with the configured limit).
    pub fn palette_slots(&self) -> usize {
        self.palettes.len()
    }

    /// Number of directional locomotion cycles loaded in the library.
    pub fn directional_gait_count(&self) -> usize {
        let lib = &self.model.library;
        let mut n = 0;
        for gait in gwe_anim::LocomotionGait::ALL {
            for dir in LocomotionDirection::ALL {
                if lib.directional_clip(gait, dir).is_some() {
                    n += 1;
                }
            }
        }
        n
    }

    pub fn report(&self) -> &[String] {
        self.model.report()
    }

    /// Agents rendered by the last [`SimNpcView::update`] (`0` before it).
    pub fn rendered_last(&self) -> u32 {
        self.last_select.visible as u32
    }

    pub(crate) fn selection_last(&self) -> &SelectStats {
        &self.last_select
    }

    /// Agent indices the character pass selected for rendering this frame
    /// (nearest first, after distance / frustum culling and the model
    /// budget; remote players are appended after the local agents). The
    /// cutaway selection only targets these models (plan 97 T2).
    pub fn rendered_agents(&self) -> &[usize] {
        &self.selected
    }

    pub fn idle_clip_name(&self) -> &str {
        self.model.library.clip_name(AnimState::Idle)
    }

    pub fn run_clip_name(&self) -> &str {
        self.model.library.clip_name(AnimState::Run)
    }

    pub fn avg_sample_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.sample_ms_sum / self.updates as f64
        }
    }

    pub fn avg_upload_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.upload_ms_sum / self.updates as f64
        }
    }

    pub fn avg_prep_ms(&self) -> f64 {
        self.avg_sample_ms() + self.avg_upload_ms()
    }

    /// Uploads the skinned mesh + texture (the same hero mesh the decorative
    /// system uses). Call once after the renderer is created.
    pub fn attach(
        &mut self,
        renderer: &mut Renderer,
        level_texture: Option<&WorldTexture>,
        report: &mut Vec<String>,
        cancel: &crate::startup::Cancel,
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("sim/npc_attach");
        cancel.check()?;
        if let Some(weapons) = &mut self.weapons {
            self.model.mesh.bone_count = (self.model.skeleton.bone_count() + 2) as u32;
            let first_bit = self.model.outfits.set_palette_size(self.model.mesh.bone_count);
            weapons.attach(first_bit);
        }
        let (note, texture) = self.model.resolve_texture(level_texture);
        report.push(format!("sim npc texture: {note}"));
        let mut mask = 1;
        let mut stats = renderer
            .set_skinned_mesh(self.model.outfits.face.as_ref().map_or(&self.model.mesh, |p| &p.0), &texture)
            .map_err(|e| format!("set_skinned_mesh: {e}"))?;
        if let Some((_, face)) = &self.model.outfits.face {
            let bit = 1u64 << 63;
            match renderer.add_skinned_part(bit, &face.mesh, &face.texture, gwe_render::SkinnedMaterial::opaque()) {
                Ok(()) => {
                    mask |= bit;
                    report.push(format!("sim npc face: {}", face.path));
                }
                Err(e) => {
                    // Tight crowd budgets must keep the original whole mesh.
                    report.push(format!("sim npc face fallback: {e}"));
                    stats = renderer.set_skinned_mesh(&self.model.mesh, &texture)
                        .map_err(|e| format!("set_skinned_mesh: {e}"))?;
                }
            }
        }
        self.model.outfits.attach(renderer, report, cancel, mask)?;
        report.push(format!(
            "sim npc mesh uploaded: {} vertices ({} bones), {} indices ({} triangles), texture {}x{}",
            stats.vertices,
            stats.bones,
            stats.indices,
            stats.triangles,
            stats.texture_width,
            stats.texture_height
        ));
        self.placed = true;
        Ok(())
    }

    pub(crate) fn take_grip_capture(&mut self) -> Option<String> {
        self.weapons.as_mut()?.capture.take()
    }

    /// Update the diagnostic eye before world, foliage and NPC visibility.
    pub(crate) fn follow_live_weapon(&mut self, world: &WorldView, renderer: &mut Renderer) {
        if let Some(weapons) = &mut self.weapons {
            if !weapons.inspect { return; }
            let eye = SimCull::from_primary(renderer, 0.0).eye;
            weapons.camera(world, eye, renderer);
        }
    }

    pub(crate) fn exchange_ground(&mut self, contacts: stance::Contacts) {
        self.stance.contacts = contacts;
        self.stance.pending = Default::default();
    }

    pub(crate) fn ground_requests(&self) -> stance::Requests {
        self.stance.pending
    }

    /// Render NPCs from the owner's publication or the network replica. Remote
    /// players follow the NPC slots and share their animation state, visibility
    /// selection and skinned batch.
    /// `alpha` (`0..=1`, [`crate::sim_app::SimRuntime::alpha`]) interpolates
    /// the two completed simulation snapshots of every agent (root position,
    /// yaw by the short arc, clip phase across the cycle boundary; plan 57
    /// T1). Remote players use the network representation time (`dt`).
    pub fn update_with_remote(
        &mut self,
        dt: f32,
        sim: Option<&WorldView>,
        ground: Option<&dyn gwe_physics::PhysicsWorld>,
        ragdolls: Option<&crate::moving_prop::ragdolls::Ragdolls>,
        remote: &[RemotePlayerView],
        cull: SimCull,
        renderer: &mut Renderer,
    ) -> Result<SimNpcFrameStats, String> {
        let _z = gwe_profiler::zone!("sim/npc_update");
        if !self.placed {
            return Ok(SimNpcFrameStats::default());
        }
        if let Some(weapons) = &mut self.weapons {
            weapons.publish(renderer);
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let alpha = sim.map_or(1.0, |view| view.header().alpha);
        self.elapsed += dt;
        self.last_distance = cull.max_distance;

        // --- collect agent positions ---------------------------------------
        let positions_zone = gwe_profiler::zone!("npc/positions");
        let n = sim.map_or(0, |sim| sim.header().slots);
        let total = n + remote.len();
        self.states.resize_with(total, || None);
        self.inputs.refresh(sim);
        for (k, actor) in remote.iter().enumerate() {
            let index = n + k;
            let feet = Vec3::from_array(actor.position);
            if feet.is_finite() {
                self.inputs.positions.push((index, feet));
            }
        }

        // --- distance + frustum cull, nearest-first limit ------------------
        drop(positions_zone);
        let select_zone = gwe_profiler::zone!("npc/select");
        let mut select = SelectStats::default();
        self.candidates.used = 0;
        let settings = renderer.shadows();
        let primary_size = renderer.primary_size();
        self.volumes.clear();
        let mut primary = None;
        // Cameras first for very small K. Primary statistics still refer
        // solely to the Primary cone, while selected counts distinct poses.
        for (i, view) in renderer.views().iter().enumerate() {
            if !renderer.view_active(i) {
                continue;
            }
            let (w, h) = view.render_size(primary_size);
            let volume = SimCull::from_view(
                &view.camera, w as f32 / h as f32, cull.max_distance, cull.radius,
            );
            if view.id == ViewId::PRIMARY {
                primary = Some(self.volumes.len());
            }
            self.volumes.push(volume);
        }
        let views = classify_views(&self.inputs.positions, &self.volumes, &mut self.classified);
        for (i, parts) in views.enumerate() {
            let stats = select_camera(parts, self.max_instances, self.candidates.next());
            if primary == Some(i) {
                select = stats;
            }
        }
        let cameras = self.candidates.used;
        // A full camera list already guarantees K unique poses. The
        // renderer tests those poses against every active cascade anyway.
        let full = self.candidates.lists[..cameras]
            .iter().any(|list| list.len() >= self.max_instances);
        if settings.enabled && !full {
            let sun = Vec3::from_array(renderer.environment().sun_dir);
            for (i, view) in renderer.views().iter().enumerate() {
                if !renderer.view_active(i) {
                    continue;
                }
                let (w, h) = view.render_size(primary_size);
                let lights = gwe_render::compute_shadow_cascades(
                    &view.camera, w as f32 / h as f32, sun, settings,
                );
                for light in lights.cascades.iter().take(lights.count as usize) {
                    self.candidates.casters(
                        &self.inputs.positions, light.view_proj, view.camera.position, self.max_instances,
                    );
                }
            }
        }
        self.candidates.merge(total, self.max_instances, cameras, &mut self.selected);
        select.visible = self.selected.len();
        drop(select_zone);
        // Plan 63/G4: validate the storage-buffer need of the actually
        // selected count before any pose is sampled or a palette grows. On
        // rejection publish an empty batch generation (no stale matrices,
        // palettes, index count or shadow casters) with diagnostics.
        let bone_count = self.model.skeleton.bone_count();
        if let Err(e) = check_skinned_batch_need(select.visible, bone_count) {
            // State processing below is skipped on rejection.
            self.inputs.version = None;
            let rejected = select.visible;
            select.visible = 0;
            self.selected.clear();
            self.last_select = select;
            self.models.clear();
            self.render_poses.clear();
            self.palettes.clear();
            self.frame_states = [0; AnimState::COUNT];
            let t_upload = Instant::now();
            renderer
                .set_skinned_batch(&[])
                .map_err(|e2| format!("set_skinned_batch(empty): {e2}"))?;
            let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;
            self.last_sample_ms = 0.0;
            log::warn!(
                "sim npcs: batch of {rejected} selected poses ({bone_count} bones) rejected before sampling: {e}; published an empty generation"
            );
            self.record_frame(select, 0, 0.0, upload_ms);
            return Err(format!(
                "sim npcs: batch of {rejected} selected poses ({bone_count} bones) rejected: {e}"
            ));
        }
        self.last_select = select;
        debug_assert_eq!(self.selected.len(), select.visible);

        // --- state from the simulation positions + combat signals ----------
        let t_sample = Instant::now();
        self.frame_states = [0; AnimState::COUNT];
        let state_zone = gwe_profiler::zone!("npc/state");
        {
            let lib = &self.model.library;
            let states = &mut self.states;
            let selected = &self.selected;
            let transitions = &mut self.transitions;
            let frame_states = &mut self.frame_states;
            let walk_min_speed = self.walk_min_speed;
            let combat = sim.is_some_and(|sim| sim.header().combat);
            for &agent in selected.iter() {
                // Selection only visits entries with finite feet positions.
                let local = sim.filter(|_| agent < n);
                let key = local.map(|s| (s.header().epoch, self.inputs.pulses[agent].key.unwrap()));
                let remote_key = agent.checked_sub(n).map(|k| {
                    let view = &remote[k];
                    (view.peer.raw(), view.flags >> 2)
                });
                let slot = &mut states[agent];
                let build = || {
                    let mut a = SimActor::with_mask(
                        agent, self.own_texture, lib, self.layer_profile, Arc::clone(&self.layer_mask),
                    );
                    a.source = key;
                    a.remote_key = remote_key;
                    a
                };
                if slot.as_ref().is_some_and(|s| s.source != key || s.remote_key != remote_key) {
                    *slot.as_deref_mut().unwrap() = build();
                }
                let actor = slot.get_or_insert_with(|| Box::new(build()));
                if let Some(sim) = local {
                    let view = sim.agent(agent).expect("selected from this publication");
                    let pulse = self.inputs.pulses[agent];
                    let pair = &view.pair;
                    if actor.motion_epoch != pair.epoch {
                        actor.cover = None;
                    }
                    // --- combat signals of the sim (`--combat`) --------------
                    // The hp/ammo deltas and the pulse timers were refreshed
                    // for every agent above; only the state machine consumes
                    // them here. Damage and death also exist without combat AI.
                    let alive = view.alive;
                    // The fire direction is held until the pulse ends: losing
                    // the target mid-burst keeps the aim overlay (plan 57 L5).
                    let aiming = combat && (view.aiming || pulse.fire > 0.0);
                    let reloading = view.reload_window.is_some();
                    // Walk <-> Run hysteresis around the thresholds; start and
                    // stop use the short-filtered ACTUAL speed of the motion
                    // tracker (a blocked agent reaches ~0 and stands, plan 57
                    // L2), while the intent ramp stays separate in the sim.
                    let run_now = matches!(
                        actor.sm.state(),
                        AnimState::Run | AnimState::RunAim
                    );
                    let sig = AnimSignals {
                        speed: finite_nonneg(pair.actual_speed),
                        grounded: view.grounded,
                        // A client pair can span skipped server snapshots.
                        // Use the velocity of the current tick at the apex.
                        falling: !view.swimming && view.vertical_speed.is_finite()
                            && view.vertical_speed < -0.05,
                        aiming,
                        firing: pulse.fire > 0.0 && !reloading,
                        reloading,
                        hit_recent: pulse.hit > 0.0,
                        dead: !alive,
                        move_speed: walk_min_speed,
                        walk_speed: if run_now {
                            RUN_EXIT_SPEED
                        } else {
                            RUN_ENTER_SPEED
                        },
                        ..Default::default()
                    };
                    let before_transitions = actor.sm.transitions();
                    actor.shot_tick = pulse.shot_tick;
                    actor.air_since_tick = view.air_since_tick;
                    actor.advance_published(
                        lib, pair, &sig, sim.header().dt, pulse.death_tick, view.reload_window,
                    );
                    let after_transitions = actor.sm.transitions();
                    if after_transitions > before_transitions {
                        transitions[actor.sm.state().index()] +=
                            after_transitions - before_transitions;
                    }
                } else {
                    // Remote network player actor (wave 22B): the interpolated
                    // view already carries the model yaw, speed and alive flag;
                    // its representation time is the network frame delta.
                    let view = &remote[agent - n];
                    let remote = view.actor_view();
                    let r_speed = if remote.speed.is_finite() && view.extrapolated_ms < MAX_EXTRAPOLATION_MS {
                        remote.speed.clamp(0., EXTRAP_MAX_SPEED)
                    } else {
                        0.0
                    };
                    let run_now = matches!(
                        actor.sm.state(),
                        AnimState::Run | AnimState::RunAim
                    );
                    let sig = AnimSignals {
                        speed: r_speed,
                        grounded: view.grounded,
                        aiming: false,
                        firing: false,
                        reloading: false,
                        hit_recent: false,
                        dead: !remote.alive,
                        move_speed: walk_min_speed,
                        walk_speed: if run_now {
                            RUN_EXIT_SPEED
                        } else {
                            RUN_ENTER_SPEED
                        },
                        ..Default::default()
                    };
                    let before_transitions = actor.sm.transitions();
                    // Remote player: no local path tracker, the network speed
                    // is the achieved speed and the feet delta of this frame
                    // gives the travel direction in the body frame (plan 57
                    // L5: strafing / backpedalling with a steady yaw).
                    let prev_feet = if actor.primed {
                        actor.curr_frame.feet
                    } else {
                        remote.feet
                    };
                    let feet = if remote.feet.is_finite() {
                        remote.feet
                    } else {
                        Vec3::ZERO
                    };
                    let yaw = if remote.yaw.is_finite() { remote.yaw } else { 0.0 };
                    actor.yaw = yaw;
                    // A tiny correction after culling or stalled extrapolation
                    // may pass the speed gate. Re-anchor before taking a step.
                    let contact = remote_contact(
                        self.updates, view.grounded, remote.alive, view.extrapolated_ms, remote.feet,
                    );
                    let continuous = remote_continuous(actor.remote_ground_frame, contact);
                    // Preserve the arc across packet corners instead of taking
                    // a chord between render frames. A correction cannot replay
                    // distance already consumed during extrapolation.
                    let delta = view.ground_m - actor.remote_ground_m;
                    let step = remote_step(Vec3::ZERO, Vec3::X * delta.max(0.) as f32, dt, continuous);
                    if !continuous || delta >= 0. || delta < -f64::from(EXTRAP_MAX_SPEED * MAX_EXTRAPOLATION_MS / 1000.) {
                        actor.remote_ground_m = view.ground_m;
                    }
                    actor.remote_ground_frame = contact;
                    actor.update_direction(lib, dt, step, prev_feet, feet);
                    // The interpolator owns the incoming gait clock. Advance
                    // transitions and non-gait clips in real time, then sample
                    // the authoritative phase without replaying contacts.
                    let stride = if view.gait_phase.is_some() { 0.0 } else { step };
                    let _ = actor.sm.update_with_step(lib, &sig, dt, stride);
                    if let Some(phase) = view.gait_phase {
                        actor.sm.sync_gait_phase(lib, phase);
                    }
                    let after_transitions = actor.sm.transitions();
                    if after_transitions > before_transitions {
                        transitions[actor.sm.state().index()] +=
                            after_transitions - before_transitions;
                    }
                    let pose = capture_pose(&actor.sm, lib);
                    let frame = SimActorFrame { feet, yaw, pose };
                    if !actor.primed {
                        actor.primed = true;
                        actor.prev_frame = frame;
                        actor.curr_frame = frame;
                    } else {
                        actor.prev_frame = actor.curr_frame;
                        actor.curr_frame = frame;
                    }
                    actor.actual_speed = r_speed;
                    actor.intent_speed = r_speed;
                    actor.anim_tick = sim.map_or(0, |s| s.header().tick);
                }
                frame_states[actor.sm.state().index()] += 1;
            }
        }
        let count = self.selected.len();
        if count == 0 {
            // Nothing visible: disable the skinned batch (mesh stays uploaded).
            let t_upload = Instant::now();
            renderer
                .set_skinned_batch(&[])
                .map_err(|e| format!("set_skinned_batch: {e}"))?;
            let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;
            self.last_sample_ms = t_sample.elapsed().as_secs_f64() * 1000.0;
            self.record_frame(select, 0, self.last_sample_ms, upload_ms);
            return Ok(SimNpcFrameStats {
                count: 0,
                total_agents: select.total,
                in_cone: select.in_cone,
                culled_distance: select.culled_distance,
                culled_frustum: select.culled_frustum,
                draw_calls: 0,
                sample_ms: self.last_sample_ms,
                upload_ms,
            });
        }

        drop(state_zone);
        let poses_zone = gwe_profiler::zone!("npc/poses");
        // --- rendered frames of the selected actors (plan 57 T1) -----------
        let lib = &self.model.library;
        self.models.clear();
        self.render_poses.truncate(count);
        self.models.reserve(count);
        self.render_poses.reserve(count - self.render_poses.len());
        self.dirty_slots.clear();
        {
            let states = &self.states;
            let selected = &self.selected;
            let models = &mut self.models;
            let render_poses = &mut self.render_poses;
            for &agent in selected.iter() {
                let a = states[agent].as_deref().expect("selected pose");
                let frame = if agent < n {
                    // Simulation agent: interpolate the two completed
                    // snapshots with the shared alpha (root, yaw short arc,
                    // clip phase across the cycle boundary).
                    a.rendered_frame(lib, alpha)
                } else {
                    // Remote player: the actor view is already at the network
                    // representation time (current frame of its pair).
                    a.curr_frame
                };
                models.push(
                    Mat4::from_translation(frame.feet) * Mat4::from_rotation_y(frame.yaw),
                );
                cache_pose(render_poses, models.len() - 1, frame.pose, &mut self.dirty_slots);
            }
        }

        drop(poses_zone);
        // --- skinning batch ------------------------------------------------
        if self.palettes.len() < count {
            self.palettes.resize_with(count, Vec::new);
        }
        for p in self.palettes.iter_mut().take(count) {
            if p.len() != bone_count {
                p.resize(bone_count, Mat4::IDENTITY);
            }
        }
        if let Some(weapons) = &mut self.weapons {
            let skeleton = &self.model.skeleton;
            weapons.prepare(sim, &self.selected);
            weapons.sample(sim, &self.selected, skeleton, self.layer_mask.weights(),
                &mut self.render_poses, &mut self.palettes, lib);
        } else if !self.dirty_slots.is_empty() {
            let _zs = gwe_profiler::zone!("sim/npc_sample_batch");
            let lib = &self.model.library;
            let skeleton = &self.model.skeleton;
            with_changed_slots(&self.dirty_slots, &mut self.render_poses, &mut self.palettes,
                |views, out| sample_layered_skinning_batch(lib, skeleton, self.layer_mask.weights(), views, out));
        }
        self.stance.apply(
            self.weapons.as_ref(),
            sim,
            ground,
            self.updates,
            dt,
            cull.eye,
            |feet| {
                self.volumes
                    .iter()
                    .any(|view| view.classify(feet + Vec3::Y * CHEST_HEIGHT) == CullClass::Visible)
            },
            &self.selected,
            &self.models,
            &self.render_poses,
            &self.palettes,
            &self.model.skeleton,
            &self.model.library,
            self.layer_mask.weights(),
        );
        let mut override_count = 0;
        if let Some(sim) = sim {
            let mut scratch = gwe_anim::LocalPose::new();
            let skeleton = &self.model.skeleton;
            for (i, &slot) in self.selected.iter().enumerate() {
                let Some(agent) = sim.agent(slot) else { continue };
                let actor = self.states[slot].as_deref_mut().expect("selected pose");
                if agent.alive {
                    let pulse = self.inputs.pulses[slot];
                    let base_yaw = if alpha < 1.0 {
                        lerp_angle(actor.prev_frame.yaw, actor.curr_frame.yaw, alpha)
                    } else {
                        actor.curr_frame.yaw
                    };
                    let tick = agent.pair.curr.tick;
                    let elapsed = |start| {
                        (tick.saturating_sub(start) as f32 + alpha - 1.0).max(0.0)
                            * sim.header().dt
                    };
                    let target = if agent.downed {
                        wounded_target(agent, self.model.wounded.as_ref(), elapsed(0), base_yaw)
                    } else {
                        agent.cover_pose
                            .filter(|_| agent.grounded && !agent.swimming && pulse.hit == 0.0)
                            .and_then(|pose| {
                                let clips = self.model.cover_clips(pose.profile)?;
                                let shot = pulse.shot_tick.filter(|&at| at >= pose.since_tick).map(elapsed);
                                let reload = agent.reload_window.map(|(start, _)| elapsed(start));
                                let (clip, time) = clips.sample(elapsed(pose.since_tick), reload, shot);
                                Some(cover::Target {
                                    clip,
                                    time,
                                    hold: clip.name == pose.profile.motions().hold,
                                    since_tick: pose.since_tick,
                                    yaw: pose.yaw,
                                })
                            })
                    };
                    if actor.cover.as_ref().is_some_and(|state| {
                        state.last_frame.checked_add(1) != Some(self.updates)
                    }) {
                        actor.cover = None;
                    }
                    if target.is_none() && actor.cover.is_none() {
                        continue;
                    }
                    let state = actor.cover.get_or_insert_with(Default::default);
                    if agent.downed && agent.history_reset {
                        if let Some(target) = target {
                            state.snap_to(target);
                        }
                    }
                    let base = self.stance.skin(i, &self.palettes[i]);
                    if !state.sample(skeleton, target, base, base_yaw, dt, &mut scratch) {
                        actor.cover = None;
                        continue;
                    }
                    state.last_frame = self.updates;
                    if self.override_palettes.len() == override_count {
                        self.override_palettes.push((i, Vec::new()));
                    }
                    let (index, palette) = &mut self.override_palettes[override_count];
                    *index = i;
                    palette.resize(bone_count, Mat4::IDENTITY);
                    gwe_anim::compute_skin_matrices(skeleton, &state.pose, palette);
                    let feet = self.models[i].w_axis.truncate();
                    self.models[i] = Mat4::from_translation(feet) * Mat4::from_rotation_y(state.yaw);
                } else {
                    actor.cover = None;
                    let (Some(ragdolls), Some(rig)) = (ragdolls, &self.ragdoll_rig) else { continue };
                    let Some(pose) = ragdolls.pose(slot, agent.identity, sim.header().tick, alpha) else {
                        continue;
                    };
                    if self.override_palettes.len() == override_count {
                        self.override_palettes.push((i, Vec::new()));
                    }
                    let (index, palette) = &mut self.override_palettes[override_count];
                    *index = i;
                    let model = self.models[i];
                    let displayed = pose.translate_model(model);
                    pose.skin(model, displayed, rig, &self.palettes[i], palette);
                    self.models[i] = displayed;
                }
                override_count += 1;
            }
        }
        self.last_sample_ms = t_sample.elapsed().as_secs_f64() * 1000.0;

        // Upload poses once, regardless of the number of views or mesh variants.
        let t_upload = Instant::now();
        {
            let states = &self.states;
            let selected = &self.selected;
            let models = &self.models;
            let palettes = &self.palettes;
            self.model.outfits.select(selected.iter().map(|&i| {
                states[i].as_deref().expect("selected pose").source.map_or(i as u64, |(_, (id, generation))| {
                    u64::from(id) | (u64::from(generation) << 32)
                })
            }));
            let mut override_skins = self.override_palettes[..override_count].iter().peekable();
            let mut skin_for = |i: usize| {
                if override_skins.peek().is_some_and(|(slot, _)| *slot == i) {
                    return (override_skins.next().unwrap().1.as_slice(), None);
                }
                (self.stance.skin(i, &palettes[i]), Some(&self.render_poses[i]))
            };
            if let Some(weapons) = &mut self.weapons {
                let skeleton = &self.model.skeleton;

                for (i, (&slot, selection)) in selected.iter().zip(&mut self.model.outfits.selection).enumerate() {
                    let (skin, view) = skin_for(i);
                    weapons.skin(i, slot, selection, sim, skeleton, skin, view);
                }
            }
            let mut skin_for = |i| match &self.weapons {
                Some(weapons) => weapons.palette(i),
                None => skin_for(i).0,
            };
            let template = SkinnedInstance {
                model: Mat4::IDENTITY,
                tint: [1.0; 4],
                skin: &[],
            };
            if count <= STACK_INSTANCES {
                let mut instances = [template; STACK_INSTANCES];
                for i in 0..count {
                    let a = states[selected[i]].as_deref().expect("selected pose");
                    instances[i] = SkinnedInstance {
                        model: models[i],
                        tint: a.tint,
                        skin: skin_for(i),
                    };
                }
                renderer
                    .set_skinned_population_limited(&instances[..count], &self.model.outfits.selection, cull.max_distance)
                    .map_err(|e| format!("set_skinned_batch: {e}"))?;
            } else {
                let mut instances: Vec<SkinnedInstance<'_>> = Vec::with_capacity(count);
                for i in 0..count {
                    let a = states[selected[i]].as_deref().expect("selected pose");
                    instances.push(SkinnedInstance {
                        model: models[i],
                        tint: a.tint,
                        skin: skin_for(i),
                    });
                }
                renderer
                    .set_skinned_population_limited(&instances, &self.model.outfits.selection, cull.max_distance)
                    .map_err(|e| format!("set_skinned_batch: {e}"))?;
            }
        }
        let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;
        self.record_frame(select, 1, self.last_sample_ms, upload_ms);
        Ok(SimNpcFrameStats {
            count,
            total_agents: select.total,
            in_cone: select.in_cone,
            culled_distance: select.culled_distance,
            culled_frustum: select.culled_frustum,
            draw_calls: 1,
            sample_ms: self.last_sample_ms,
            upload_ms,
        })
    }

    fn record_frame(
        &mut self,
        select: SelectStats,
        draw_calls: u32,
        _sample_ms: f64,
        upload_ms: f64,
    ) {
        let _ = draw_calls;
        self.updates += 1;
        self.sample_ms_sum += self.last_sample_ms;
        self.upload_ms_sum += upload_ms;
        self.rendered_sum += select.visible as u64;
        self.distance_sum += select.culled_distance as u64;
        self.frustum_sum += select.culled_frustum as u64;
        if self.updates % STATE_LOG_FRAMES == 0 {
            log::info!(
                "sim npc anim states (frame {}): {} rendered of {} agents | last frame states [{}] | transitions since attach [{}]",
                self.updates,
                self.selected.len(),
                select.total,
                state_counts_line(&self.frame_states),
                state_counts_line(&self.transitions)
            );
        }
    }

    /// Counts rendered actors inside a cone around `forward` from `eye`
    /// (`(in_cone, selected)`); used to cross-check the selected set against
    /// the Primary frustum at the current camera pose (no occlusion test).
    pub fn visible_count(&self, eye: Vec3, forward: Vec3, cos_half_fov: f32) -> (usize, usize) {
        let fwd = match forward.try_normalize() {
            Some(f) => f,
            None => return (0, self.selected.len()),
        };
        let in_cone = self
            .selected
            .iter()
            .filter(|&&agent| {
                let a = self.states[agent].as_deref().expect("selected pose");
                // Chest height above the feet.
                let p = a.curr_frame.feet + Vec3::Y * CHEST_HEIGHT;
                let d = p - eye;
                let dist_sq = d.length_squared();
                dist_sq > 0.01 && d.dot(fwd) > 0.0 && d.dot(fwd) / dist_sq.sqrt() >= cos_half_fov
            })
            .count();
        (in_cone, self.selected.len())
    }

    /// Summary lines for the run report.
    pub fn report_lines(&self) -> Vec<String> {
        let frames = self.updates.max(1) as f64;
        let s = self.last_select;
        let transitions_total: u64 = self.transitions.iter().sum();
        vec![format!(
            "sim npcs: rendered {:.1} avg (last frame {} of up to {}) of {} agents | Primary cull: {} in distance+frustum cone, {:.1} avg culled by distance (>{:.0} m), {:.1} avg outside frustum cone (radius {:.2} m) | shared skinned batch (draws by visible mesh and LOD) | anim: {} (mask {} upper bones, {} directional cycles; last frame states [{}], {} transitions since attach [{}]) clips idle='{}' run='{}' | avg CPU prep {:.3} ms/frame (sample {:.3} ms, palette+batch upload {:.3} ms over {} frames)",
            self.rendered_sum as f64 / frames,
            s.visible,
            self.max_instances,
            s.total,
            s.in_cone,
            self.distance_sum as f64 / frames,
            self.last_distance,
            self.frustum_sum as f64 / frames,
            CULL_RADIUS,
            if self.layer_profile.enabled {
                "upper-body layers"
            } else {
                "legacy single clip"
            },
            self.layer_mask.len(),
            self.directional_gait_count(),
            state_counts_line(&self.frame_states),
            transitions_total,
            state_counts_line(&self.transitions),
            self.idle_clip_name(),
            self.run_clip_name(),
            self.avg_prep_ms(),
            self.avg_sample_ms(),
            self.avg_upload_ms(),
            self.updates
        ), self.stance.report()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_contact_requires_consecutive_fresh_frames() {
        let fresh = |frame| remote_contact(frame, true, true, 0., Vec3::ZERO);
        assert!(remote_continuous(fresh(1), fresh(2)));
        assert!(!remote_continuous(fresh(1), fresh(3)));
        assert!(!remote_continuous(None, fresh(2)));
        assert!(!remote_continuous(None, None));
        for age in [MAX_EXTRAPOLATION_MS, f32::NAN, -1.] {
            assert_eq!(remote_contact(2, true, true, age, Vec3::ZERO), None);
        }
        assert_eq!(remote_contact(2, true, false, 0., Vec3::ZERO), None);
        assert_eq!(remote_contact(2, true, true, 0., Vec3::NAN), None);
    }

    #[test]
    fn remote_gait_tracks_ground_distance_not_air_or_corrections() {
        for fps in [30, 60, 120, 240] {
            let at = |i| Vec3::X * (i as f32 * 3. / fps as f32);
            let d: f32 = (0..fps)
                .map(|i| remote_step(at(i), at(i+1), 1. / fps as f32, true))
                .sum();
            assert!((d - 3.).abs() < 0.0001);
        }
        let dt = 1. / 60.;
        assert_eq!(remote_step(Vec3::ZERO, Vec3::X * 0.1, dt, false), 0.);
        assert_eq!(remote_step(Vec3::ZERO, Vec3::Y, dt, true), 0.);
        assert_eq!(remote_step(Vec3::ZERO, Vec3::ZERO, dt, true), 0.);
        assert_eq!(remote_step(Vec3::ZERO, Vec3::X * 5., dt, true), 0.);
    }

    fn select_agents(
        positions: &[(usize, Vec3)],
        cull: &SimCull,
        limit: usize,
        scratch: &mut Vec<CameraPart>,
        selected: &mut Vec<(f32, usize)>,
    ) -> SelectStats {
        let parts = classify_views(positions, std::slice::from_ref(cull), scratch).next().unwrap();
        select_camera(parts, limit, selected)
    }

    fn test_cull() -> SimCull {
        // Camera at origin looking down -Z, 60 deg vertical FOV, 16:9 aspect.
        let cam = Camera::look_at(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), 60.0);
        SimCull::from_view(&cam, 16.0 / 9.0, 100.0, 0.7)
    }

    #[test]
    fn pulses_survive_culling_but_not_reuse_or_a_world_change() {
        use crate::world_view::{AgentView, WorldViewStore};
        let mut world = WorldViewStore::new(1);
        let mut inputs = NpcInputs::default();
        let row = |hp, ammo, generation| AgentView {
            alive: true, hp, ammo, identity: (7, generation),
            ..Default::default()
        };
        let view = world.publish(1, 0., 1, |_| Some(row(10., 4, 1)));
        assert!(inputs.refresh(Some(view)));
        let view = world.publish(2, 0., 1, |_| Some(row(5., 3, 1)));
        assert!(inputs.refresh(Some(view)));
        let pulse = inputs.pulses[0];
        assert!(pulse.hit > 0. && pulse.fire > 0.);
        assert!(!inputs.refresh(Some(view)));
        assert_eq!(pulse.fire, inputs.pulses[0].fire);
        let view = world.publish(3, 0., 1, |_| Some(row(3., 1, 2)));
        inputs.refresh(Some(view));
        assert_eq!((inputs.pulses[0].fire, inputs.pulses[0].hit), (0., 0.));
        world.begin_epoch(2);
        let view = world.publish(4, 0., 1, |_| Some(row(1., 0, 2)));
        inputs.refresh(Some(view));
        assert_eq!((inputs.pulses[0].fire, inputs.pulses[0].hit), (0., 0.));
    }

    #[test]
    fn selection_interpolates_the_published_pair_without_replaying_combat() {
        use crate::world_view::{AgentView, WorldViewStore};
        let mut world = WorldViewStore::new(1);
        let mut inputs = NpcInputs::default();
        let row = |ammo| AgentView {
            alive: true,
            ammo,
            capsule: Some(gwe_physics::Vec3::new(6., CAPSULE_CENTER, 0.)),
            pair: AgentSnapshotPair {
                prev: t1_snapshot(3, 2., 0., 0.),
                curr: t1_snapshot(4, 6., 0., 0.),
                ..Default::default()
            },
            ..Default::default()
        };
        let first = world.publish(4, 0., 1, |_| Some(row(4)));
        inputs.refresh(Some(first));
        assert_eq!(inputs.positions[0].1.x, 6., "no interpolation on first publication");
        for (alpha, x) in [(0., 2.), (0.5, 4.), (1., 6.)] {
            let view = world.publish(4, alpha, 1, |_| Some(row(3)));
            assert!(inputs.refresh(Some(view)));
            assert_eq!(inputs.positions[0].1.x, x);
            assert!(!inputs.refresh(Some(view)));
            assert_eq!(inputs.pulses[0].fire, FIRE_PULSE);
        }
    }

    #[test]
    fn dense_inputs_match_serial_across_chunks_missing_capsules_and_slot_holes() {
        use crate::world_view::{AgentView, WorldViewStore};
        let pool = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap();
        let (serial, parallel) = (pool(1), pool(4));
        let (mut reference, mut actual) = (NpcInputs::default(), NpcInputs::default());
        let mut world = WorldViewStore::new(1);
        for tick in 1..=3 {
            let view = world.publish(tick, 1., 24_013, |i| {
                let x = if i == 1024 { f32::NAN } else { i as f32 };
                (tick != 3 || i != 1023).then_some(AgentView {
                    alive: true,
                    identity: (i as u32, 1),
                    ammo: 8 - tick as u32,
                    capsule: (i % 5 != 0).then_some(gwe_physics::Vec3::new(x, CAPSULE_CENTER, 0.)),
                    ..Default::default()
                })
            });
            serial.install(|| reference.refresh(Some(view)));
            parallel.install(|| actual.refresh(Some(view)));
            assert_eq!(actual.positions, reference.positions);
            assert_eq!(actual.local_len, reference.local_len);
            for (p, q) in actual.pulses.iter().zip(&reference.pulses) {
                assert_eq!((p.key, p.ammo, p.fire, p.shot_tick), (q.key, q.ammo, q.fire, q.shot_tick));
            }
        }
    }

    #[test]
    fn repeated_publication_reuses_only_local_finite_positions() {
        use crate::world_view::{AgentView, WorldViewStore};

        let mut world = WorldViewStore::new(1);
        let mut inputs = NpcInputs::default();
        let row = |x| AgentView {
            capsule: Some(gwe_physics::Vec3::new(x, CAPSULE_CENTER, -5.0)),
            ..Default::default()
        };
        let view = world.publish(10, 0.0, 3, |i| match i {
            0 => None,
            1 => Some(row(f32::NAN)),
            _ => Some(row(0.0)),
        });
        assert!(inputs.refresh(Some(view)));
        let local = (2, Vec3::new(0.0, 0.0, -5.0));
        assert_eq!(inputs.positions, [local]);
        inputs.positions.push((3, Vec3::X)); // Remote actor from the previous frame.
        assert!(!inputs.refresh(Some(view)));
        assert_eq!(inputs.positions, [local]);

        // A new publication at the same tick may replace slots or change signals.
        let view = world.publish(10, 0.0, 1, |_| Some(row(1.0)));
        assert!(inputs.refresh(Some(view)));
        assert_eq!(inputs.positions, [(0, Vec3::new(1.0, 0.0, -5.0))]);
        assert!(inputs.refresh(None));
        assert!(inputs.positions.is_empty());
        assert!(inputs.refresh(Some(view)));
        world.begin_epoch(2);
        assert!(inputs.refresh(Some(world.published())));
        assert!(inputs.positions.is_empty());
    }

    #[test]
    fn lerp_angle_takes_the_short_way() {
        // From 170 deg to -170 deg: +20 deg across the seam, not -340.
        let from = 170.0_f32.to_radians();
        let to = -170.0_f32.to_radians();
        let mid = lerp_angle(from, to, 0.5);
        let expect = 180.0_f32.to_radians();
        let diff = (mid - expect).abs();
        assert!(diff < 1e-4 || (diff - TAU).abs() < 1e-4, "mid {mid}");
        // Regular interpolation.
        let a = lerp_angle(0.0, 1.0, 0.5);
        assert!((a - 0.5).abs() < 1e-6);
        // Clamped factor.
        assert!((lerp_angle(0.0, 1.0, 2.0) - 1.0).abs() < 1e-6);
        assert!((lerp_angle(0.0, 1.0, -1.0) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn actor_direction_matches_model_forward() {
        // Model forward is +Z: for a movement along +X the yaw must turn +Z to +X.
        let yaw = lerp_angle(0.0, 1.0_f32.atan2(0.0), 1.0);
        let fwd = Mat4::from_rotation_y(yaw).transform_vector3(Vec3::Z);
        assert!(fwd.x > 0.99 && fwd.z.abs() < 0.01, "forward {fwd:?}");
    }

    #[test]
    fn cull_classifies_distance_and_frustum() {
        let cull = test_cull();
        // Straight ahead, 10 m: visible.
        assert_eq!(cull.classify(Vec3::new(0.0, 0.0, -10.0)), CullClass::Visible);
        // Straight ahead, 150 m: beyond the 100 m distance.
        assert_eq!(cull.classify(Vec3::new(0.0, 0.0, -150.0)), CullClass::Distance);
        // Behind the camera: frustum.
        assert_eq!(cull.classify(Vec3::new(0.0, 0.0, 5.0)), CullClass::Frustum);
        // Far to the side (10 m ahead, 20 m right): outside the horizontal cone.
        assert_eq!(cull.classify(Vec3::new(20.0, 0.0, -10.0)), CullClass::Frustum);
        // 2 m ahead, 1 m up: still inside the vertical cone (+radius slack).
        assert_eq!(cull.classify(Vec3::new(0.0, 1.0, -2.0)), CullClass::Visible);
        // Sphere just beyond the side edge is kept (radius slack): at 10 m
        // ahead the half width is tan(30 deg)*16/9*10 = ~10.3 m.
        assert_eq!(cull.classify(Vec3::new(10.5, 0.0, -10.0)), CullClass::Visible);
        assert_eq!(cull.classify(Vec3::new(12.0, 0.0, -10.0)), CullClass::Frustum);
    }

    #[test]
    fn independent_camera_and_light_candidates_share_the_pose_budget() {
        let positions = [
            (0, -Vec3::Z * 10.), (1, -Vec3::Z * 15.), (2, Vec3::Z * 10.),
            (3, Vec3::X * 150.),
        ];
        let front = test_cull();
        let rear = SimCull { forward: Vec3::Z, ..front };
        let mut queues = PoseQueues::default();
        for cam in [&front, &rear] {
            select_agents(&positions, cam, 2, &mut Vec::new(), queues.next());
        }
        let mut ids = Vec::new();
        queues.merge(4, 1, 2, &mut ids);
        assert_eq!(ids, [0]);
        queues.merge(4, 2, 2, &mut ids);
        assert_eq!(ids, [0, 2]);
        queues.casters(&positions, Mat4::from_translation(-Vec3::X * 150.), front.eye, 3);
        queues.merge(4, 3, 2, &mut ids);
        assert_eq!(ids, [0, 2, 1], "visible poses take precedence over shadows");
        queues.merge(4, 4, 2, &mut ids);
        assert_eq!(ids, [0, 2, 1, 3], "free slots go to extra casters");
        queues.used = 0;
        queues.casters(&positions, Mat4::from_translation(-Vec3::X * 150.), front.eye, 3);
        queues.merge(4, 3, 0, &mut ids);
        assert_eq!(ids, [3], "only a shadow, no colour or stale rear actors");
        assert_eq!(front.classify(Vec3::new(11.2, 0., -10.)), CullClass::Visible);
        assert_eq!(front.classify(Vec3::new(80., 0., -80.)), CullClass::Distance);
    }

    #[test]
    fn inflated_boundary_cannot_displace_a_visible_centre_when_k_is_one() {
        let positions = [
            (0, Vec3::new(1.5, -CHEST_HEIGHT, -1.)),
            (1, -Vec3::Z * 10.),
        ];
        let mut ids = Vec::new();
        for k in [1, 2] {
            select_agents(&positions, &test_cull(), k, &mut Vec::new(), &mut ids);
            assert_eq!(ids.len(), k);
            assert_eq!(ids[0].1, 1);
        }
    }

    #[test]
    fn select_agents_orders_by_distance_and_limits() {
        let cull = test_cull();
        // 8 agents straight ahead at 5..12 m, shuffled order.
        let positions: Vec<(usize, Vec3)> = [7usize, 2, 5, 0, 4, 6, 1, 3]
            .iter()
            .map(|&id| (id, Vec3::new(0.0, CHEST_HEIGHT, -(5.0 + id as f32))))
            .collect();
        let mut classified = Vec::new();
        let mut candidates = Vec::new();
        let stats = select_agents(&positions, &cull, 3, &mut classified, &mut candidates);
        assert_eq!(stats.total, 8);
        assert_eq!(stats.in_cone, 8);
        assert_eq!(stats.visible, 3);
        assert_eq!(stats.culled_distance, 0);
        assert_eq!(stats.culled_frustum, 0);
        // Nearest three: ids 0, 1, 2 in that order.
        assert_eq!(
            candidates.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn select_agents_counts_rejections_and_keeps_nearest() {
        let cull = test_cull();
        // 48 agents: 20 ahead within 50 m (visible), 20 beyond 100 m (distance),
        // 8 behind the camera (frustum).
        let mut positions: Vec<(usize, Vec3)> = Vec::new();
        for i in 0..20 {
            positions.push((i, Vec3::new(0.5 * (i as f32 % 3.0) - 0.5, CHEST_HEIGHT, -(10.0 + i as f32))));
        }
        for i in 0..20 {
            positions.push((100 + i, Vec3::new(0.0, CHEST_HEIGHT, -(200.0 + i as f32))));
        }
        for i in 0..8 {
            positions.push((200 + i, Vec3::new(0.0, CHEST_HEIGHT, 5.0 + i as f32)));
        }
        let mut classified = Vec::new();
        let mut candidates = Vec::new();
        let par = select_agents(&positions, &cull, 10, &mut classified, &mut candidates);
        assert_eq!(par.total, 48);
        assert_eq!(par.in_cone, 20);
        assert_eq!(par.culled_distance, 20);
        assert_eq!(par.culled_frustum, 8);
        assert_eq!(par.visible, 10);
        // Deterministic nearest-first order after truncation.
        let par_ids: Vec<usize> = candidates.iter().map(|&(_, id)| id).collect();
        assert_eq!(par_ids, (0..10).collect::<Vec<_>>());

        // Sequential pass over a small subset gives the same classification.
        let mut classified2 = Vec::new();
        let mut candidates2 = Vec::new();
        let seq = select_agents(
            &positions[..20],
            &cull,
            10,
            &mut classified2,
            &mut candidates2,
        );
        assert_eq!(seq.in_cone, 20);
        assert_eq!(seq.visible, 10);
        assert_eq!(
            candidates2.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
            par_ids
        );
    }

    #[test]
    fn multi_view_selection_reuses_only_active_parts_and_keeps_centre_priority() {
        let front = test_cull();
        let back = SimCull { forward: -front.forward, ..front };
        let empty = SimCull { max_distance: 0., radius: 0., ..front };
        let views = [front, back, empty];
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        let mut scratch = Vec::new();
        let mut selected = Vec::new();
        let positions: Vec<_> = (0..(2 * CLASSIFY_BATCH + 1)).rev().map(|id| {
            let p = match id % 4 {
                // A close point just outside the image but inside the sphere slack.
                0 => Vec3::new(front.tan_half_h * 5. + 0.1, -CHEST_HEIGHT, -5.),
                1 => Vec3::new(0., -CHEST_HEIGHT, -20.),
                2 => Vec3::new(0., -CHEST_HEIGHT, 10.),
                _ => Vec3::Z * -400.,
            };
            (id, p)
        }).collect();

        for count in [3, 0, 1, 2, 3] {
            let mut observed = Vec::new();
            pool.install(|| {
                for parts in classify_views(&positions, &views[..count], &mut scratch) {
                    let stats = select_camera(parts, 3, &mut selected);
                    observed.push((stats, selected.iter().map(|&(_, id)| id).collect::<Vec<_>>()));
                }
            });
            assert_eq!(observed.len(), count);
            for (i, (stats, ids)) in observed.iter().enumerate() {
                assert_eq!(stats.total, positions.len());
                assert_eq!(stats.total, stats.culled_distance + stats.culled_frustum + stats.in_cone);
                match i {
                    0 => assert_eq!(ids, &[1, 5, 9]),
                    1 => assert_eq!(ids, &[2, 6, 10]),
                    _ => assert!(ids.is_empty()),
                }
            }
        }
        let mixed = [(0, positions.last().unwrap().1), (1, Vec3::new(0., -CHEST_HEIGHT, -20.))];
        select_agents(&mixed, &front, 2, &mut scratch, &mut selected);
        assert_eq!(selected.iter().map(|&(_, id)| id).collect::<Vec<_>>(), [1, 0]);
    }

    #[test]
    fn selection_matches_full_sort_across_dispatch_and_tied_cutoffs() {
        let cull = test_cull();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut scratch = Vec::new();
        let mut selected = Vec::new();
        // Alternate large and small frames to catch stale scratch entries.
        for n in [PARALLEL_THRESHOLD + 1, 0, 256, 10_000, PARALLEL_THRESHOLD, 1, 13_001, 50_000] {
            let positions: Vec<_> = (0..n).rev().map(|id| {
                let z = match id % 7 {
                    0 => 20.0,
                    1 => -500.0,
                    _ => -10.0 - (id % 5) as f32,
                };
                (id, Vec3::Z * z)
            }).collect();
            let mut reference = Vec::new();
            let mut expected = SelectStats { total: n, ..Default::default() };
            for &(id, feet) in &positions {
                let center = feet + Vec3::Y * CHEST_HEIGHT;
                match cull.classify(center) {
                    CullClass::Distance => expected.culled_distance += 1,
                    CullClass::Frustum => expected.culled_frustum += 1,
                    CullClass::Visible => reference.push((center.distance_squared(cull.eye), id)),
                }
            }
            reference.sort_by(|a, b| a.partial_cmp(b).unwrap());
            expected.in_cone = reference.len();
            for limit in [0, 1, 64, n, usize::MAX] {
                expected.visible = limit.min(reference.len());
                let actual = pool.install(|| {
                    select_agents(&positions, &cull, limit, &mut scratch, &mut selected)
                });
                assert_eq!(actual, expected);
                assert_eq!(selected, &reference[..expected.visible]);
                let parts = &scratch[..n.div_ceil(camera_batch_size(n)).max(1)];
                assert_eq!(parts.iter().map(|p| p.stats.total).sum::<usize>(), n);
                assert_eq!(parts.iter().map(|p| p.inside.len() + p.fringe.len()).sum::<usize>(), expected.in_cone);
            }
        }
    }

    // ---- plan 57 T1: snapshot-pair presentation -------------------------

    use gwe_anim::{
        interpolate_layered_view, interpolate_layer_view, lerp_clip_time, AnimClipSet,
        AnimationClip, BoneTrack, LayerPoseView, LayeredPoseView, Skeleton, TimeWrap,
    };

    const T1_DT: f32 = 1.0 / 60.0;
    const T1_SPEED: f32 = 3.0;
    const T1_STEP: f32 = T1_SPEED * T1_DT;

    fn ogf_chunk(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len());
        v.extend_from_slice(&id.to_le_bytes());
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn ogf_z(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    /// Minimal one-bone skeleton: the presentation tests only need the
    /// skeleton reference for `actor_anim`, never sample its bones.
    pub(super) fn t1_skeleton() -> Skeleton {
        use gwe_assets_xray::ogf::{chunk_id, mt_type, OgfFile, OGF_FORMAT_VERSION};
        let mut header = Vec::new();
        header.push(OGF_FORMAT_VERSION);
        header.push(mt_type::MT_SKELETON_ANIM);
        header.extend_from_slice(&0u16.to_le_bytes());
        for v in [0.0f32, 0.0, 0.0, 1.0, 1.0, 1.0] {
            header.extend_from_slice(&v.to_le_bytes());
        }
        for v in [0.0f32, 0.0, 0.0, 1.0] {
            header.extend_from_slice(&v.to_le_bytes());
        }
        let mut names = Vec::new();
        names.extend_from_slice(&1u32.to_le_bytes());
        names.extend_from_slice(&ogf_z("root"));
        names.extend_from_slice(&ogf_z(""));
        for v in [
            1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.1, 0.1, 0.1,
        ] {
            names.extend_from_slice(&v.to_le_bytes());
        }
        let mut ik = Vec::new();
        ik.extend_from_slice(&1u32.to_le_bytes());
        ik.extend_from_slice(&ogf_z("default_object"));
        ik.extend_from_slice(&[0u8; 112]);
        ik.extend_from_slice(&0u32.to_le_bytes());
        ik.extend_from_slice(&[0u8; 48]);
        ik.extend_from_slice(&[0u8; 20]);
        ik.extend_from_slice(&0.0f32.to_le_bytes());
        for v in [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0] {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        let data = [
            ogf_chunk(chunk_id::OGF_HEADER, &header),
            ogf_chunk(chunk_id::OGF_S_BONE_NAMES, &names),
            ogf_chunk(chunk_id::OGF_S_IKDATA, &ik),
        ]
        .concat();
        let ogf = OgfFile::parse(&data).expect("synthetic OGF");
        Skeleton::from_ogf(&ogf).expect("synthetic skeleton")
    }

    /// Synthetic animation library with the default state clip names
    /// (idle 2 s, walk 1 s, run 0.8 s, ...).
    fn t1_library() -> AnimLibrary {
        t1_library_with_reload(30)
    }

    fn t1_library_with_reload(reload_keys: u32) -> AnimLibrary {
        let names: [(&str, u32); 11] = [
            ("norm_idle_0", 60),
            ("norm_walk_fwd_0", 30),
            ("norm_run_fwd_0", 24),
            ("norm_torso_0_aim_0", 60),
            ("norm_torso_1_aim_0", 60),
            ("norm_torso_1_attack_0", 10),
            ("norm_torso_1_reload_0", reload_keys),
            ("norm_damage_0", 12),
            ("norm_death_0", 24),
            ("norm_jump_idle", 12),
            ("norm_jump_idle_", 21),
        ];
        let clips: Vec<AnimationClip> = names
            .iter()
            .map(|&(name, keys)| {
                let mut tracks = vec![None; 1];
                let rot: Vec<glam::Quat> = (0..keys)
                    .map(|i| glam::Quat::from_rotation_y(i as f32 * 0.1))
                    .collect();
                let tr = vec![Vec3::ZERO; keys as usize];
                tracks[0] = Some(BoneTrack::new(rot, tr));
                AnimationClip::from_tracks(name, keys, tracks)
            })
            .collect();
        AnimLibrary::from_clips(clips, &AnimClipSet::DEFAULT).expect("synthetic library")
    }

    fn t1_snapshot(tick: u64, x: f32, path: f32, yaw: f32) -> AgentTickSnapshot {
        AgentTickSnapshot {
            tick,
            position: gwe_physics::Vec3::new(x, 0.9, 0.0),
            path,
            yaw,
        }
    }

    /// Snapshot pair of the straight 3 m/s route at `tick` (prev = tick - 1).
    fn t1_route_pair(tick: u64, actual_speed: f32) -> AgentSnapshotPair {
        let x = T1_STEP * tick as f32;
        let path = T1_STEP * tick as f32;
        let prev = t1_snapshot(
            tick.saturating_sub(1),
            T1_STEP * tick.saturating_sub(1) as f32,
            T1_STEP * tick.saturating_sub(1) as f32,
            std::f32::consts::FRAC_PI_2,
        );
        AgentSnapshotPair {
            prev,
            curr: t1_snapshot(tick, x, path, std::f32::consts::FRAC_PI_2),
            actual_speed,
            intent_speed: T1_SPEED,
            intent: true,
            epoch: 0,
            corrections: 0,
        }
    }

    fn t1_signals(speed: f32) -> AnimSignals {
        AnimSignals {
            speed,
            grounded: true,
            move_speed: 0.25,
            walk_speed: RUN_ENTER_SPEED,
            ..Default::default()
        }
    }

    #[test]
    fn t1_lerp_clip_time_wraps_the_cycle_boundary() {
        // 0.95 -> 0.05 across the loop: halfway is 0.0 (not 0.5 backwards).
        let mid = lerp_clip_time(0.95, 0.05, 0.5, 1.0, TimeWrap::Loop);
        assert!(mid.abs() < 1e-6, "mid {mid}");
        assert!((lerp_clip_time(0.95, 0.05, 0.0, 1.0, TimeWrap::Loop) - 0.95).abs() < 1e-6);
        assert!((lerp_clip_time(0.95, 0.05, 1.0, 1.0, TimeWrap::Loop) - 0.05).abs() < 1e-6);
        // A clamped one-shot interpolates linearly inside the clip.
        let c = lerp_clip_time(0.2, 0.8, 0.5, 1.0, TimeWrap::Clamp);
        assert!((c - 0.5).abs() < 1e-6, "clamped {c}");
        // Non-finite inputs degrade to the current pose, never NaN.
        assert_eq!(lerp_clip_time(f32::NAN, 0.25, 0.5, 1.0, TimeWrap::Loop), 0.125);
    }

    /// Legacy-profile actor on the synthetic library (mask off, single-clip
    /// playback) for the T1 interpolation tests.
    fn t1_actor(lib: &AnimLibrary, skeleton: &Skeleton) -> SimActor {
        SimActor::new(0, true, lib, skeleton, None, LayerProfile::LEGACY)
    }

    #[test]
    fn t1_interpolate_pose_handles_clip_boundary_and_fade() {
        let lib = t1_library();
        let run_dur = lib.clip(AnimState::Run).duration;
        assert!(run_dur > 0.0);
        let prev = LayerPoseView {
            clip: AnimState::Run,
            time: run_dur - 0.01,
            ..LayerPoseView::default()
        };
        let curr = LayerPoseView {
            clip: AnimState::Run,
            time: 0.01,
            ..LayerPoseView::default()
        };
        let mid = interpolate_layer_view(&lib, &prev, &curr, 0.5);
        assert_eq!(mid.clip, AnimState::Run);
        // Forward 0.02 s: halfway is exactly one cycle boundary (0 or run_dur).
        let edge = mid.time;
        assert!(
            edge < 1e-4 || (run_dur - edge).abs() < 1e-4,
            "halfway across the cycle boundary: {edge} (dur {run_dur})"
        );
        // Fade starting in the current tick ramps weight/time from zero.
        let fade = LayerPoseView {
            clip: AnimState::Run,
            time: 0.02,
            fade_clip: Some(AnimState::Walk),
            fade_time: 0.01,
            fade: 0.5,
            ..LayerPoseView::default()
        };
        let started = interpolate_layer_view(&lib, &curr, &fade, 0.5);
        assert_eq!(started.fade_clip, Some(AnimState::Walk));
        assert!((started.fade - 0.25).abs() < 1e-6, "fade {}", started.fade);
        assert!(
            (started.fade_time - 0.005).abs() < 1e-6,
            "fade time {}",
            started.fade_time
        );
        // A clip change snaps to the current pose (no cross-clip phase).
        let other = LayerPoseView {
            clip: AnimState::Idle,
            time: 0.7,
            ..LayerPoseView::default()
        };
        let changed = interpolate_layer_view(&lib, &prev, &other, 0.25);
        assert_eq!(changed, other);
        // Whole layered view (plan 57 L3/T1): the base layer interpolates
        // independently and the overlay weights ramp linearly.
        let prev_view = LayeredPoseView {
            base: prev,
            ..LayeredPoseView::default()
        };
        let curr_view = LayeredPoseView {
            base: curr,
            upper: LayerPoseView {
                clip: AnimState::WalkAim,
                time: 0.3,
                ..LayerPoseView::default()
            },
            replace_weight: 0.5,
            ..LayeredPoseView::default()
        };
        let mid_view = interpolate_layered_view(&lib, &prev_view, &curr_view, 0.5);
        assert_eq!(mid_view.base.clip, AnimState::Run);
        assert!((mid_view.replace_weight - 0.25).abs() < 1e-6);
        assert_eq!(mid_view.upper.clip, AnimState::WalkAim);
    }

    /// Drives one synthetic 3 m/s straight route through the fixed-step clock
    /// at `fps` until 120 simulation ticks were accepted. Returns the final
    /// snapshot values (tick 120) and the number of frames without a tick.
    fn t1_run_route_fps(
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        fps: u32,
    ) -> ((f32, f32, f32, usize), u32) {
        let mut actor = t1_actor(lib, skeleton);
        let dt_frame = 1.0 / fps as f32;
        let mut remainder = 0.0f64;
        let mut sim_tick = 0u64;
        let mut zero_tick_frames = 0u32;
        let mut guard = 0u32;
        while sim_tick < 120 && guard < 5000 {
            guard += 1;
            let plan = gwe_core::fixed_clock::plan_fixed_steps(remainder, dt_frame, false, 60, 4);
            remainder = plan.remainder;
            let prev_tick = sim_tick;
            sim_tick += u64::from(plan.steps);
            if sim_tick == 0 {
                continue;
            }
            if sim_tick == prev_tick {
                zero_tick_frames += 1;
            } else if sim_tick != actor.anim_tick || !actor.primed {
                let pair = t1_route_pair(sim_tick, T1_SPEED);
                actor.advance_sim_pair(lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
            }
            let frame = actor.rendered_frame(lib, plan.alpha);
            // Representation time of this frame in ticks: pair [sim_tick-1,
            // sim_tick] interpolated by alpha.
            let rt = (sim_tick as f32 - 1.0) + plan.alpha;
            let expected_x = T1_STEP * rt;
            assert!(
                (frame.feet.x - expected_x).abs() < 4e-3,
                "fps {fps} tick {sim_tick} alpha {}: root {} vs {expected_x}",
                plan.alpha,
                frame.feet.x
            );
            assert!(frame.feet.y.abs() < 1e-4, "feet y {} at {fps} fps", frame.feet.y);
            if frame.pose.base.clip == AnimState::Run && frame.pose.base.fade_clip.is_none() {
                let dur = lib.clip(AnimState::Run).duration;
                let expected = (T1_STEP * rt / T1_SPEED).rem_euclid(dur);
                let diff = (frame.pose.base.time - expected).abs();
                assert!(
                    diff < 4e-3 || (dur - diff).abs() < 4e-3,
                    "fps {fps} tick {sim_tick} alpha {}: phase {} vs {expected} (dur {dur})",
                    plan.alpha,
                    frame.pose.base.time
                );
            }
        }
        (
            (
                actor.curr_frame.feet.x,
                actor.curr_frame.pose.base.time,
                actor.curr_frame.yaw,
                actor.sm.state().index(),
            ),
            zero_tick_frames,
        )
    }

    #[test]
    fn t1_one_route_matches_at_equal_representation_time_across_fps() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let (route30, _) = t1_run_route_fps(&lib, &skeleton, 30);
        let (route60, _) = t1_run_route_fps(&lib, &skeleton, 60);
        let (route144, zero144) = t1_run_route_fps(&lib, &skeleton, 144);
        let (route240, zero240) = t1_run_route_fps(&lib, &skeleton, 240);
        assert!(zero144 > 0, "144 FPS must contain frames without a tick");
        assert!(zero240 > 0, "240 FPS must contain frames without a tick");
        // Same accepted ticks (tick 120) -> same snapshot position and phase
        // at the same representation time for every frame rate.
        let run = AnimState::Run;
        assert_eq!(route30.3, run.index());
        assert_eq!(route60.3, run.index());
        assert_eq!(route144.3, run.index());
        assert_eq!(route240.3, run.index());
        for (label, other) in [("60", route60), ("144", route144), ("240", route240)] {
            assert!(
                (route30.0 - other.0).abs() < 2e-3,
                "30 vs {label} FPS: x {} vs {}",
                route30.0,
                other.0
            );
            let dur = lib.clip(AnimState::Run).duration;
            let dp = (route30.1 - other.1).abs();
            assert!(
                dp < 2e-3 || (dur - dp).abs() < 2e-3,
                "30 vs {label} FPS: phase {} vs {}",
                route30.1,
                other.1
            );
            assert!((route30.2 - other.2).abs() < 1e-5, "30 vs {label} FPS: yaw");
        }
        assert!((route30.0 - T1_STEP * 120.0).abs() < 2e-3);
    }

    #[test]
    fn late_air_snapshot_seeks_from_takeoff_then_falls_and_lands() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        for profile in [LayerProfile::LEGACY, LayerProfile::UPPER_BODY] {
            let mut actor = SimActor::new(0, false, &lib, &skeleton, None, profile);
            actor.air_since_tick = Some(600);
            let mut sig = t1_signals(0.);
            sig.grounded = false;
            for tick in [609, 610] {
                actor.advance_published(&lib, &t1_route_pair(tick, 0.), &sig, T1_DT, u64::MAX, None);
                assert_eq!(actor.sm.state(), AnimState::Jump);
                assert!((actor.curr_frame.pose.base.time - (tick - 600) as f32 * T1_DT).abs() < 0.0001);
            }
            // The first descending publication can arrive several ticks later.
            sig.falling = true;
            sig.firing = true;
            let pair = t1_route_pair(615, 0.);
            actor.advance_published(&lib, &pair, &sig, T1_DT, u64::MAX, None);
            assert_eq!(actor.prev_frame.pose.base.clip, AnimState::Jump);
            let transition = actor.curr_frame.pose.base;
            assert_eq!(transition.clip, AnimState::Jump);
            assert_eq!(transition.fade_clip, Some(AnimState::Fall));
            assert_eq!(actor.sm.state(), AnimState::Fall);
            assert!((transition.fade_time - 15.0 * T1_DT).abs() < 0.0001);

            let mut late = SimActor::new(0, false, &lib, &skeleton, None, profile);
            late.air_since_tick = actor.air_since_tick;
            let first_pair = AgentSnapshotPair { prev: pair.curr, ..pair };
            late.advance_published(&lib, &first_pair, &sig, T1_DT, u64::MAX, None);
            assert_eq!(late.curr_frame.pose.base.clip, AnimState::Fall);
            assert_eq!(late.curr_frame.pose.base.time, transition.fade_time);

            sig.grounded = true;
            sig.firing = false;
            actor.air_since_tick = None;
            actor.advance_published(&lib, &t1_route_pair(616, 0.), &sig, T1_DT, u64::MAX, None);
            assert_eq!(actor.sm.state(), AnimState::Idle);

            sig.grounded = false;
            sig.dead = true;
            actor.advance_published(&lib, &t1_route_pair(617, 0.), &sig, T1_DT, 617, None);
            assert_eq!(actor.sm.state(), AnimState::Death);
        }
    }

    #[test]
    fn t1_frames_without_tick_interpolate_the_pair_without_advancing() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        assert_eq!(actor.anim_tick, 20);
        assert_eq!(actor.curr_frame.pose.base.clip, AnimState::Run);
        assert!(
            actor.curr_frame.pose.base.fade_clip.is_none(),
            "fade finished by tick 20"
        );
        let prev_time = actor.prev_frame.pose.base.time;
        let curr_time = actor.curr_frame.pose.base.time;
        let dur = lib.clip(AnimState::Run).duration;
        let mut forward = curr_time - prev_time;
        if forward < 0.0 {
            forward += dur;
        }
        // A series of render frames with no accepted tick: the pair stays at
        // [19, 20], the root and phase move only with alpha.
        for a in [0.0f32, 0.2, 0.5, 0.8, 1.0] {
            let frame = actor.rendered_frame(&lib, a);
            let expected_x = T1_STEP * (19.0 + a);
            assert!(
                (frame.feet.x - expected_x).abs() < 1e-4,
                "alpha {a}: root {} vs {expected_x}",
                frame.feet.x
            );
            let expected_time = (prev_time + a * forward).rem_euclid(dur);
            let diff = (frame.pose.base.time - expected_time).abs();
            assert!(
                diff < 1e-4 || (dur - diff).abs() < 1e-4,
                "alpha {a}: phase {} vs {expected_time}",
                frame.pose.base.time
            );
        }
        // Re-sending the same completed tick (no new tick) must not advance.
        let pair = t1_route_pair(20, T1_SPEED);
        actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        assert_eq!(actor.anim_tick, 20);
        assert_eq!(actor.curr_frame.pose.base.time.to_bits(), curr_time.to_bits());
        assert_eq!(actor.curr_frame.feet.x.to_bits(), (T1_STEP * 20.0).to_bits());
    }

    #[test]
    fn t1_long_frame_advances_only_accepted_ticks() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        let before = actor.curr_frame;
        let plan = gwe_core::fixed_clock::plan_fixed_steps(0.0, 0.25, false, 60, 4);
        assert_eq!(plan.steps, 4, "a 250 ms frame runs at most 4 fixed ticks");
        assert_eq!(plan.dropped_steps, 11);
        let new_tick = 20 + u64::from(plan.steps);
        let pair = t1_route_pair(new_tick, T1_SPEED);
        actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        let after = actor.curr_frame;
        assert_eq!(actor.anim_tick, 24);
        assert!(
            (after.feet.x - before.feet.x - 4.0 * T1_STEP).abs() < 1e-4,
            "root advanced by 4 ticks, not 250 ms"
        );
        let dur = lib.clip(AnimState::Run).duration;
        let delta = (after.pose.base.time - before.pose.base.time).rem_euclid(dur);
        let expected = 4.0 * T1_STEP / T1_SPEED;
        assert!(
            (delta - expected).abs() < 3e-3,
            "phase advanced by 4 ticks: {delta} vs {expected}"
        );
        assert!(
            delta < 0.1,
            "clip must not advance by the full 250 ms frame (got {delta} s of run clip)"
        );
    }

    #[test]
    fn t1_stop_and_resume_follow_actual_speed_and_path() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        // The agent stops at tick 20: position and path stay, the filtered
        // actual speed of the motion tracker decays to zero.
        let stop_x = T1_STEP * 20.0;
        let stop_path = T1_STEP * 20.0;
        let blend = 1.0 - (-T1_DT / 0.08f32).exp();
        let mut actual = T1_SPEED;
        let mut phase_walk_21 = None;
        for tick in 21..=80u64 {
            actual += (0.0 - actual) * blend;
            let prev = t1_snapshot(tick - 1, stop_x, stop_path, std::f32::consts::FRAC_PI_2);
            let curr = t1_snapshot(tick, stop_x, stop_path, std::f32::consts::FRAC_PI_2);
            let pair = AgentSnapshotPair {
                prev,
                curr,
                actual_speed: actual,
                intent_speed: 0.0,
                intent: true,
                epoch: 0,
                corrections: 0,
            };
            actor.advance_sim_pair(&lib, &pair, &t1_signals(actual), T1_DT, None);
            if tick == 21 {
                // Run -> Walk transition keeps the transferred phase, but the
                // zero achieved path must not advance the clip any further.
                phase_walk_21 = Some(actor.curr_frame.pose.base.time);
            } else if tick == 22 {
                let p21 = phase_walk_21.unwrap_or(0.0);
                assert!(
                    (actor.curr_frame.pose.base.time - p21).abs() < 1e-5,
                    "blocked agent must not run in place: {} vs {p21}",
                    actor.curr_frame.pose.base.time
                );
            }
        }
        assert_eq!(actor.sm.state(), AnimState::Idle, "blocked agent stands");
        for a in [0.0f32, 0.5, 1.0] {
            let frame = actor.rendered_frame(&lib, a);
            assert!(
                (frame.feet.x - stop_x).abs() < 1e-5,
                "stopped root must not drift (alpha {a}): {}",
                frame.feet.x
            );
        }
        // Moving again resumes the run clip and advances the path.
        let mut path = stop_path;
        let mut x = stop_x;
        for tick in 81..=120u64 {
            let prev = t1_snapshot(tick - 1, x, path, std::f32::consts::FRAC_PI_2);
            x += T1_STEP;
            path += T1_STEP;
            let curr = t1_snapshot(tick, x, path, std::f32::consts::FRAC_PI_2);
            let pair = AgentSnapshotPair {
                prev,
                curr,
                actual_speed: T1_SPEED,
                intent_speed: T1_SPEED,
                intent: true,
                epoch: 0,
                corrections: 0,
            };
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        assert_eq!(actor.sm.state(), AnimState::Run, "resume runs again");
        let frame = actor.rendered_frame(&lib, 0.0);
        assert!(
            frame.feet.x > stop_x + 1.0,
            "resumed root moves: {} vs stop {stop_x}",
            frame.feet.x
        );
    }

    #[test]
    fn wounded_pose_resumes_on_restore_and_is_released_on_recovery() {
        let skeleton = t1_skeleton();
        let clip = gwe_anim::AnimationClip::from_tracks(
            "wounded",
            30,
            vec![Some(gwe_anim::BoneTrack::constant(glam::Quat::IDENTITY, Vec3::X))],
        );
        let mut agent = crate::world_view::AgentView {
            alive: true,
            downed: true,
            history_reset: true,
            ..Default::default()
        };
        let target = wounded_target(&agent, Some(&clip), 4.25, 0.).unwrap();
        assert!((target.time - 0.25).abs() < 0.001);
        let mut state = cover::State::default();
        let mut scratch = gwe_anim::LocalPose::new();
        state.snap_to(target);
        assert!(state.sample(&skeleton, Some(target), &[Mat4::IDENTITY], 0., 0., &mut scratch));
        assert_eq!(state.pose.bone(0).unwrap().translation, Vec3::X);
        agent.downed = false;
        assert!(wounded_target(&agent, Some(&clip), 5., 0.).is_none());
        assert!(state.sample(&skeleton, None, &[Mat4::IDENTITY], 0., 0., &mut scratch));
        assert!(!state.sample(&skeleton, None, &[Mat4::IDENTITY], 0., 0.2, &mut scratch));
        agent.alive = false;
        agent.downed = true;
        assert!(wounded_target(&agent, Some(&clip), 5., 0.).is_none());
    }

    #[test]
    fn first_publication_uses_simulated_death_time() {
        let mut pulse = Pulse::default();
        let mut agent = crate::world_view::AgentView {
            death_age: 48, alive: false, ..Default::default()
        };
        agent.pair.curr.tick = 100;
        pulse.observe(&agent, 0., 1. / 60.);
        assert_eq!(pulse.death_tick, 52);
        agent.identity.1 += 1;
        agent.death_age = u32::MAX;
        pulse.observe(&agent, 0., 1. / 60.);
        assert_eq!(pulse.death_tick, u64::MAX);
    }

    #[test]
    fn t1_culled_death_resumes_without_replaying_the_fall() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        let mut sig = t1_signals(0.);
        sig.dead = true;
        actor.advance_published(&lib, &t1_route_pair(603, 0.), &sig, T1_DT, 600, None);
        assert!((actor.curr_frame.pose.base.time - 3. * T1_DT).abs() < 0.001);
        actor.advance_published(&lib, &t1_route_pair(1200, 0.), &sig, T1_DT, 600, None);
        let end = lib.clip(AnimState::Death).duration - 1. / gwe_anim::SAMPLE_FPS;
        assert!(end > 0. && (actor.curr_frame.pose.base.time - end).abs() < 0.001);
        assert_eq!(actor.curr_frame.pose.base.time, actor.prev_frame.pose.base.time);
        assert!(actor.sm.events().is_empty());
        actor.advance_published(&lib, &t1_route_pair(1201, 0.), &sig, T1_DT, 600, None);
        assert!(actor.sm.events().is_empty());
    }

    #[test]
    fn t1_death_during_short_cull_uses_its_start_tick() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        let mut sig = t1_signals(0.);
        actor.advance_published(&lib, &t1_route_pair(100, 0.), &sig, T1_DT, u64::MAX, None);
        sig.dead = true;
        actor.advance_published(&lib, &t1_route_pair(107, 0.), &sig, T1_DT, 105, None);
        assert_eq!(actor.sm.state(), AnimState::Death);
        assert!((actor.prev_frame.pose.base.time - T1_DT).abs() < 0.001);
        assert!((actor.curr_frame.pose.base.time - 2. * T1_DT).abs() < 0.001);
        assert!(actor.sm.events().is_empty());
    }

    #[test]
    fn replicated_shot_seeks_on_join_and_restarts_on_a_new_burst_tick() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut row = crate::world_view::AgentView {
            alive: true, identity: (7, 1), ammo: 20, last_shot_tick: Some(600),
            ..Default::default()
        };
        let mut pulse = Pulse::default();
        row.pair.curr.tick = 609;
        pulse.observe(&row, 0., T1_DT);
        assert_eq!(pulse.shot_tick, Some(600));
        assert!((pulse.fire - (FIRE_PULSE - 9. * T1_DT)).abs() < 0.0001);
        for profile in [LayerProfile::LEGACY, LayerProfile::UPPER_BODY] {
            let mut actor = SimActor::new(0, false, &lib, &skeleton, None, profile);
            let mut sig = t1_signals(0.);
            sig.firing = true;
            sig.aiming = true;
            for (shot, now) in [(600, 609), (610, 612)] {
                actor.shot_tick = Some(shot);
                actor.advance_published(&lib, &t1_route_pair(now, 0.), &sig, T1_DT, u64::MAX, None);
                let pose = actor.curr_frame.pose;
                let clip = if profile.enabled { pose.upper } else { pose.base };
                assert_eq!(clip.clip, AnimState::Fire);
                assert!((clip.time - (now - shot) as f32 * T1_DT).abs() < 0.0001);
            }
        }
        row.pair.curr.tick = 630;
        row.ammo -= 1;
        pulse.observe(&row, 0., T1_DT);
        assert_eq!(pulse.fire, 0.);
        row.identity.1 += 1;
        row.last_shot_tick = None;
        pulse.observe(&row, 0., T1_DT);
        assert_eq!(pulse.shot_tick, None);
    }

    #[test]
    fn t1_reload_preserves_authoritative_phase_across_visibility_and_hit() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let window = Some((600, 720));
        let end = lib.clip(AnimState::Reload).duration - 1. / gwe_anim::SAMPLE_FPS;
        for profile in [LayerProfile::LEGACY, LayerProfile::UPPER_BODY] {
            let mut actor = SimActor::new(0, false, &lib, &skeleton, None, profile);
            let clip_time = |pose: SimPose| if profile.enabled { pose.upper.time } else { pose.base.time };
            let mut sig = t1_signals(0.);
            sig.reloading = true;
            actor.advance_published(&lib, &t1_route_pair(630, 0.), &sig, T1_DT, u64::MAX, window);
            assert_eq!(actor.sm.state(), AnimState::Reload);
            assert!((clip_time(actor.prev_frame.pose) - 29. / 120. * end).abs() < 0.001);
            assert!((clip_time(actor.curr_frame.pose) - 0.25 * end).abs() < 0.001);
            assert!(actor.sm.events().is_empty());

            sig.hit_recent = true;
            actor.advance_published(&lib, &t1_route_pair(631, 0.), &sig, T1_DT, u64::MAX, window);
            assert_eq!(actor.sm.state(), AnimState::Hit);
            sig.hit_recent = false;
            actor.advance_published(&lib, &t1_route_pair(635, 0.), &sig, T1_DT, u64::MAX, window);
            let view = if profile.enabled { actor.curr_frame.pose.upper } else { actor.curr_frame.pose.base };
            let current = if view.fade_clip.is_some() { view.fade_time } else { view.time };
            assert!((current - 35. / 120. * end).abs() < 0.001);

            let mut restored = t1_route_pair(719, 0.);
            restored.epoch = 1;
            restored.prev = restored.curr;
            actor.advance_published(&lib, &restored, &sig, T1_DT, u64::MAX, window);
            assert!((clip_time(actor.curr_frame.pose) - 119. / 120. * end).abs() < 0.001);
            assert!(actor.sm.events().is_empty());
            sig.reloading = false;
            let mut completed = t1_route_pair(720, 0.);
            completed.epoch = 1;
            actor.advance_published(&lib, &completed, &sig, T1_DT, u64::MAX, None);
            assert_eq!(actor.sm.state(), AnimState::Idle);
        }
    }

    #[test]
    fn live_weapon_reload_keeps_both_hands_on_phase_during_hit() {
        let lib = t1_library_with_reload(90);
        let mut pose = LayeredPoseView {
            additive: 1.0,
            additive_clip: AnimState::Hit,
            ..Default::default()
        };
        let mut expired = pose;
        weapons::reconcile_flinch(&mut pose, Some((8, 128)), 20, &lib);
        let end = lib.clip(AnimState::Reload).duration - 1. / gwe_anim::SAMPLE_FPS;
        assert_eq!(weapons::reload_pose_weight(&pose), 1.0);
        assert!((pose.upper.time - end * 0.1).abs() < 1e-5);
        assert!((0.0..0.25).contains(&pose.additive));
        weapons::reconcile_flinch(&mut expired, Some((8, 128)), 128, &lib);
        assert_eq!(weapons::reload_pose_weight(&expired), 0.0);
    }

    #[test]
    fn live_weapon_reload_uses_equipped_clip_phase_and_displayed_pose_weight() {
        let default = t1_library();
        let equipped = t1_library_with_reload(90);
        let skeleton = t1_skeleton();
        let window = Some((600, 720));
        let end = equipped.clip(AnimState::Reload).duration - 1. / gwe_anim::SAMPLE_FPS;
        for profile in [LayerProfile::LEGACY, LayerProfile::UPPER_BODY] {
            let mut actor = SimActor::new(0, false, &default, &skeleton, None, profile);
            let mut sig = t1_signals(0.);
            sig.reloading = true;
            actor.advance_published(&default, &t1_route_pair(690, 0.), &sig, T1_DT, u64::MAX, window);
            let mut view = actor.rendered_frame(&default, 0.5).pose;
            weapons::retime_reload(&mut view, &default, &equipped);
            let reload = if profile.enabled { view.upper } else { view.base };
            assert!((reload.time - 89.5 / 120. * end).abs() < 0.001);
            assert_eq!(weapons::reload_pose_weight(&view), 1.0);

            sig.grounded = false;
            let mut jumped = t1_route_pair(691, 0.);
            jumped.epoch = 1;
            actor.advance_published(&default, &jumped, &sig, T1_DT, u64::MAX, window);
            let view = actor.rendered_frame(&default, 1.0).pose;
            assert_eq!(view.base.clip, AnimState::Jump);
            assert_eq!(weapons::reload_pose_weight(&view), 0.0);
        }

        let mut fade = LayeredPoseView {
            upper: LayerPoseView {
                clip: AnimState::WalkAim,
                fade_clip: Some(AnimState::Reload),
                fade_time: 0.5 * (default.clip(AnimState::Reload).duration - 1. / gwe_anim::SAMPLE_FPS),
                fade: 0.25,
                ..LayerPoseView::default()
            },
            replace_weight: 0.5,
            ..LayeredPoseView::default()
        };
        weapons::retime_reload(&mut fade, &default, &equipped);
        assert!((fade.upper.fade_time - 0.5 * end).abs() < 0.001);
        assert_eq!(weapons::reload_pose_weight(&fade), 0.125);

        fade.upper.clip = AnimState::Reload;
        fade.upper.fade_clip = Some(AnimState::WalkAim);
        assert_eq!(weapons::reload_pose_weight(&fade), 0.375);
    }

    #[test]
    fn t1_history_break_installs_two_identical_snapshots() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        for tick in 1..=30u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        let phase_before = actor.curr_frame.pose.base.time;
        assert!(phase_before > 0.1, "stale phase before the break: {phase_before}");
        // F9 / teleport: epoch bumped, tick jumps, position restored, path
        // reset and the simulation pair is two identical snapshots.
        let restored = t1_snapshot(500, 10.0, 0.0, 0.4);
        let pair = AgentSnapshotPair {
            prev: restored,
            curr: restored,
            actual_speed: T1_SPEED,
            intent_speed: T1_SPEED,
            intent: true,
            epoch: 1,
            corrections: 1,
        };
        actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        assert_eq!(actor.anim_tick, 500);
        assert_eq!(actor.motion_epoch, 1);
        let early = actor.rendered_frame(&lib, 0.0);
        let late = actor.rendered_frame(&lib, 1.0);
        assert_eq!(early.pose, late.pose, "identical snapshots render the same pose");
        assert_eq!(early.feet, late.feet, "identical snapshots render the same root");
        assert_eq!(early.yaw, late.yaw);
        assert!((early.feet.x - 10.0).abs() < 1e-5, "restored root {}", early.feet.x);
        assert!((early.yaw - 0.4).abs() < 1e-5, "restored yaw {}", early.yaw);
        // Plan 57 L2/T1: a history break drops the stale phase and gait
        // direction instead of replaying or keeping them (teleport / F9).
        assert!(
            early.pose.base.time.abs() < 1e-6,
            "stale phase must be dropped on a break: {} (was {phase_before})",
            early.pose.base.time
        );
        assert_eq!(early.pose.base.clip, AnimState::Run);
        assert_eq!(early.pose.replace_weight, 0.0, "no stale overlay");
        assert_eq!(early.pose.additive, 0.0, "no stale flinch");
        assert_eq!(actor.direction.current(), None, "stale gait direction dropped");
        assert_eq!(actor.sm.direction(), None);
    }

    // Plan 57 L2/T1: the clip phase follows the achieved path even when the
    // agent travels backwards in the body frame (the gait direction switches,
    // the forward phase keeps accumulating by `Δpath / v_ref`).
    #[test]
    fn t1_route_epilogue_still_accumulates_only_the_travelled_path() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = t1_actor(&lib, &skeleton);
        for tick in 1..=10u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        let phase = actor.curr_frame.pose.base.time;
        let mut path = T1_STEP * 10.0;
        let mut x = path;
        for tick in 11..=20u64 {
            let prev = t1_snapshot(tick - 1, x, path, std::f32::consts::FRAC_PI_2);
            x -= T1_STEP;
            path += T1_STEP;
            let curr = t1_snapshot(tick, x, path, std::f32::consts::FRAC_PI_2);
            let pair = AgentSnapshotPair {
                prev,
                curr,
                actual_speed: T1_SPEED,
                intent_speed: T1_SPEED,
                intent: true,
                epoch: 0,
                corrections: 0,
            };
            actor.advance_sim_pair(&lib, &pair, &t1_signals(T1_SPEED), T1_DT, None);
        }
        let dur = lib.clip(AnimState::Run).duration;
        let expected = (phase + 10.0 * T1_STEP / T1_SPEED).rem_euclid(dur);
        let diff = (actor.curr_frame.pose.base.time - expected).abs();
        assert!(
            diff < 3e-3 || (dur - diff).abs() < 3e-3,
            "phase follows the achieved path: {} vs {expected}",
            actor.curr_frame.pose.base.time
        );
    }

    // ---- plan 57 L3/L5: layered sim actors on the real hero assets ---------

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    /// Hero skeleton, `S_SMPARAMS` and layered clip library from the game
    /// install; `None` when the assets are absent (the test is skipped).
    fn real_hero_parts() -> Option<(gwe_anim::Skeleton, SmParams, AnimLibrary)> {
        if !std::path::Path::new(REAL_ROOT).exists() {
            eprintln!("skip: {REAL_ROOT} is not present");
            return None;
        }
        let model = NpcModel::load(REAL_ROOT).expect("load hero model");
        let sm = model.sm_params.clone().expect("hero OMF has S_SMPARAMS");
        Some((model.skeleton, sm, model.library))
    }

    /// Snapshot pair of one straight tick from `from` to `to` at `yaw` with
    /// `speed` (m/s) and the cumulative path `path` before the tick.
    fn move_pair(
        tick: u64,
        from: Vec3,
        to: Vec3,
        path: f32,
        yaw: f32,
        speed: f32,
    ) -> AgentSnapshotPair {
        let snap = |t: u64, p: Vec3, path: f32| AgentTickSnapshot {
            tick: t,
            position: gwe_physics::Vec3::new(p.x, p.y, p.z),
            path,
            yaw,
        };
        let dist = (to - from).length();
        AgentSnapshotPair {
            prev: snap(tick - 1, from, path),
            curr: snap(tick, to, path + dist),
            actual_speed: speed,
            intent_speed: speed,
            intent: true,
            epoch: 0,
            corrections: 0,
        }
    }

    fn quat_delta(a: glam::Quat, b: glam::Quat) -> f32 {
        2.0 * (a * b.conjugate()).xyz().length().min(1.0).asin()
    }

    fn bone_delta(a: &gwe_anim::LocalPose, b: &gwe_anim::LocalPose, bone: usize) -> f32 {
        let x = a.bone(bone).unwrap();
        let y = b.bone(bone).unwrap();
        quat_delta(x.rotation, y.rotation).max((x.translation - y.translation).length())
    }

    #[test]
    fn l3_layered_sim_actor_aim_fire_and_hit() {
        let Some((skel, sm, lib)) = real_hero_parts() else {
            return;
        };
        let mask = gwe_anim::LayerMask::upper_body(&skel, &sm);
        assert_eq!(mask.len(), 34, "torso + head partitions");
        let mut scratch = gwe_anim::LayeredScratch::new();
        let mut pose = gwe_anim::LocalPose::bind(&skel);
        let mut base_pose = gwe_anim::LocalPose::bind(&skel);
        let thigh = skel.find_bone("bip01_l_thigh").expect("left thigh");
        let spine1 = skel.find_bone("bip01_spine1").expect("spine1");
        let spine2 = skel.find_bone("bip01_spine2").expect("spine2");
        let r_hand = skel.find_bone("bip01_r_hand").expect("right hand");

        // --- standing aim: the base layer keeps animating while the upper
        // body is replaced by the aim clip; the legacy actor freezes.
        let aim = AnimSignals {
            speed: 0.0,
            grounded: true,
            aiming: true,
            ..Default::default()
        };
        let still = |tick: u64| {
            let s = t1_snapshot(tick, 0.0, 0.0, 0.0);
            AgentSnapshotPair {
                prev: s,
                curr: s,
                actual_speed: 0.0,
                intent_speed: 0.0,
                intent: false,
                epoch: 0,
                corrections: 0,
            }
        };
        let mut layered = SimActor::new(0, true, &lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
        let mut legacy = SimActor::new(0, true, &lib, &skel, Some(&sm), LayerProfile::LEGACY);
        let (mut l0, mut l1) = (0.0f32, 0.0f32);
        let (mut g0, mut g1) = (0.0f32, 0.0f32);
        for tick in 1..=120u64 {
            let pair = still(tick);
            layered.advance_sim_pair(&lib, &pair, &aim, T1_DT, None);
            legacy.advance_sim_pair(&lib, &pair, &aim, T1_DT, None);
            if tick == 60 || tick == 68 {
                gwe_anim::sample_view_pose_into(
                    &lib,
                    &skel,
                    &layered.curr_frame.pose,
                    mask.weights(),
                    &mut scratch,
                    &mut pose,
                );
                let rot = pose.bone(thigh).unwrap().rotation;
                if tick == 60 {
                    l0 = rot.x;
                } else {
                    l1 = rot.x;
                }
                gwe_anim::sample_view_pose_into(
                    &lib,
                    &skel,
                    &legacy.curr_frame.pose,
                    mask.weights(),
                    &mut scratch,
                    &mut pose,
                );
                let rot = pose.bone(thigh).unwrap().rotation;
                if tick == 60 {
                    g0 = rot.x;
                } else {
                    g1 = rot.x;
                }
            }
        }
        assert_eq!(layered.sm.state(), AnimState::WalkAim);
        assert_eq!(layered.curr_frame.pose.base.clip, AnimState::Idle, "base stays idle");
        assert_eq!(layered.curr_frame.pose.upper.clip, AnimState::WalkAim);
        assert!(
            layered.curr_frame.pose.replace_weight > 0.99,
            "aim overlay fully faded in: {}",
            layered.curr_frame.pose.replace_weight
        );
        // The layered thigh keeps the idle phase; a frozen clip cannot move it.
        let layered_leg = (l1 - l0).abs();
        let legacy_leg = (g1 - g0).abs();
        assert!(
            layered_leg > 1e-4,
            "layered aim legs must keep moving: thigh quat x {l0} -> {l1}"
        );
        assert!(
            legacy_leg < 1e-6,
            "legacy aim clip freezes the legs: {g0} -> {g1}"
        );

        // Seam and grip of the composed pose: hierarchy finite, spine1 ->
        // spine2 relation intact, the right hand reaches the spine at a
        // plausible arm length; unmasked bones keep the base layer pose.
        gwe_anim::sample_view_pose_into(
            &lib,
            &skel,
            &layered.curr_frame.pose,
            mask.weights(),
            &mut scratch,
            &mut pose,
        );
        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        gwe_anim::compute_global_matrices(&skel, &pose, &mut globals);
        assert!(globals
            .iter()
            .all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
        let expected_parent = globals[spine1] * pose.bone(spine2).unwrap().to_mat4();
        let seam = (globals[spine2] - expected_parent).to_cols_array();
        assert!(seam.iter().all(|v| v.abs() < 1e-4), "spine seam mismatch: {seam:?}");
        let reach = (globals[r_hand].transform_point3(Vec3::ZERO)
            - globals[spine2].transform_point3(Vec3::ZERO))
        .length();
        assert!(reach > 0.05 && reach < 1.0, "hand reach {reach}");
        gwe_anim::sample_layer_pose_into(
            &lib,
            &skel,
            &layered.curr_frame.pose.base,
            &mut scratch.base,
            &mut base_pose,
        );
        for bone in 0..skel.bone_count() {
            if mask.weight(bone) == 0.0 {
                assert!(
                    bone_delta(&pose, &base_pose, bone) < 1e-4,
                    "masked-out bone {} changed by aim",
                    skel.bone_name(bone)
                );
            }
        }

        // --- running fire: the base legs keep their stride phase (a shot does
        // not reset them), the overlay is the Fire clip; Hit is additive and
        // decays to zero.
        let mut actor = SimActor::new(0, true, &lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
        let run = t1_signals(T1_SPEED);
        let mut tick = 0u64;
        let mut pos = Vec3::new(0.0, 0.9, 0.0);
        let mut path = 0.0f32;
        let mut step = |sig: &AnimSignals, actor: &mut SimActor, tick: &mut u64, pos: &mut Vec3, path: &mut f32| {
            *tick += 1;
            let to = *pos + Vec3::new(0.0, 0.0, T1_STEP);
            let pair = move_pair(*tick, *pos, to, *path, 0.0, T1_SPEED);
            *path += T1_STEP;
            *pos = to;
            actor.advance_sim_pair(&lib, &pair, sig, T1_DT, None);
        };
        for _ in 0..30 {
            step(&run, &mut actor, &mut tick, &mut pos, &mut path);
        }
        assert_eq!(actor.sm.state(), AnimState::Run);
        assert_eq!(actor.curr_frame.pose.base.clip, AnimState::Run);
        assert_eq!(actor.curr_frame.pose.base.direction, None, "forward gait");
        assert_eq!(
            gwe_anim::layer_clip(&lib, &actor.curr_frame.pose.base).name,
            "norm_run_fwd_0"
        );
        let dur = lib.clip(AnimState::Run).duration;
        let base_before = actor.curr_frame.pose.base.time;
        let fire = AnimSignals {
            speed: T1_SPEED,
            grounded: true,
            aiming: true,
            firing: true,
            ..Default::default()
        };
        step(&fire, &mut actor, &mut tick, &mut pos, &mut path);
        assert_eq!(actor.sm.state(), AnimState::Fire);
        assert_eq!(actor.curr_frame.pose.upper.clip, AnimState::Fire);
        assert!(actor.curr_frame.pose.replace_weight > 0.0, "fire overlay");
        assert_eq!(actor.curr_frame.pose.additive, 0.0, "fire is not additive");
        let base_after = actor.curr_frame.pose.base.time;
        let expected = (base_before + T1_STEP / T1_SPEED).rem_euclid(dur);
        let d = (base_after - expected).abs();
        assert!(
            d < 1e-4 || (dur - d).abs() < 1e-4,
            "fire must not reset the leg phase: {base_after} vs {expected}"
        );
        let mut prev = base_after;
        for _ in 0..20 {
            step(&fire, &mut actor, &mut tick, &mut pos, &mut path);
            let now = actor.curr_frame.pose.base.time;
            let adv = (now - prev).rem_euclid(dur);
            assert!(adv > 1e-4 && adv < 0.03, "leg phase advanced by {adv}");
            prev = now;
        }
        let hit = AnimSignals {
            speed: T1_SPEED,
            grounded: true,
            aiming: true,
            hit_recent: true,
            ..Default::default()
        };
        step(&hit, &mut actor, &mut tick, &mut pos, &mut path);
        assert_eq!(actor.sm.state(), AnimState::Hit);
        assert!(
            actor.curr_frame.pose.additive > 0.0,
            "hit is an additive flinch: {}",
            actor.curr_frame.pose.additive
        );
        assert_eq!(actor.curr_frame.pose.base.clip, AnimState::Run);
        let base_hit = actor.curr_frame.pose.base.time;
        for _ in 0..40 {
            step(&hit, &mut actor, &mut tick, &mut pos, &mut path);
        }
        let moved = (actor.curr_frame.pose.base.time - base_hit).rem_euclid(dur);
        assert!(moved > 0.3, "base keeps running during the hit: {moved}");
        assert!(
            actor.curr_frame.pose.additive < 1e-3,
            "flinch decays to zero: {}",
            actor.curr_frame.pose.additive
        );
    }

    #[test]
    fn l5_sim_actor_gait_direction_follows_local_velocity() {
        let Some((skel, sm, lib)) = real_hero_parts() else {
            return;
        };
        let mut actor = SimActor::new(0, true, &lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
        let run = t1_signals(T1_SPEED);
        let mut tick = 0u64;
        let mut path = 0.0f32;
        let mut pos = Vec3::new(0.0, 0.9, 0.0);
        let mut advance = |sig: &AnimSignals, actor: &mut SimActor, tick: &mut u64, from: Vec3, to: Vec3, path: &mut f32, step_m: f32| {
            *tick += 1;
            let pair = move_pair(*tick, from, to, *path, 0.0, step_m / T1_DT);
            *path += (to - from).length();
            actor.advance_sim_pair(&lib, &pair, sig, T1_DT, None);
        };
        // Straight forward along +Z (body yaw 0 faces +Z): the own forward cycle.
        for _ in 0..40 {
            let to = pos + Vec3::new(0.0, 0.0, T1_STEP);
            advance(&run, &mut actor, &mut tick, pos, to, &mut path, T1_STEP);
            pos = to;
        }
        assert_eq!(actor.sm.state(), AnimState::Run);
        assert_eq!(actor.sm.direction(), None);
        assert_eq!(actor.curr_frame.pose.base.direction, None);
        assert_eq!(
            gwe_anim::layer_clip(&lib, &actor.curr_frame.pose.base).name,
            "norm_run_fwd_0"
        );
        // 90 degrees: travels +X while the body faces +Z -> right strafe.
        for _ in 0..40 {
            let to = pos + Vec3::new(T1_STEP, 0.0, 0.0);
            advance(&run, &mut actor, &mut tick, pos, to, &mut path, T1_STEP);
            pos = to;
        }
        assert_eq!(actor.sm.state(), AnimState::Run);
        assert_eq!(actor.sm.direction(), Some(LocomotionDirection::Right));
        assert_eq!(actor.curr_frame.pose.base.direction, Some(LocomotionDirection::Right));
        assert_eq!(
            gwe_anim::layer_clip(&lib, &actor.curr_frame.pose.base).name,
            "norm_run_rs_0"
        );
        // 180 degrees: travels -Z in the body frame -> backward cycle.
        for _ in 0..40 {
            let to = pos - Vec3::new(0.0, 0.0, T1_STEP);
            advance(&run, &mut actor, &mut tick, pos, to, &mut path, T1_STEP);
            pos = to;
        }
        assert_eq!(actor.sm.direction(), Some(LocomotionDirection::Backward));
        assert_eq!(
            gwe_anim::layer_clip(&lib, &actor.curr_frame.pose.base).name,
            "norm_run_back_0"
        );
        // Left strafe at walking speed -> the walk `ls` cycle.
        let walk = AnimSignals {
            speed: 1.2,
            grounded: true,
            walk_speed: RUN_ENTER_SPEED,
            move_speed: 0.25,
            ..Default::default()
        };
        let step_w = 1.2 * T1_DT;
        for _ in 0..40 {
            let to = pos - Vec3::new(step_w, 0.0, 0.0);
            advance(&walk, &mut actor, &mut tick, pos, to, &mut path, step_w);
            pos = to;
        }
        assert_eq!(actor.sm.state(), AnimState::Walk);
        assert_eq!(actor.sm.direction(), Some(LocomotionDirection::Left));
        assert_eq!(
            gwe_anim::layer_clip(&lib, &actor.curr_frame.pose.base).name,
            "norm_walk_ls_0"
        );
    }

    #[test]
    fn l3_l5_sim_view_defaults_to_layers_and_switches_to_legacy() {
        if !std::path::Path::new(REAL_ROOT).exists() {
            eprintln!("skip: {REAL_ROOT} is not present");
            return;
        }
        let mut view = SimNpcView::load(REAL_ROOT, 4).expect("load sim view");
        assert_eq!(view.layer_profile(), LayerProfile::UPPER_BODY);
        assert_eq!(view.layer_mask_bones(), 34);
        assert_eq!(view.directional_gait_count(), 8);
        view.inputs.version = Some((1, 1, Instant::now(), 0));
        view.set_layer_profile(LayerProfile::LEGACY);
        assert!(view.inputs.version.is_none());
        assert_eq!(view.layer_profile(), LayerProfile::LEGACY);
        assert_eq!(view.layer_mask_bones(), 0);
        assert_eq!(view.layer_mask_cache_len(), 1, "old mask released");
        view.set_layer_profile(LayerProfile::UPPER_BODY);
        assert_eq!(view.layer_mask_bones(), 34);
        assert_eq!(view.layer_mask_cache_len(), 1, "only the active mask kept");
    }

    // ---- plan 63/W8: shared upper-body mask, no per-actor name lookups ----

    fn w8_sm_params() -> SmParams {
        use gwe_assets_xray::skeleton::{SmBone, SmPart};
        SmParams {
            version: 4,
            parts: vec![
                SmPart {
                    name: "legs".to_owned(),
                    bones: vec![SmBone {
                        name: "root".to_owned(),
                        slot: 0,
                    }],
                },
                SmPart {
                    name: "torso".to_owned(),
                    bones: vec![SmBone {
                        name: "ROOT".to_owned(),
                        slot: 0,
                    }],
                },
            ],
            motion_defs: Vec::new(),
            slot_count: 1,
        }
    }

    #[test]
    fn w8_shared_mask_builds_once_and_lookups_do_not_scale_with_actors() {
        let lib = t1_library();
        let skel = t1_skeleton();
        let sm = w8_sm_params();
        let profile = LayerProfile::UPPER_BODY;

        // N = 1: one build, one name lookup (the torso bone).
        let mut cache_one = LayerMaskCache::new();
        let mask_one = cache_one.get_or_build(&skel, Some(&sm), profile);
        let lookups_one = cache_one.name_lookups();
        assert_eq!(cache_one.builds(), 1);
        assert!(lookups_one > 0, "mask construction looked up bones");
        let actor_one = SimActor::with_mask(0, true, &lib, profile, Arc::clone(&mask_one));

        // N = 256: same single build and the same number of name lookups.
        let mut cache_many = LayerMaskCache::new();
        let shared = cache_many.get_or_build(&skel, Some(&sm), profile);
        let mut actors = Vec::with_capacity(256);
        for i in 0..256usize {
            let mask = cache_many.get_or_build(&skel, Some(&sm), profile);
            assert!(Arc::ptr_eq(&mask, &shared));
            actors.push(SimActor::with_mask(
                i,
                true,
                &lib,
                profile,
                mask,
            ));
        }
        assert_eq!(cache_many.builds(), 1, "one mask per unique combination");
        assert_eq!(cache_many.len(), 1);
        assert_eq!(
            cache_many.name_lookups(),
            lookups_one,
            "name lookups independent of the actor count"
        );
        assert!(cache_many.name_lookups() < 256);
        assert_eq!(cache_many.hits(), 256, "one build, every later request a hit");
        for a in &actors {
            assert!(
                Arc::ptr_eq(a.sm.mask_shared(), &shared),
                "every actor shares the same mask allocation"
            );
            assert_eq!(a.sm.mask().weights(), shared.weights());
        }
        // The shared mask equals the per-actor construction path (57B).
        let own = LayerMask::from_smparams(&skel, &sm, profile.upper_parts);
        assert_eq!(own, *mask_one);
        assert_eq!(own.weights(), shared.weights());

        // Profile switch builds a new mask and releases the old version.
        cache_many.retain_profile(LayerProfile::LEGACY);
        assert_eq!(cache_many.len(), 0, "superseded mask version released");
        let legacy = cache_many.get_or_build(&skel, Some(&sm), LayerProfile::LEGACY);
        assert!(legacy.is_empty());
        assert_eq!(cache_many.builds(), 2);

        // Behaviour parity with the per-actor `LayeredAnimator::new` path:
        // same transitions, poses, directions and events over a run.
        let mut legacy_own = SimActor::new(0, true, &lib, &skel, Some(&sm), profile);
        let mut layered_shared = SimActor::with_mask(0, true, &lib, profile, Arc::clone(&shared));
        let mut tick = 0u64;
        let mut x = 0.0f32;
        let sig = t1_signals(T1_SPEED);
        for _ in 0..30 {
            tick += 1;
            x += T1_STEP;
            let pair = t1_route_pair(tick, T1_SPEED);
            legacy_own.advance_sim_pair(&lib, &pair, &sig, T1_DT, None);
            layered_shared.advance_sim_pair(&lib, &pair, &sig, T1_DT, None);
            assert_eq!(legacy_own.sm.state(), layered_shared.sm.state());
            assert_eq!(legacy_own.sm.direction(), layered_shared.sm.direction());
            assert_eq!(legacy_own.sm.transitions(), layered_shared.sm.transitions());
            assert_eq!(legacy_own.sm.events(), layered_shared.sm.events());
            assert_eq!(legacy_own.curr_frame.pose, layered_shared.curr_frame.pose);
        }
        let _ = (x, actor_one);
    }

    // ---- plan 63/G4: batch limits checked before sampling/allocating ------

    #[test]
    fn g4_skinned_batch_limits_are_checked_before_allocation() {
        // 47-bone hero rig: 128 MiB binding limit -> 44 620 poses.
        assert_eq!(max_skinned_batch_instances(47), 44_620);
        assert!(check_skinned_batch_need(44_620, 47).is_ok());
        let err = check_skinned_batch_need(44_621, 47).unwrap_err();
        assert!(err.contains("storage") || err.contains("binding"), "{err}");
        // Enormous input is rejected by checked arithmetic, no allocation.
        assert!(check_skinned_batch_need(usize::MAX, 47).is_err());
        assert!(check_skinned_batch_need(1, usize::MAX).is_err());
        assert_eq!(max_skinned_batch_instances(0), 0);
        assert_eq!(max_skinned_batch_instances(gwe_render::SKIN_MAX_BONES + 1), 0);
        // Small counts fit; zero poses are always valid (empty batch).
        assert!(check_skinned_batch_need(0, 47).is_ok());
        assert!(check_skinned_batch_need(1, 47).is_ok());
        assert!(check_skinned_batch_need(256, 47).is_ok());
        // More bones -> fewer poses.
        assert!(max_skinned_batch_instances(256) < max_skinned_batch_instances(47));
    }

    #[test]
    fn g4_sim_view_load_sequence_rejects_over_limit_without_palettes() {
        if !std::path::Path::new(REAL_ROOT).exists() {
            eprintln!("skip: {REAL_ROOT} is not present");
            return;
        }
        let limit = max_skinned_batch_instances(47);
        // 1 -> limit+1 -> 0 -> 1.
        let one = SimNpcView::load(REAL_ROOT, 1).expect("limit 1");
        assert_eq!(one.max_instances(), 1);
        assert_eq!(one.palette_slots(), 0, "no per-limit palette reserve");
        let err = match SimNpcView::load(REAL_ROOT, limit + 1) {
            Ok(_) => panic!("limit+1 must be rejected before the scene starts"),
            Err(e) => e,
        };
        assert!(err.contains("rejected"), "{err}");
        let zero = SimNpcView::load(REAL_ROOT, 0).expect("limit 0");
        assert_eq!(zero.max_instances(), 0);
        assert_eq!(zero.palette_slots(), 0);
        let again = SimNpcView::load(REAL_ROOT, 1).expect("limit 1 again");
        assert_eq!(again.palette_slots(), 0);
        // Huge limit is refused without allocating per-limit buffers.
        let t = std::time::Instant::now();
        assert!(SimNpcView::load(REAL_ROOT, usize::MAX).is_err());
        assert!(t.elapsed().as_secs_f64() < 5.0, "huge limit rejected fast");
    }
}
