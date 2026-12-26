//! Sim-driven skinned NPCs: renders the agents of `gwe_headless::sim::WorldSim`
//! with the hero model and the idle/run clips already used by the decorative
//! [`crate::npc::NpcSystem`]: the same state-clip library (`gwe-anim`
//! `AnimLibrary` decoded from `stalker_animation.omf`; idle/walk/run/aim/fire/
//! reload/hit/death/jump) and one `AnimationStateMachine` per agent, fed with
//! the agent's movement speed and (when `--combat` is on) its combat signals
//! (alive, hp drop, magazine drop, target).
//!
//! Every frame the simulation agents are culled (max distance from the camera +
//! sphere-vs-frustum-cone test around the Primary camera, radius ~0.7 m), the
//! nearest `--sim-render` surviving agents are selected, their state machines
//! advance and their skinning palettes are sampled with the cross-faded state
//! clips. All selected instances are uploaded through
//! [`Renderer::set_skinned_batch`]: one storage-buffer batch, one draw call for
//! the whole visible set (palettes in one storage buffer, transforms/tints in
//! another). The GPU does the skinning.
//!
//! Steady-state updates reuse the actor state/selection/palette/model buffers
//! and build the transient `ActorAnim`/`SkinnedInstance` views on the stack
//! (`STACK_INSTANCES` = 256) so a cull/update performs no heap allocation for
//! the typical render budget.

use std::f32::consts::TAU;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_anim::{
    sample_skinning_batch, ActorAnim, AnimLibrary, AnimSignals, AnimState,
    AnimationStateMachine, MAX_STRIDE_RATE, MIN_STRIDE_RATE, TimeWrap, WALK_STRIDE_SPEED,
};
use gwe_headless::sim::{AgentSnapshotPair, AgentTickSnapshot, WorldSim};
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
/// Duration of the `Fire` state after a magazine drop (a shot), seconds.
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
pub const CULL_RADIUS: f32 = 0.7;
/// Height of the culling sphere centre above the feet (m, ~torso).
const CHEST_HEIGHT: f32 = 1.1;
/// Agent positions above this count are culled with `rayon`.
const PARALLEL_THRESHOLD: usize = 32;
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
        if along - self.radius > self.max_distance {
            return CullClass::Distance;
        }
        // Behind the eye (with the sphere radius as slack).
        if along < -self.radius {
            return CullClass::Frustum;
        }
        // Cone test in the camera basis, inflated by the sphere radius (a
        // conservative slab test: a sphere crossing a side plane is kept).
        let lateral_x = d.dot(self.right).abs();
        let lateral_y = d.dot(self.up).abs();
        let along = along.max(0.0);
        if lateral_x > self.tan_half_h * along + self.radius
            || lateral_y > self.tan_half_v * along + self.radius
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

/// Culls `positions` (agent id + feet position) and selects the nearest
/// `limit` visible agents. `classified` and `candidates` are reused scratch
/// buffers (no allocation once warm). Positions above [`PARALLEL_THRESHOLD`]
/// are classified with `rayon`.
fn select_agents(
    positions: &[(usize, Vec3)],
    cull: &SimCull,
    limit: usize,
    classified: &mut Vec<(f32, usize, u8)>,
    candidates: &mut Vec<(f32, usize)>,
) -> SelectStats {
    classified.clear();
    let classify = |&(agent, feet): &(usize, Vec3)| -> (f32, usize, u8) {
        let center = feet + Vec3::Y * CHEST_HEIGHT;
        let d2 = center.distance_squared(cull.eye);
        let class = cull.classify(center) as u8;
        (d2, agent, class)
    };
    if positions.len() > PARALLEL_THRESHOLD {
        positions
            .par_iter()
            .map(classify)
            .collect_into_vec(&mut *classified);
    } else {
        classified.extend(positions.iter().map(classify));
    }

    let mut stats = SelectStats {
        total: positions.len(),
        ..Default::default()
    };
    candidates.clear();
    for &(d2, agent, class) in classified.iter() {
        match class {
            0 => {
                stats.in_cone += 1;
                candidates.push((d2, agent));
            }
            1 => stats.culled_distance += 1,
            _ => stats.culled_frustum += 1,
        }
    }
    candidates.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
    });
    if candidates.len() > limit {
        candidates.truncate(limit);
    }
    stats.visible = candidates.len();
    stats
}

/// Remote network player rendered as a skinned actor (wave 22B, produced from
/// `gwe_net_session::net_app::players::RemotePlayerView`; the type itself moved to the
/// shared session crate in wave 23A and is re-exported here for the renderer).
pub use gwe_net_session::net_app::players::RemoteActorView;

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
    /// Draw calls used by the skinned batch (1 when something is drawn).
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

/// Animation pose of one actor at a completed snapshot (plan 57 T1): clips,
/// clip times and cross-fade weight, independent from the mutable state
/// machine so two completed ticks can be interpolated at render time.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SimPose {
    /// Primary clip state (`lib.clip(clip)`).
    clip: AnimState,
    /// Primary clip time (seconds).
    time: f32,
    /// Cross-fade target clip state while fading.
    fade_clip: Option<AnimState>,
    /// Cross-fade target clip time (seconds).
    fade_time: f32,
    /// Cross-fade weight toward `fade_clip` (`0..=1`).
    fade: f32,
}

