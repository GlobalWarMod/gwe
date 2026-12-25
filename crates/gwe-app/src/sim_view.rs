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
    sample_skinning_batch, stride_rate, ActorAnim, AnimationStateMachine, AnimLibrary, AnimSignals,
    AnimState,
};
use gwe_headless::sim::WorldSim;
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

/// Horizontal speed (m/s) above which an agent counts as moving.
const MOVE_SPEED_MIN: f32 = 0.25;
/// Walk -> Run threshold (m/s) of the state hysteresis (`AnimSignals::walk_speed`).
const RUN_ENTER_SPEED: f32 = 2.3;
/// Run -> Walk threshold (m/s): lower than [`RUN_ENTER_SPEED`], so a speed
/// hovering around 2 m/s does not chatter between the walk and run clips
/// (each change costs a 0.2 s cross-fade).
const RUN_EXIT_SPEED: f32 = 1.7;
/// Turn rate (rad/s) of the agent yaw towards its movement direction.
const TURN_RATE: f32 = 8.0;
/// Duration of the `Fire` state after a magazine drop (a shot), seconds.
const FIRE_PULSE: f32 = 0.30;
/// Duration of the `Hit` state after a hp drop, seconds.
const HIT_PULSE: f32 = 0.45;
/// Frame interval of the animation-state log line.
const STATE_LOG_FRAMES: u64 = 120;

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
/// [`crate::net_app::players::RemotePlayerView`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RemoteActorView {
    /// Feet position in meters (the model origin).
    pub feet: Vec3,
    /// Model rotation about `+Y` (model forward is `+Z`).
    pub yaw: f32,
    /// Horizontal speed in m/s (walk/run animation state).
    pub speed: f32,
    /// `false` plays the death state.
    pub alive: bool,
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

/// One simulation agent's persistent animation state (indexed by agent).
#[derive(Clone, Debug)]
struct SimActor {
    tint: [f32; 4],
    /// Facing yaw from the movement direction (model forward is +Z).
    yaw: f32,
    /// Travel speed (m/s) of the agent from the simulation (its acceleration
    /// ramp; `0` while it stands).
    speed: f32,
    /// Current feet position (model origin).
    feet: Vec3,
    /// Previous position initialized from the sim.
    primed: bool,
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
            yaw: (fi * 2.399_963) % TAU,
            speed: 0.0,
            feet: Vec3::ZERO,
            primed: false,
            sm,
            fire_timer: 0.0,
            hit_timer: 0.0,
            prev_hp: 0.0,
            prev_ammo: 0,
            prev_alive: true,
            signals_primed: false,
        }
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
    frame_states: [u32; AnimState::COUNT],
}

impl SimNpcView {
    /// Loads the hero model (mesh + skeleton + idle/run clips) once.
    pub fn load(root_path: &str, max_instances: usize) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        let own_texture = model.has_own_texture();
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
    ///
    /// `cull` is built from the Primary camera (see [`SimCull::from_primary`]);
    /// no allocation happens per frame once the buffers are warm and the
    /// selected count fits [`STACK_INSTANCES`].
    pub fn update(
        &mut self,
        dt: f32,
        sim: &WorldSim,
        cull: SimCull,
        renderer: &mut Renderer,
    ) -> Result<SimNpcFrameStats, String> {
        self.update_with_remote(dt, Some(sim), &[], cull, renderer)
    }