impl Default for SimPose {
    fn default() -> Self {
        Self {
            clip: AnimState::Idle,
            time: 0.0,
            fade_clip: None,
            fade_time: 0.0,
            fade: 0.0,
        }
    }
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
    tint: [f32; 4],
    /// Animation state machine (per-state clip from the OMF library,
    /// cross-fade, clip events).
    sm: AnimationStateMachine,
    /// Remaining time of the `Fire` pulse (magazine drop), seconds.
    fire_timer: f32,
    /// Remaining time of the `Hit` pulse (hp drop), seconds.
    hit_timer: f32,
    /// Combat signals of the previous frame.
    prev_hp: f32,
    prev_ammo: u32,
    prev_alive: bool,
    /// Combat signals primed from the sim.
    signals_primed: bool,
    /// Plan 57 T1: last completed simulation tick processed into `sm`.
    anim_tick: u64,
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
}

impl SimActor {
    fn new(agent: usize, own_texture: bool, lib: &AnimLibrary) -> Self {
        let fi = agent as f32;
        let tint = if own_texture {
            const SHADES: [f32; 6] = [1.0, 0.94, 0.90, 0.97, 0.86, 0.93];
            let s = SHADES[agent % SHADES.len()];
            [s, s, s, 1.0]
        } else {
            TINTS[agent % TINTS.len()]
        };
        let mut sm = AnimationStateMachine::new(lib);
        // Decorrelate the actors: spread them over the idle clip.
        sm.seek(lib, 0.37 * fi);
        Self {
            tint,
            sm,
            fire_timer: 0.0,
            hit_timer: 0.0,
            prev_hp: 0.0,
            prev_ammo: 0,
            prev_alive: true,
            signals_primed: false,
            anim_tick: 0,
            motion_epoch: 0,
            last_path: 0.0,
            actual_speed: 0.0,
            intent_speed: 0.0,
            prev_frame: SimActorFrame::default(),
            curr_frame: SimActorFrame::default(),
            primed: false,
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
        let pose = interpolate_pose(lib, &self.prev_frame.pose, &self.curr_frame.pose, a);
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

/// Interpolates one clip time between two completed ticks (plan 57 T1):
/// looping clips advance forward across the cycle boundary, clamped one-shot
/// clips interpolate inside `0..=duration`. `alpha = 0` returns `prev`,
/// `alpha = 1` returns `curr` (no per-frame phase accumulation).
fn lerp_clip_time(prev: f32, curr: f32, alpha: f32, duration: f32, wrap: TimeWrap) -> f32 {
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let prev = if prev.is_finite() { prev } else { 0.0 };
    let curr = if curr.is_finite() { curr } else { 0.0 };
    if a <= 0.0 {
        return prev;
    }
    if a >= 1.0 {
        return curr;
    }
    if !(duration.is_finite() && duration > 0.0) {
        return prev + (curr - prev) * a;
    }
    match wrap {
        TimeWrap::Loop => {
            let p = prev.rem_euclid(duration);
            let c = curr.rem_euclid(duration);
            let mut delta = c - p;
            if delta < 0.0 {
                delta += duration;
            }
            // A reset of the same clip (time jumping backwards by more than
            // half a cycle) is not a forward phase step: snap to `curr`.
            if delta > 0.5 * duration {
                return c;
            }
            (p + delta * a).rem_euclid(duration)
        }
        TimeWrap::Clamp => {
            let p = prev.clamp(0.0, duration);
            let c = curr.clamp(0.0, duration);
            p + (c - p) * a
        }
    }
}

/// Interpolates two completed-tick poses at `alpha` (plan 57 T1): primary
/// clip time across the cycle boundary, cross-fade weight/time ramping
/// linearly; a clip change snaps to the current pose (no cross-clip phase
/// interpolation).
fn interpolate_pose(lib: &AnimLibrary, prev: &SimPose, curr: &SimPose, alpha: f32) -> SimPose {
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if prev.clip != curr.clip {
        // The cross-fade finished in this tick: the previous pose still has the
        // outgoing clip as primary with the new clip as fade target. Complete
        // the fade toward the current pose instead of snapping one tick early.
        if curr.fade_clip.is_none() && prev.fade_clip == Some(curr.clip) {
            let fclip = lib.clip(curr.clip);
            return SimPose {
                clip: prev.clip,
                time: prev.time,
                fade_clip: Some(curr.clip),
                fade_time: lerp_clip_time(
                    prev.fade_time,
                    curr.time,
                    a,
                    fclip.duration,
                    fclip.wrap(),
                ),
                fade: prev.fade + (1.0 - prev.fade) * a,
            };
        }
        return *curr;
    }
    let clip = lib.clip(curr.clip);
    let wrap = clip.wrap();
    let mut out = SimPose {
        clip: curr.clip,
        time: lerp_clip_time(prev.time, curr.time, a, clip.duration, wrap),
        fade_clip: None,
        fade_time: 0.0,
        fade: 0.0,
    };
    match (prev.fade_clip, curr.fade_clip) {
        (Some(pf), Some(cf)) if pf == cf => {
            let fclip = lib.clip(cf);
            out.fade_clip = Some(cf);
            out.fade_time =
                lerp_clip_time(prev.fade_time, curr.fade_time, a, fclip.duration, fclip.wrap());
            out.fade = prev.fade + (curr.fade - prev.fade) * a;
        }
        (_, Some(cf)) => {
            // Fade started in this tick: weight and target time ramp from 0.
            out.fade_clip = Some(cf);
            out.fade_time = curr.fade_time * a;
            out.fade = curr.fade * a;
        }
        (Some(pf), None) => {
            // Fade cancelled/ended on the same primary clip: fade out.
            out.fade_clip = Some(pf);
            out.fade_time = prev.fade_time;
            out.fade = prev.fade * (1.0 - a);
        }
        (None, None) => {}
    }
    out
}

/// Resolves a clip reference of `lib` back to a state whose clip it is
/// (fallback states share the clip of their fallback and render identically).
fn clip_state_of(lib: &AnimLibrary, clip: &gwe_anim::AnimationClip) -> AnimState {
    for state in AnimState::ALL {
        if std::ptr::eq(lib.clip(state), clip) {
            return state;
        }
    }
    AnimState::Idle
}

/// Captures the current animation pose descriptor of a state machine in the
/// same shape as `actor_anim` (primary clip/time + optional cross-fade).
fn capture_pose(
    sm: &AnimationStateMachine,
    lib: &AnimLibrary,
    skeleton: &gwe_anim::Skeleton,
) -> SimPose {
    let anim = sm.actor_anim(lib, skeleton);
    SimPose {
        clip: clip_state_of(lib, anim.clip),
        time: if anim.time.is_finite() { anim.time } else { 0.0 },
        fade_clip: anim.fade_clip.map(|c| clip_state_of(lib, c)),
        fade_time: if anim.fade_time.is_finite() {
            anim.fade_time
        } else {
            0.0
        },
        fade: if anim.fade.is_finite() {
            anim.fade.clamp(0.0, 1.0)
        } else {
            0.0
        },
    }
}

/// Builds the batch animation view of a rendered pose (same clip references
/// the state machine would expose).
fn anim_from_pose<'a>(
    pose: &SimPose,
    lib: &'a AnimLibrary,
    skeleton: &'a gwe_anim::Skeleton,
) -> ActorAnim<'a> {
    ActorAnim {
        skeleton,
        clip: lib.clip(pose.clip),
        time: pose.time,
        fade_clip: pose.fade_clip.map(|s| lib.clip(s)),
        fade_time: pose.fade_time,
        fade: pose.fade,
    }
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

/// Advances the state machine by one completed simulation tick (plan 57
/// L2/T1): the locomotion clip time follows the achieved horizontal path
/// (`delta_path / v_ref`), one-shots and the cross-fade advance in real tick
/// time. Below the `MIN_STRIDE_RATE` floor the real time passed to the update
/// is scaled so the clip advances by exactly the requested path instead of
/// creeping at the clamp floor.
fn advance_sm_one_tick(
    sm: &mut AnimationStateMachine,
    lib: &AnimLibrary,
    sig: &AnimSignals,
    dt: f32,
    delta_path: f32,
) {
    let dt = if dt.is_finite() && dt > 0.0 {
        dt
    } else {
        return;
    };
    let target = sig.target_state();
    let own_locomotion = target.is_locomotion() && !lib.is_fallback(target);
    let v_ref = lib.locomotion_profile().v_ref(target);
    if let (true, Some(vref)) = (own_locomotion, v_ref) {
        if vref > 0.0 {
            let desired = (delta_path.max(0.0) / vref).clamp(0.0, MAX_STRIDE_RATE * dt);
            let min_clip = MIN_STRIDE_RATE * dt;
            let (dt_eff, rate) = if desired >= min_clip {
                (dt, (desired / dt).clamp(MIN_STRIDE_RATE, MAX_STRIDE_RATE))
            } else {
                (desired / MIN_STRIDE_RATE, MIN_STRIDE_RATE)
            };
            let _ = sm.update_with_rate(lib, sig, dt_eff, rate);
            return;
        }
    }
    let _ = sm.update_with_rate(lib, sig, dt, 1.0);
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
    /// Advances the actor's animation from the simulation's completed-tick
    /// snapshot pair (plan 57 L2/T1). Frames are shifted to the pair's
    /// `prev`/`curr` snapshots on every accepted tick, including frames that
    /// caught up several ticks; a history break (teleport, respawn, load,
    /// long cull span) installs two identical snapshots and never replays the
    /// skipped phase.
    fn advance_sim_pair(
        &mut self,
        lib: &AnimLibrary,
        skeleton: &gwe_anim::Skeleton,
        pair: &AgentSnapshotPair,
        sig: &AnimSignals,
        tick_dt: f32,
    ) {
        let tick_dt = if tick_dt.is_finite() && tick_dt > 0.0 {
            tick_dt
        } else {
            1.0 / 60.0
        };
        if !self.primed {
            // First pair seen by this actor: start from the simulation origin
            // (tick 0, path 0), run the state selection once and then replay
            // every accepted tick up to the pair (a first frame that batched
            // several ticks keeps the same phase as one tick per frame).
            self.anim_tick = 0;
            self.last_path = 0.0;
            self.motion_epoch = pair.epoch;
            self.primed = true;
            let rate = lib.stride_rate(sig.target_state(), 0.0);
            let _ = self.sm.update_with_rate(lib, sig, 0.0, rate);
            if pair.prev.tick >= pair.curr.tick {
                let pose = capture_pose(&self.sm, lib, skeleton);
                let frame = frame_from_snapshot(&pair.curr, pose);
                self.prev_frame = frame;
                self.curr_frame = frame;
                self.anim_tick = pair.curr.tick;
                self.last_path = finite_nonneg(pair.curr.path);
                self.actual_speed = finite_nonneg(pair.actual_speed);
                self.intent_speed = finite_nonneg(pair.intent_speed);
                return;
            }
        }
        if pair.curr.tick == self.anim_tick && pair.epoch == self.motion_epoch {
            // Frame without a completed tick: keep the pose, refresh readouts.
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            return;
        }
        let history_break = pair.epoch != self.motion_epoch
            || pair.curr.tick < self.anim_tick
            || pair.curr.tick - self.anim_tick > MAX_CATCHUP_TICKS;
        if history_break {
            // Teleport / recovery / respawn / F9 load: two identical snapshots,
            // state selection updated without advancing the phase.
            let rate = lib.stride_rate(sig.target_state(), 0.0);
            let _ = self.sm.update_with_rate(lib, sig, 0.0, rate);
            let pose = capture_pose(&self.sm, lib, skeleton);
            let frame = frame_from_snapshot(&pair.curr, pose);
            self.prev_frame = frame;
            self.curr_frame = frame;
            self.anim_tick = pair.curr.tick;
            self.last_path = finite_nonneg(pair.curr.path);
            self.motion_epoch = pair.epoch;
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            return;
        }
        if pair.prev.tick >= pair.curr.tick {
            // Identical snapshot pair (history snapped by the sim): advance the
            // accepted ticks once, then both render frames are the same.
            let ticks = pair.curr.tick.saturating_sub(self.anim_tick);
            if ticks > 0 {
                let delta = (finite_nonneg(pair.curr.path) - self.last_path).max(0.0);
                let per_tick = delta / ticks as f32;
                for _ in 0..ticks {
                    advance_sm_one_tick(&mut self.sm, lib, sig, tick_dt, per_tick);
                }
            }
            let pose = capture_pose(&self.sm, lib, skeleton);
            let frame = frame_from_snapshot(&pair.curr, pose);
            self.prev_frame = frame;
            self.curr_frame = frame;
            self.anim_tick = pair.curr.tick;
            self.last_path = finite_nonneg(pair.curr.path);
            self.motion_epoch = pair.epoch;
            self.actual_speed = finite_nonneg(pair.actual_speed);
            self.intent_speed = finite_nonneg(pair.intent_speed);
            return;
        }
        // Hidden ticks between the last processed tick and `pair.prev` (a
        // frame that ran several ticks): distributed evenly; the render pair
        // itself always uses the exact last tick `prev -> curr`.
        let hidden = pair.prev.tick.saturating_sub(self.anim_tick);
        if hidden > 0 {
            let hidden_delta = (finite_nonneg(pair.prev.path) - self.last_path).max(0.0);
            let per_tick = hidden_delta / hidden as f32;
            for _ in 0..hidden {
                advance_sm_one_tick(&mut self.sm, lib, sig, tick_dt, per_tick);
            }
        }
        let pose_prev = capture_pose(&self.sm, lib, skeleton);
        self.prev_frame = frame_from_snapshot(&pair.prev, pose_prev);
        let last_delta =
            (finite_nonneg(pair.curr.path) - finite_nonneg(pair.prev.path)).max(0.0);
        advance_sm_one_tick(&mut self.sm, lib, sig, tick_dt, last_delta);
        let pose_curr = capture_pose(&self.sm, lib, skeleton);
        self.curr_frame = frame_from_snapshot(&pair.curr, pose_curr);
        self.anim_tick = pair.curr.tick;
        self.last_path = finite_nonneg(pair.curr.path);
        self.motion_epoch = pair.epoch;
        self.actual_speed = finite_nonneg(pair.actual_speed);
        self.intent_speed = finite_nonneg(pair.intent_speed);
    }
}

/// Sim-driven skinned NPC renderer (owns the loaded model + actor states).
pub struct SimNpcView {
    model: NpcModel,
    /// `true` when the model's own DDS textures were loaded (neutral tints).
    own_texture: bool,
    max_instances: usize,
    /// Per-agent animation state (grows with the simulation agent count).
    states: Vec<SimActor>,
    /// Reused scratch: `(agent, feet)` of every agent with a finite position.
    positions: Vec<(usize, Vec3)>,
    /// Reused dense buffer: feet position per agent (index == agent id).
    feet_buf: Vec<Vec3>,
    /// `1` when `feet_buf[i]` holds a finite position this frame.
    feet_valid: Vec<u8>,
    /// Reused scratch: `(distance_sq, agent, class)` of the last cull pass.
    classified: Vec<(f32, usize, u8)>,
    /// Reused scratch: nearest visible `(distance_sq, agent)` pairs.
    candidates: Vec<(f32, usize)>,
    /// Agents selected for rendering this frame (nearest first).
    selected: Vec<usize>,
    /// Skinning palettes, one reusable `Vec<Mat4>` per render slot.
    palettes: Vec<Vec<Mat4>>,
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
    /// Minimum actual speed (m/s) at which the walk clip leaves the stride
    /// clamp floor (`v_ref * MIN_STRIDE_RATE`); below it the actor stands.
    walk_min_speed: f32,
    /// Last completed sim tick observed (combat pulse timer decay).
    last_sim_tick: u64,
    /// `last_sim_tick` is initialized.
    sim_tick_primed: bool,
}

impl SimNpcView {
    /// Loads the hero model (mesh + skeleton + idle/run clips) once.
    pub fn load(root_path: &str, max_instances: usize) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        let own_texture = model.has_own_texture();
        let walk_vref = model
            .library
            .locomotion_profile()
            .v_ref(AnimState::Walk)
            .unwrap_or(WALK_STRIDE_SPEED);
        let walk_min_speed = (walk_vref * MIN_STRIDE_RATE).max(0.05);
        Ok(Self {
            model,
            own_texture,
            max_instances,
            states: Vec::new(),
            positions: Vec::new(),
            feet_buf: Vec::new(),
            feet_valid: Vec::new(),
            classified: Vec::new(),
            candidates: Vec::new(),
            selected: Vec::new(),
            palettes: vec![Vec::new(); max_instances],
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
            walk_min_speed,
            last_sim_tick: 0,
            sim_tick_primed: false,
        })
    }

    pub fn report(&self) -> &[String] {
        self.model.report()
    }

    /// Agents rendered by the last [`SimNpcView::update`] (`0` before it).
    pub fn rendered_last(&self) -> u32 {
        self.last_select.visible as u32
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
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("sim/npc_attach");
        let (note, texture) = self.model.resolve_texture(level_texture);
        report.push(format!("sim npc texture: {note}"));
        let stats = renderer
            .set_skinned_mesh(&self.model.mesh, &texture)
            .map_err(|e| format!("set_skinned_mesh: {e}"))?;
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

    /// Culls and selects agents, updates yaw/speed/run weights, samples the
    /// skinning palettes and uploads all selected instances as one skinned
    /// batch (`Renderer::set_skinned_batch`).
    /// `cull` is built from the Primary camera (see [`SimCull::from_primary`]);
    /// no allocation happens per frame once the buffers are warm and the
    /// selected count fits [`STACK_INSTANCES`].
    /// Outside the window (headless: one fixed tick per frame, no residual)
    /// the current completed tick is rendered (`alpha = 1`).
    pub fn update(
        &mut self,
        dt: f32,
        sim: &WorldSim,
        cull: SimCull,
        renderer: &mut Renderer,
    ) -> Result<SimNpcFrameStats, String> {
        self.update_with_remote(dt, 1.0, Some(sim), &[], cull, renderer)
    }

    /// Like [`SimNpcView::update`] but also renders `remote` network player actors (wave 22B)
    /// and accepts `sim = None` (a client that only displays remote players): remote actors are
    /// appended after the simulation agents and share the same cull, animation state machine and
    /// skinned batch.
    /// `alpha` (`0..=1`, [`crate::sim_app::SimRuntime::alpha`]) interpolates
    /// the two completed simulation snapshots of every agent (root position,
    /// yaw by the short arc, clip phase across the cycle boundary; plan 57
    /// T1). Remote players use the network representation time (`dt`).
    pub fn update_with_remote(
        &mut self,
        dt: f32,
        alpha: f32,
        sim: Option<&WorldSim>,
        remote: &[RemoteActorView],
        cull: SimCull,
        renderer: &mut Renderer,
    ) -> Result<SimNpcFrameStats, String> {
        let _z = gwe_profiler::zone!("sim/npc_update");
        if !self.placed {
            return Ok(SimNpcFrameStats::default());
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.elapsed += dt;
        self.last_distance = cull.max_distance;

        // --- collect agent positions ---------------------------------------
        let n = sim.map_or(0, |sim| sim.agent_count());
        let total = n + remote.len();
        if self.states.len() < total {
            let own_texture = self.own_texture;
            let lib = &self.model.library;
            for i in self.states.len()..total {
                self.states.push(SimActor::new(i, own_texture, lib));
            }
        }
        self.positions.clear();
        self.feet_buf.clear();
        self.feet_valid.clear();
        self.feet_buf.reserve(total);
        self.feet_valid.reserve(total);
        for i in 0..n {
            let mut feet = Vec3::ZERO;
            let mut ok = 0u8;
            if let Some(pos) = sim.and_then(|sim| sim.character_position(i)) {
                if pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite() {
                    feet = Vec3::new(pos.x, pos.y - CAPSULE_CENTER, pos.z);
                    ok = 1;
                    self.positions.push((i, feet));
                }
            }
            self.feet_buf.push(feet);
            self.feet_valid.push(ok);
        }
        for (k, actor) in remote.iter().enumerate() {
            let index = n + k;
            let mut feet = Vec3::ZERO;
            let mut ok = 0u8;
            if actor.feet.x.is_finite() && actor.feet.y.is_finite() && actor.feet.z.is_finite() {
                feet = actor.feet;
                ok = 1;
                self.positions.push((index, feet));
            }
            self.feet_buf.push(feet);
            self.feet_valid.push(ok);
        }

        // --- distance + frustum cull, nearest-first limit ------------------
        let select = select_agents(
            &self.positions,
            &cull,
            self.max_instances,
            &mut self.classified,
            &mut self.candidates,
        );
        self.selected.clear();
        self.selected
            .extend(self.candidates.iter().map(|&(_, agent)| agent));
        self.last_select = select;
        debug_assert_eq!(self.selected.len(), select.visible);

        // --- state from the simulation positions + combat signals ----------
        let t_sample = Instant::now();
        self.frame_states = [0; AnimState::COUNT];
        // Simulation time elapsed since the previous frame: combat pulse
        // timers decay per accepted tick, never on a frame without a tick
        // (plan 57 T1: zero ticks is not a stop).
        let sim_decay_dt = {
            let mut decay = 0.0f32;
            if let Some(sim) = sim {
                if self.sim_tick_primed {
                    let ticks = sim.tick.saturating_sub(self.last_sim_tick);
                    decay = (ticks as f32 * sim.dt).min(MAX_PULSE_DECAY);
                }
                self.last_sim_tick = sim.tick;
                self.sim_tick_primed = true;
            }
            decay
        };
        if let Some(sim) = sim {
            // Update the combat-signal mirrors of *every* agent, including the
            // ones outside the selection this frame: an agent that fired or
            // was hit while culled must not replay that hp/ammo drop as a fake
            // `Fire`/`Hit` pulse when it returns to view.
            let combat = sim.combat_enabled();
            let count = n.min(self.states.len());
            for i in 0..count {
                let actor = &mut self.states[i];
                let alive = if combat { sim.agent_alive(i) } else { true };
                let hp = if combat { sim.agent_hp(i) } else { 0.0 };
                let ammo = if combat { sim.agent_ammo(i) } else { 0 };
                if !actor.signals_primed {
                    actor.prev_hp = hp;
                    actor.prev_ammo = ammo;
                    actor.prev_alive = alive;
                    actor.signals_primed = true;
                } else if alive && actor.prev_alive {
                    // A magazine drop is a shot, a hp drop is a hit.
                    if ammo < actor.prev_ammo {
                        actor.fire_timer = FIRE_PULSE;
                    }
                    if hp + 0.5 < actor.prev_hp {
                        actor.hit_timer = HIT_PULSE;
                    }
                }
                actor.prev_hp = hp;
                actor.prev_ammo = ammo;
                actor.prev_alive = alive;
                actor.fire_timer = (actor.fire_timer - sim_decay_dt).max(0.0);
                actor.hit_timer = (actor.hit_timer - sim_decay_dt).max(0.0);
            }
        }
        {
            let lib = &self.model.library;
            let skeleton = &self.model.skeleton;
            let states = &mut self.states;
            let selected = &self.selected;
            let transitions = &mut self.transitions;
            let frame_states = &mut self.frame_states;
            let feet_valid = &self.feet_valid;
            let walk_min_speed = self.walk_min_speed;
            let combat = sim.map_or(false, |sim| sim.combat_enabled());
            for &agent in selected.iter() {
                if feet_valid.get(agent).copied().unwrap_or(0) == 0 {
                    continue;
                }
                let actor = &mut states[agent];
                if let Some(sim) = sim.filter(|_| agent < n) {
                    let Some(pair) = sim.agent_snapshot_pair(agent) else {
                        continue;
                    };
                    // --- combat signals of the sim (`--combat`) --------------
                    // The hp/ammo deltas and the pulse timers were refreshed
                    // for every agent above; only the state machine consumes
                    // them here (without combat every agent is alive, has no
                    // target and no weapon: only the movement signals drive
                    // the machine).
                    let alive = if combat { sim.agent_alive(agent) } else { true };
                    let aiming = combat && sim.agent_combat_target(agent).is_some();
                    let ammo = if combat { sim.agent_ammo(agent) } else { 0 };
                    let reloading =
                        combat && alive && aiming && ammo == 0 && actor.fire_timer <= 0.0;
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
                        grounded: true,
                        aiming,
                        firing: actor.fire_timer > 0.0,
                        reloading,
                        hit_recent: actor.hit_timer > 0.0,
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
                    actor.advance_sim_pair(lib, skeleton, &pair, &sig, sim.dt);
                    let after_transitions = actor.sm.transitions();
                    if after_transitions > before_transitions {
                        transitions[actor.sm.state().index()] +=
                            after_transitions - before_transitions;
                    }
                } else {
                    // Remote network player actor (wave 22B): the interpolated
                    // view already carries the model yaw, speed and alive flag;
                    // its representation time is the network frame delta.
                    let remote = &remote[agent - n];
                    let r_speed = if remote.speed.is_finite() {
                        remote.speed.max(0.0)
                    } else {
                        0.0
                    };
                    let run_now = matches!(
                        actor.sm.state(),
                        AnimState::Run | AnimState::RunAim
                    );
                    let sig = AnimSignals {
                        speed: r_speed,
                        grounded: true,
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
                    let rate = lib.stride_rate(sig.target_state(), r_speed);
                    let _ = actor.sm.update_with_rate(lib, &sig, dt, rate);
                    let after_transitions = actor.sm.transitions();
                    if after_transitions > before_transitions {
                        transitions[actor.sm.state().index()] +=
                            after_transitions - before_transitions;
                    }
                    let pose = capture_pose(&actor.sm, lib, skeleton);
                    let frame = SimActorFrame {
                        feet: if remote.feet.is_finite() {
                            remote.feet
                        } else {
                            Vec3::ZERO
                        },
                        yaw: if remote.yaw.is_finite() { remote.yaw } else { 0.0 },
                        pose,
                    };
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
                    actor.anim_tick = sim.map_or(0, |s| s.tick);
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

        // --- rendered frames of the selected actors (plan 57 T1) -----------
        let lib = &self.model.library;
        self.models.clear();
        self.render_poses.clear();
        self.models.reserve(count);
        self.render_poses.reserve(count);
        {
            let states = &self.states;
            let selected = &self.selected;
            let models = &mut self.models;
            let render_poses = &mut self.render_poses;
            for &agent in selected.iter() {
                let a = &states[agent];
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
                render_poses.push(frame.pose);
            }
        }

        // --- skinning batch ------------------------------------------------
        let bone_count = self.model.skeleton.bone_count();
        for p in self.palettes.iter_mut().take(count) {
            if p.len() != bone_count {
                p.resize(bone_count, Mat4::IDENTITY);
            }
        }
        {
            let _zs = gwe_profiler::zone!("sim/npc_sample_batch");
            let lib = &self.model.library;
            let skeleton = &self.model.skeleton;
            let render_poses = &self.render_poses;
            let template = ActorAnim {
                skeleton,
                clip: lib.clip(AnimState::Idle),
                time: 0.0,
                fade_clip: None,
                fade_time: 0.0,
                fade: 0.0,
            };
            if count <= STACK_INSTANCES {
                let mut anims = [template; STACK_INSTANCES];
                for i in 0..count {
                    anims[i] = anim_from_pose(&render_poses[i], lib, skeleton);
                }
                sample_skinning_batch(&anims[..count], &mut self.palettes[..count]);
            } else {
                let mut anims: Vec<ActorAnim<'_>> = Vec::with_capacity(count);
                for pose in render_poses.iter() {
                    anims.push(anim_from_pose(pose, lib, skeleton));
                }
                sample_skinning_batch(&anims, &mut self.palettes[..count]);
            }
        }
        self.last_sample_ms = t_sample.elapsed().as_secs_f64() * 1000.0;

        // --- upload the instance batch (one storage-buffer draw call) ------
        let t_upload = Instant::now();
        {
            let states = &self.states;
            let selected = &self.selected;
            let models = &self.models;
            let palettes = &self.palettes;
            let template = SkinnedInstance {
                model: Mat4::IDENTITY,
                tint: [1.0; 4],
                skin: &[],
            };
            if count <= STACK_INSTANCES {
                let mut instances = [template; STACK_INSTANCES];
                for i in 0..count {
                    let a = &states[selected[i]];
                    instances[i] = SkinnedInstance {
                        model: models[i],
                        tint: a.tint,
                        skin: palettes[i].as_slice(),
                    };
                }
                renderer
                    .set_skinned_batch(&instances[..count])
                    .map_err(|e| format!("set_skinned_batch: {e}"))?;
            } else {
                let mut instances: Vec<SkinnedInstance<'_>> = Vec::with_capacity(count);
                for i in 0..count {
                    let a = &states[selected[i]];
                    instances.push(SkinnedInstance {
                        model: models[i],
                        tint: a.tint,
                        skin: palettes[i].as_slice(),
                    });
                }
                renderer
                    .set_skinned_batch(&instances)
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
                let a = &self.states[agent];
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
            "sim npcs: rendered {:.1} avg (last frame {} of up to {}) of {} agents | cull: {} in distance+frustum cone, {:.1} avg culled by distance (>{:.0} m), {:.1} avg outside frustum cone (radius {:.2} m) | 1 skinned batch draw call per frame (storage-buffer instances+palettes) | anim: state machine (last frame states [{}], {} transitions since attach [{}]) clips idle='{}' run='{}' | avg CPU prep {:.3} ms/frame (sample {:.3} ms, palette+batch upload {:.3} ms over {} frames)",
            self.rendered_sum as f64 / frames,
            s.visible,
            self.max_instances,
            s.total,
            s.in_cone,
            self.distance_sum as f64 / frames,
            self.last_distance,
            self.frustum_sum as f64 / frames,
            CULL_RADIUS,
            state_counts_line(&self.frame_states),
            transitions_total,
            state_counts_line(&self.transitions),
            self.idle_clip_name(),
            self.run_clip_name(),
            self.avg_prep_ms(),
            self.avg_sample_ms(),
            self.avg_upload_ms(),
            self.updates
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cull() -> SimCull {
        // Camera at origin looking down -Z, 60 deg vertical FOV, 16:9 aspect.
        let cam = Camera::look_at(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), 60.0);
        SimCull::from_view(&cam, 16.0 / 9.0, 100.0, CULL_RADIUS)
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
    fn select_agents_parallel_matches_sequential_and_counts_rejections() {
        let cull = test_cull();
        // 48 agents: 20 ahead within 50 m (visible), 20 beyond 100 m (distance),
        // 8 behind the camera (frustum). Above PARALLEL_THRESHOLD -> rayon path.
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
        // Deterministic nearest-first order despite the parallel pass.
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

    // ---- plan 57 T1: snapshot-pair presentation -------------------------

    use gwe_anim::{AnimClipSet, AnimationClip, BoneTrack, Skeleton, TimeWrap};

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
    fn t1_skeleton() -> Skeleton {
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

    /// Synthetic animation library with the ten default state clip names
    /// (idle 2 s, walk 1 s, run 0.8 s, ...).
    fn t1_library() -> AnimLibrary {
        let names: [(&str, u32); 10] = [
            ("norm_idle_0", 60),
            ("norm_walk_fwd_0", 30),
            ("norm_run_fwd_0", 24),
            ("norm_torso_0_aim_0", 60),
            ("norm_torso_1_aim_0", 60),
            ("norm_torso_1_attack_0", 10),
            ("norm_torso_1_reload_0", 30),
            ("norm_damage_0", 12),
            ("norm_death_0", 24),
            ("norm_jump_idle", 12),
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

    #[test]
    fn t1_interpolate_pose_handles_clip_boundary_and_fade() {
        let lib = t1_library();
        let run_dur = lib.clip(AnimState::Run).duration;
        assert!(run_dur > 0.0);
        let prev = SimPose {
            clip: AnimState::Run,
            time: run_dur - 0.01,
            fade_clip: None,
            fade_time: 0.0,
            fade: 0.0,
        };
        let curr = SimPose {
            clip: AnimState::Run,
            time: 0.01,
            fade_clip: None,
            fade_time: 0.0,
            fade: 0.0,
        };
        let mid = interpolate_pose(&lib, &prev, &curr, 0.5);
        assert_eq!(mid.clip, AnimState::Run);
        // Forward 0.02 s: halfway is exactly one cycle boundary (0 or run_dur).
        let edge = mid.time;
        assert!(
            edge < 1e-4 || (run_dur - edge).abs() < 1e-4,
            "halfway across the cycle boundary: {edge} (dur {run_dur})"
        );
        // Fade starting in the current tick ramps weight/time from zero.
        let fade = SimPose {
            clip: AnimState::Run,
            time: 0.02,
            fade_clip: Some(AnimState::Walk),
            fade_time: 0.01,
            fade: 0.5,
        };
        let started = interpolate_pose(&lib, &curr, &fade, 0.5);
        assert_eq!(started.fade_clip, Some(AnimState::Walk));
        assert!((started.fade - 0.25).abs() < 1e-6, "fade {}", started.fade);
        assert!((started.fade_time - 0.005).abs() < 1e-6, "fade time {}", started.fade_time);
        // A clip change snaps to the current pose (no cross-clip phase).
        let other = SimPose {
            clip: AnimState::Idle,
            time: 0.7,
            ..SimPose::default()
        };
        let changed = interpolate_pose(&lib, &prev, &other, 0.25);
        assert_eq!(changed, other);
    }

    /// Drives one synthetic 3 m/s straight route through the fixed-step clock
    /// at `fps` until 120 simulation ticks were accepted. Returns the final
    /// snapshot values (tick 120) and the number of frames without a tick.
    fn t1_run_route_fps(
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        fps: u32,
    ) -> ((f32, f32, f32, usize), u32) {
        let mut actor = SimActor::new(0, true, lib);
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
                actor.advance_sim_pair(lib, skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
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
            if frame.pose.clip == AnimState::Run && frame.pose.fade_clip.is_none() {
                let dur = lib.clip(AnimState::Run).duration;
                let expected = (T1_STEP * rt / T1_SPEED).rem_euclid(dur);
                let diff = (frame.pose.time - expected).abs();
                assert!(
                    diff < 4e-3 || (dur - diff).abs() < 4e-3,
                    "fps {fps} tick {sim_tick} alpha {}: phase {} vs {expected} (dur {dur})",
                    plan.alpha,
                    frame.pose.time
                );
            }
        }
        (
            (
                actor.curr_frame.feet.x,
                actor.curr_frame.pose.time,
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
    fn t1_frames_without_tick_interpolate_the_pair_without_advancing() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = SimActor::new(0, true, &lib);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        }
        assert_eq!(actor.anim_tick, 20);
        assert_eq!(actor.curr_frame.pose.clip, AnimState::Run);
        assert!(actor.curr_frame.pose.fade_clip.is_none(), "fade finished by tick 20");
        let prev_time = actor.prev_frame.pose.time;
        let curr_time = actor.curr_frame.pose.time;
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
            let diff = (frame.pose.time - expected_time).abs();
            assert!(
                diff < 1e-4 || (dur - diff).abs() < 1e-4,
                "alpha {a}: phase {} vs {expected_time}",
                frame.pose.time
            );
        }
        // Re-sending the same completed tick (no new tick) must not advance.
        let pair = t1_route_pair(20, T1_SPEED);
        actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        assert_eq!(actor.anim_tick, 20);
        assert_eq!(actor.curr_frame.pose.time.to_bits(), curr_time.to_bits());
        assert_eq!(actor.curr_frame.feet.x.to_bits(), (T1_STEP * 20.0).to_bits());
    }

    #[test]
    fn t1_long_frame_advances_only_accepted_ticks() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = SimActor::new(0, true, &lib);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        }
        let before = actor.curr_frame;
        let plan = gwe_core::fixed_clock::plan_fixed_steps(0.0, 0.25, false, 60, 4);
        assert_eq!(plan.steps, 4, "a 250 ms frame runs at most 4 fixed ticks");
        assert_eq!(plan.dropped_steps, 11);
        let new_tick = 20 + u64::from(plan.steps);
        let pair = t1_route_pair(new_tick, T1_SPEED);
        actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        let after = actor.curr_frame;
        assert_eq!(actor.anim_tick, 24);
        assert!(
            (after.feet.x - before.feet.x - 4.0 * T1_STEP).abs() < 1e-4,
            "root advanced by 4 ticks, not 250 ms"
        );
        let dur = lib.clip(AnimState::Run).duration;
        let delta = (after.pose.time - before.pose.time).rem_euclid(dur);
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
        let mut actor = SimActor::new(0, true, &lib);
        for tick in 1..=20u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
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
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(actual), T1_DT);
            if tick == 21 {
                // Run -> Walk transition keeps the transferred phase, but the
                // zero achieved path must not advance the clip any further.
                phase_walk_21 = Some(actor.curr_frame.pose.time);
            } else if tick == 22 {
                let p21 = phase_walk_21.unwrap_or(0.0);
                assert!(
                    (actor.curr_frame.pose.time - p21).abs() < 1e-5,
                    "blocked agent must not run in place: {} vs {p21}",
                    actor.curr_frame.pose.time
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
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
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
    fn t1_history_break_installs_two_identical_snapshots() {
        let lib = t1_library();
        let skeleton = t1_skeleton();
        let mut actor = SimActor::new(0, true, &lib);
        for tick in 1..=30u64 {
            let pair = t1_route_pair(tick, T1_SPEED);
            actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        }
        let phase_before = actor.curr_frame.pose.time;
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
        actor.advance_sim_pair(&lib, &skeleton, &pair, &t1_signals(T1_SPEED), T1_DT);
        assert_eq!(actor.anim_tick, 500);
        assert_eq!(actor.motion_epoch, 1);
        let early = actor.rendered_frame(&lib, 0.0);
        let late = actor.rendered_frame(&lib, 1.0);
        assert_eq!(early.pose, late.pose, "identical snapshots render the same pose");
        assert_eq!(early.feet, late.feet, "identical snapshots render the same root");
        assert_eq!(early.yaw, late.yaw);
        assert!((early.feet.x - 10.0).abs() < 1e-5, "restored root {}", early.feet.x);
        assert!((early.yaw - 0.4).abs() < 1e-5, "restored yaw {}", early.yaw);
        assert!(
            (early.pose.time - phase_before).abs() < 1e-5,
            "F9 must not replay skipped phase: {} vs {phase_before}",
            early.pose.time
        );
    }
}