    /// Like [`SimNpcView::update`] but also renders `remote` network player actors (wave 22B)
    /// and accepts `sim = None` (a client that only displays remote players): remote actors are
    /// appended after the simulation agents and share the same cull, animation state machine and
    /// skinned batch.
    pub fn update_with_remote(
        &mut self,
        dt: f32,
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
                actor.fire_timer = (actor.fire_timer - dt).max(0.0);
                actor.hit_timer = (actor.hit_timer - dt).max(0.0);
            }
        }
        {
            let lib = &self.model.library;
            let states = &mut self.states;
            let selected = &self.selected;
            let transitions = &mut self.transitions;
            let frame_states = &mut self.frame_states;
            let combat = sim.map_or(false, |sim| sim.combat_enabled());
            for &agent in selected.iter() {
                if self.feet_valid.get(agent).copied().unwrap_or(0) == 0 {
                    continue;
                }
                let feet = self.feet_buf[agent];
                let actor = &mut states[agent];
                if !actor.primed {
                    actor.feet = feet;
                    actor.primed = true;
                }
                actor.feet = feet;
                let (alive, aiming, reloading);
                if let Some(sim) = sim.filter(|_| agent < n) {
                    // Speed comes from the simulation's own travel speed (the
                    // agent's acceleration ramp), not from a per-frame position
                    // delta: the sim steps at 60 Hz while the window renders at
                    // several hundred FPS, so a position delta reads 0 m/s on
                    // most frames and ~14 m/s on the tick frame (the collision
                    // clipped `Velocity` would chatter the same way per tick).
                    // The facing direction still follows the achieved velocity.
                    actor.speed = sim
                        .agent_travel_speed(agent)
                        .filter(|s| s.is_finite())
                        .unwrap_or(0.0);
                    if let Some(v) = sim.agent_velocity(agent) {
                        let hs = (v.x * v.x + v.z * v.z).sqrt();
                        if hs.is_finite() && hs > MOVE_SPEED_MIN {
                            // Model forward is +Z: rotate yaw so +Z points along the movement.
                            let target = v.x.atan2(v.z);
                            actor.yaw = lerp_angle(actor.yaw, target, dt * TURN_RATE);
                        }
                    }

                    // --- combat signals of the sim (`--combat`) ------------------
                    // The hp/ammo deltas and the pulse timers were refreshed for
                    // every agent above; only the state machine consumes them
                    // here (without combat every agent is alive, has no target and
                    // no weapon: only the movement signals drive the machine).
                    alive = if combat { sim.agent_alive(agent) } else { true };
                    aiming = combat && sim.agent_combat_target(agent).is_some();
                    let ammo = if combat { sim.agent_ammo(agent) } else { 0 };
                    reloading = combat && alive && aiming && ammo == 0 && actor.fire_timer <= 0.0;
                } else {
                    // Remote network player actor (wave 22B): the interpolated view already
                    // carries the model yaw, speed and alive flag.
                    let remote = &remote[agent - n];
                    actor.speed = if remote.speed.is_finite() {
                        remote.speed.max(0.0)
                    } else {
                        0.0
                    };
                    if remote.yaw.is_finite() {
                        actor.yaw = remote.yaw;
                    }
                    alive = remote.alive;
                    aiming = false;
                    reloading = false;
                }
                // Walk <-> Run hysteresis: the threshold drops while the actor
                // already runs, so a speed hovering around it does not chatter
                // between the two clips (every change costs a 0.2 s fade).
                let run_now = matches!(
                    actor.sm.state(),
                    AnimState::Run | AnimState::RunAim
                );
                let sig = AnimSignals {
                    speed: actor.speed,
                    grounded: true,
                    aiming,
                    firing: actor.fire_timer > 0.0,
                    reloading,
                    hit_recent: actor.hit_timer > 0.0,
                    dead: !alive,
                    walk_speed: if run_now {
                        RUN_EXIT_SPEED
                    } else {
                        RUN_ENTER_SPEED
                    },
                    ..Default::default()
                };
                // Stride-matched clip rate: the locomotion clips follow the
                // actor's horizontal speed, one-shot clips stay at real time.
                let rate = stride_rate(sig.target_state(), sig.speed);
                if let Some(tr) = actor.sm.update_with_rate(lib, &sig, dt, rate) {
                    transitions[tr.to.index()] += 1;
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
            let states = &self.states;
            let selected = &self.selected;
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
                for (i, &agent) in selected.iter().enumerate() {
                    anims[i] = states[agent].sm.actor_anim(lib, skeleton);
                }
                sample_skinning_batch(&anims[..count], &mut self.palettes[..count]);
            } else {
                let mut anims: Vec<ActorAnim<'_>> = Vec::with_capacity(count);
                for &agent in selected.iter() {
                    anims.push(states[agent].sm.actor_anim(lib, skeleton));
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
            let models = &mut self.models;
            models.clear();
            for &agent in selected.iter() {
                let a = &states[agent];
                models.push(Mat4::from_translation(a.feet) * Mat4::from_rotation_y(a.yaw));
            }
        }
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
                let p = a.feet + Vec3::Y * CHEST_HEIGHT;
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
}
