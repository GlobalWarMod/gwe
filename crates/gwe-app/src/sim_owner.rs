//! MT6. The local world has one owner. Only immutable poses and bounded
//! input / presentation messages cross the window boundary. No graphics,
//! Lua, save store, audio device or window handles enter the simulation.
mod commands;
mod deadline;
mod diagnostics;
mod movement;

use crate::{
    audio_app, body_app, cutaway_app, player, sim_app, viewmodel_app::{laser, near_wall}, weapon_app,
    world_view, WindowedState,
};
use glam::Vec3;
use gwe_core::fixed_clock::FrameSchedule;
use gwe_render::{ImpactFx, MuzzleFlash, Tracer};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use weapon_app::WeaponFxSink;

pub(super) use commands::{Commands, Input};

/// Per-tick admission limit. A slow window can receive several such ticks.
const MAX_EFFECTS: usize = 512;
/// Separate capacity reserve of the deferred sound queue, so a full audio
/// queue never drops visual FX (plan 98 A/1).
const MAX_SOUND_EFFECTS: usize = 512;
// The consumer may miss several redraws. Keep a complete catch-up batch
// without making any tick's producer queue larger. Storage grows on demand.
const PENDING_VISUALS: usize = MAX_EFFECTS * sim_app::MAX_STEPS_PER_FRAME;
const PENDING_SOUNDS: usize = MAX_SOUND_EFFECTS * sim_app::MAX_STEPS_PER_FRAME;
const PENDING_SHOTS: usize = gwe_headless::sim::SHOT_EVENT_CAP * sim_app::MAX_STEPS_PER_FRAME;

#[derive(Clone, Copy)]
enum Effect {
    Flash(MuzzleFlash),
    Tracer(Tracer),
    Impact(ImpactFx),
    Shot([f32; 3], u32, bool),
    Click(&'static str),
}

/// One request on the owner -> window FX channel: a channel-unique monotonic
/// ID, the world tick of the fact that produced it and its payload. The ID is
/// assigned once, on acceptance, and survives the worker -> window merge
/// unchanged.
#[derive(Clone, Copy)]
struct FxEvent {
    id: u64,
    tick: u64,
    item: Effect,
}

/// Bounded FX channel of the local world owner (plan 98 A/1).
///
/// Visual requests and deferred-sound requests have separate capacity
/// reserves, so a full sound queue cannot drop visual FX and vice versa.
/// Every insertion reports acceptance (`true`) or refusal (`false`); a refusal
/// is counted per queue and returned to the caller, never a silent loss.
#[derive(Default)]
struct Effects {
    next_id: u64,
    visuals: Vec<FxEvent>,
    sounds: Vec<FxEvent>,
    dropped_visual: u64,
    dropped_sound: u64,
    audio: bool,
    shots_played: u64,
    clicks_played: u64,
    clicks_skipped: u64,
}

impl Effects {
    fn account(&self, weapon: Option<&mut weapon_app::WeaponApp>) {
        if let Some(w) = weapon {
            w.record_playback(self.shots_played, self.clicks_played, self.clicks_skipped);
        }
    }

    /// Refused insertions across both queues.
    fn dropped(&self) -> u64 {
        self.dropped_visual + self.dropped_sound
    }

    fn push_visual(&mut self, tick: u64, item: Effect) -> bool {
        if self.visuals.len() >= MAX_EFFECTS {
            self.dropped_visual += 1;
            return false;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.visuals.push(FxEvent { id, tick, item });
        true
    }

    fn push_sound(&mut self, tick: u64, item: Effect) -> bool {
        if self.sounds.len() >= MAX_SOUND_EFFECTS {
            self.dropped_sound += 1;
            return false;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.sounds.push(FxEvent { id, tick, item });
        true
    }

    /// Moves the queued requests of `from` into this channel, preserving their
    /// tick and ID. Overflow of either queue is refused and counted; the
    /// refusal counters already recorded by `from` are carried over.
    fn absorb(&mut self, from: &mut Effects) {
        fn append(dst: &mut Vec<FxEvent>, src: &mut Vec<FxEvent>, limit: usize) -> u64 {
            let take = src.len().min(limit - dst.len());
            dst.extend_from_slice(&src[..take]);
            let refused = src.len() - take;
            src.clear();
            refused as u64
        }

        self.dropped_visual += std::mem::take(&mut from.dropped_visual)
            + append(&mut self.visuals, &mut from.visuals, PENDING_VISUALS);
        self.dropped_sound += std::mem::take(&mut from.dropped_sound)
            + append(&mut self.sounds, &mut from.sounds, PENDING_SOUNDS);
        self.next_id = self.next_id.max(from.next_id);
        self.audio |= from.audio;
    }

    fn play(
        &mut self,
        renderer: &mut gwe_render::Renderer,
        audio: Option<&mut audio_app::AudioApp>,
        dt: f32,
    ) {
        let mut fx = weapon_app::RendererFx::new(renderer);
        self.play_into(&mut fx, audio, dt);
    }

    /// Plays the queued requests in insertion order: the visual clock
    /// advances once, then each visual request in order, then each deferred
    /// sound request in order.
    fn play_into(
        &mut self,
        fx: &mut dyn WeaponFxSink,
        mut audio: Option<&mut audio_app::AudioApp>,
        dt: f32,
    ) {
        if dt > 0. {
            fx.advance(dt);
        }
        for ev in self.visuals.drain(..) {
            match ev.item {
                Effect::Flash(f) => {
                    let _ = fx.muzzle_flash(ev.tick, f);
                }
                Effect::Tracer(t) => {
                    let _ = fx.tracer(ev.tick, t);
                }
                Effect::Impact(i) => {
                    let _ = fx.impact(ev.tick, i);
                }
                Effect::Shot(..) | Effect::Click(_) => {
                    debug_assert!(false, "visual queue holds a sound request")
                }
            }
        }
        for ev in self.sounds.drain(..) {
            match ev.item {
                Effect::Shot(p, seed, suppressed) => {
                    if let Some(a) = audio.as_deref_mut() {
                        self.shots_played +=
                            u64::from(a.play_weapon_shot(p, weapon_app::PLAYER_SHOT_VOLUME, seed, suppressed));
                    }
                }
                Effect::Click(role) => {
                    if let Some(a) = audio.as_deref_mut() {
                        if a.has_sound(role) && a.play_click(role) {
                            self.clicks_played += 1;
                        } else {
                            self.clicks_skipped += 1;
                        }
                    }
                }
                Effect::Flash(_) | Effect::Tracer(_) | Effect::Impact(_) => {
                    debug_assert!(false, "sound queue holds a visual request")
                }
            }
        }
    }
}

impl WeaponFxSink for Effects {
    fn advance(&mut self, _dt: f32) {}
    fn muzzle_flash(&mut self, tick: u64, f: MuzzleFlash) -> bool {
        self.push_visual(tick, Effect::Flash(f))
    }
    fn tracer(&mut self, tick: u64, t: Tracer) -> bool {
        self.push_visual(tick, Effect::Tracer(t))
    }
    fn impact(&mut self, tick: u64, i: ImpactFx) -> bool {
        self.push_visual(tick, Effect::Impact(i))
    }
    fn defer_shot(&mut self, tick: u64, p: [f32; 3], seed: u32, suppressed: bool) -> bool {
        self.audio && self.push_sound(tick, Effect::Shot(p, seed, suppressed))
    }
    fn defer_click(&mut self, tick: u64, role: &'static str) -> bool {
        self.audio && self.push_sound(tick, Effect::Click(role))
    }
}

pub(super) struct Frame {
    pub npc_ground: crate::sim_view::stance::Contacts,
    pub campaign_stamp: (u64, u128),
    pub view: Arc<world_view::WorldView>,
    pub body: Option<body_app::BodyInput>,
    pub weapon_visual: Option<weapon_app::WeaponVisualFrame>,
    pub listener: Option<gwe_sound::PlayerState>,
    pub swimming: bool,
    pub motion_sample: crate::camera_motion::MotionSample,
    pub step_materials: [Option<u16>; 2],
    pub step_snow: [gwe_render::snow_tracks::SnowFooting; 2],
    pub water_contact: Option<[f32; 3]>,
    pub eye: Option<Vec3>,
    pub laser: Option<(laser::Request, laser::LaserSolve)>,
    pub wall: Option<near_wall::Sample>,
    pub cuts: Option<cutaway_app::CutFrame>,
    pub last_ms: f32,
    pub at: Instant,
}

#[derive(Default)]
pub(super) struct Output {
    // Replaceable presentation, independent of the one-shot streams.
    latest: Option<Frame>,
    clock: Option<FrameSchedule>,
    effects: Effects,
    shots: Vec<gwe_sound::PositionalShot>,
    pub flybys: Vec<sim_app::Flyby>,
    sound: Option<gwe_sound::SimSnapshot>,
    dropped_shots: u64,
    peak_visuals: usize,
    peak_sounds: usize,
    peak_shots: usize,
    replaced: u64,
}

impl Output {
    // Same-epoch commands may have finished during a save / menu barrier.
    // Deliver their effects before the synchronous update, exactly once.
    pub fn finish_frame(
        &mut self,
        weapon: Option<&mut weapon_app::WeaponApp>,
        renderer: &mut gwe_render::Renderer,
        mut audio: Option<&mut audio_app::AudioApp>,
        state: Option<gwe_sound::PlayerState>,
    ) {
        if let (Some(a), Some(snapshot)) = (audio.as_deref_mut(), self.sound.take()) {
            a.present(state, None, Some((snapshot, &self.shots)));
            a.play_flybys(&self.flybys);
        }
        self.effects.play(renderer, audio, 0.);
        self.effects.account(weapon);
    }

    fn dropped(&self) -> u64 {
        self.effects.dropped() + self.dropped_shots
    }

    fn absorb_effects(&mut self, effects: &mut Effects) {
        self.effects.absorb(effects);
        self.peak_visuals = self.peak_visuals.max(self.effects.visuals.len());
        self.peak_sounds = self.peak_sounds.max(self.effects.sounds.len());
    }

    fn append_shots(&mut self, events: &[gwe_sound::PositionalShot]) {
        let take = events.len().min(PENDING_SHOTS - self.shots.len());
        self.shots.extend_from_slice(&events[..take]);
        self.dropped_shots += (events.len() - take) as u64;
        self.peak_shots = self.peak_shots.max(self.shots.len());
    }

    fn merge(
        &mut self,
        mut plan: FrameSchedule,
        frame: Frame,
        effects: &mut Effects,
        shots: Option<(gwe_sound::SimSnapshot, &[gwe_sound::PositionalShot])>,
    ) {
        if let Some(prev) = self.clock {
            plan.accepted_dt += prev.accepted_dt;
            plan.clipped_time += prev.clipped_time;
            plan.dropped_steps = plan.dropped_steps.saturating_add(prev.dropped_steps);
            plan.dropped_step_time += prev.dropped_step_time;
            plan.steps = plan.steps.saturating_add(prev.steps);
            plan.first_tick = prev.first_tick;
        }
        self.clock = Some(plan);
        if self.latest.replace(frame).is_some() {
            self.replaced += 1;
        }
        self.absorb_effects(effects);
        if let Some((snap, events)) = shots {
            self.sound = Some(snap);
            self.append_shots(events);
        }
    }
}

/// Distribute one clock decision over its actual ticks. All reported
/// deltas add up to the original schedule, including the old remainder,
/// loss at the cap and the new remainder. No extra clock is scheduled.
fn single_step(batch: FrameSchedule, tick: u64) -> FrameSchedule {
    let mut plan = batch;
    plan.steps = 1;
    plan.first_tick = tick;
    plan.last_tick = tick;
    if tick != batch.last_tick {
        plan.remainder = 0.;
        plan.alpha = 0.;
        plan.clipped_time = 0.;
        plan.dropped_steps = 0;
        plan.dropped_step_time = 0.;
    }
    plan.accepted_dt = plan.step + plan.remainder + plan.dropped_step_time;
    if tick == batch.first_tick {
        let before = batch.steps as f64 * batch.step + batch.dropped_step_time + batch.remainder
            - batch.accepted_dt;
        plan.accepted_dt -= before;
    }
    plan
}

struct World {
    environment: Option<crate::actor_environment::ActorEnvironment>,
    rt: sim_app::SimRuntime,
    player: Option<player::PlayerSystem>,
    weapon: Option<weapon_app::WeaponApp>,
    views: world_view::WorldViewStore,
    cutaway: cutaway_app::CutawayApp,
    laser: Option<gwe_items::hud::LaserConfig>,
    shots: Option<sim_app::ShotFrame>,
    time: Instant,
}

/// The platform may stop redraws completely while hidden. Retire a local
/// owner once, then rebase both clocks on the first *actual* redraw.
/// Focus, visibility and zero-size notifications need not arrive together.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) enum LocalPresentation {
    #[default]
    Active,
    Hidden,
    Waking,
}

impl LocalPresentation {
    /// Returns true only for the edge that needs to drain the owner.
    pub fn visibility(&mut self, threaded: bool, hidden: bool) -> bool {
        if !threaded {
            return false;
        }
        if hidden {
            return std::mem::replace(self, Self::Hidden) != Self::Hidden;
        }
        if *self == Self::Hidden {
            *self = Self::Waking;
        }
        false
    }

    pub fn hidden(&self) -> bool {
        *self == Self::Hidden
    }

    pub fn begin_frame(&mut self) -> bool {
        if *self != Self::Waking {
            return false;
        }
        *self = Self::Active;
        true
    }
}

// Window initialization and the first redraw can be separated by shader
// compilation or an OS stall. Start local player and world clocks together
// at redraw. Subsequent stalls must still reach the fixed clock unchanged.
pub(super) fn gameplay_delta(threaded: bool, attempt: u64, elapsed: f32) -> f32 {
    if threaded && attempt == 1 { 0.0 } else { elapsed }
}

// Initial registration of a crowd can exceed the normal four-step window.
// Keep the unscheduled portion in the owner's time cursor, so the next
// cycle sees it again. Never enlarge a batch or bypass the long-stall clamp.
// Stop on the first on-time cycle after the first tick, or after one second
// of simulation even if the machine can't keep up.
fn startup_slice(elapsed: Duration, tick: u64, hz: u32, starting: &mut bool) -> Duration {
    if !*starting {
        return elapsed;
    }
    let limit = Duration::from_secs_f64(sim_app::MAX_STEPS_PER_FRAME as f64 / hz as f64);
    if tick >= u64::from(hz) || elapsed.as_secs_f64() > gwe_core::fixed_clock::MAX_FRAME_DT {
        *starting = false;
    } else if elapsed > limit {
        return limit;
    } else if tick != 0 {
        *starting = false;
    }
    elapsed
}

// Isolated scheduler stalls can leave five or six steps due when only
// four fit in a batch. Keep at most two periods on the wall-time cursor,
// then pay them back through the normal fixed clock. Exhaust the allowance
// after three deferrals until we are back to a single due tick.
#[derive(Default)]
struct Recovery {
    consecutive: u8,
    deferrals: u64,
    peak: Duration,
    pending: Duration,
}

impl Recovery {
    fn slice(&mut self, elapsed: Duration, late: Duration, hz: u32) -> Duration {
        let step = 1. / f64::from(hz);
        let batch = sim_app::MAX_STEPS_PER_FRAME as f64 * step;
        self.pending = Duration::ZERO;
        if late.as_secs_f64() < step {
            self.consecutive = 0;
        }
        if late.as_secs_f64() < batch || self.consecutive >= 3 {
            return elapsed;
        }
        // Never bypass the fixed clock's stall clamp, or turn sustained
        // overload into unbounded input latency. Relative to the first
        // deadline, 3.5 periods give exactly four ticks including prior
        // remainder and keep f32 conversion away from a tick boundary.
        let extra = late - Duration::from_secs_f64(batch - 0.5 * step);
        if elapsed.as_secs_f64() > gwe_core::fixed_clock::MAX_FRAME_DT
            || extra.as_secs_f64() > 2. * step
        {
            self.consecutive = 3;
            return elapsed;
        }
        self.consecutive += 1;
        self.deferrals += 1;
        self.pending = extra;
        self.peak = self.peak.max(extra);
        elapsed - extra
    }
}

impl World {
    fn frame(
        &self,
        laser: Option<(laser::Request, laser::LaserSolve)>,
        wall: Option<near_wall::Sample>,
        cuts: Option<cutaway_app::CutFrame>,
    ) -> Frame {
        let pl = self.player.as_ref();
        Frame {
            npc_ground: Default::default(),
            campaign_stamp: crate::campaign_stamp(&self.rt),
            view: self
                .views
                .reader()
                .pin(self.rt.world_epoch())
                .expect("MT6 initial publication"),
            listener: pl.map(audio_app::player_state),
            swimming: pl.is_some_and(player::PlayerSystem::swimming),
            motion_sample: pl.map(crate::camera_motion::motion_sample).unwrap_or_default(),
            water_contact: pl.and_then(player::PlayerSystem::water_contact),
            step_snow: pl.map(player::PlayerSystem::step_snow).unwrap_or_default(),
            step_materials: pl.map_or([None; 2], player::PlayerSystem::step_materials),
            weapon_visual: self.weapon.as_ref().map(weapon_app::WeaponApp::visual_frame),
            body: pl.map(|p| body_app::BodyInput {
                feet: p.controller.player.position,
                gait_cycles: p.controller.gait_cycles_at(1.0),
                ..body_app::BodyInput::from_player(p, false)
            }),
            eye: pl.map(|p| p.controller.interpolated_eye(1.) + p.view_offset()),
            laser,
            wall,
            cuts,
            last_ms: self.rt.last_tick_ms() as f32,
            at: Instant::now(),
        }
    }

    fn run(
        &mut self,
        commands: &Mutex<Commands>,
        output: &Mutex<Output>,
        movement: Option<movement::Port>,
        wake: &deadline::Deadline,
    ) -> Result<(), String> {
        #[cfg(feature = "tracy")]
        if let Some(c) = gwe_profiler::tracy_client::Client::running() {
            c.set_thread_name("gwe-sim-owner");
        }
        let mut effects = Effects {
            audio: self.shots.is_some(),
            ..Default::default()
        };
        let mut late_ms = 0.0f64;
        let mut steps = 0u64;
        let mut clips = 0.;
        let mut lost = 0u64;
        let began = self.time;
        let mut starting = self.rt.ticks() == 0;
        let mut peak_carry = Duration::ZERO;
        let mut recovery = Recovery::default();
        // Hold the first ten observations until shutdown. Logging between
        // steps would add its own latency to the cold-start backlog.
        let metrics = gwe_profiler::mode().collects_metrics();
        let mut history = diagnostics::History::default();
        let trace_start = starting && metrics;
        let mut cold = Vec::with_capacity(if trace_start { 10 } else { 0 });
        loop {
            let due = self.time
                + Duration::from_secs_f64((1. / self.rt.hz as f64 - self.rt.accumulator()).max(0.));
            let (stopping, companion) = {
                let mut c = commands.lock().unwrap();
                (c.stop && c.edges.is_empty(), c.companion.take())
            };
            if let Some(request) = companion {
                let eye = movement.as_ref().map(|port| Vec3::from_array(port.pose().aim.origin))
                    .or_else(|| self.player.as_ref().map(|player| player.controller.eye()));
                request.apply(&mut self.rt.sim, eye);
            }
            if stopping {
                break;
            }
            let now = Instant::now();
            if now < due {
                let _wait = gwe_profiler::tracy_zone!("mt6/deadline_wait");
                wake.wait(due);
                let woke = Instant::now();
                if woke >= due {
                    // A missed sleep deadline is distinct from a tick which
                    // was already late when the previous work completed.
                    let lag = (woke - due).as_nanos() as u64;
                    gwe_profiler::record_ns("mt6/wake_late_ms", lag);
                    gwe_profiler::plot("mt6/wake_late_ms", lag as f64 * 1e-6);
                }
                continue;
            }
            let _cycle = gwe_profiler::zone!("mt6/owner");
            let elapsed = now - self.time;
            let slice = if starting {
                startup_slice(elapsed, self.rt.ticks(), self.rt.hz, &mut starting)
            } else {
                recovery.slice(elapsed, now - due, self.rt.hz)
            };
            self.time += slice;
            let carry = now - self.time;
            let startup = carry.saturating_sub(recovery.pending);
            peak_carry = peak_carry.max(startup);
            gwe_profiler::plot("mt6/startup_carry_ms", startup.as_secs_f64() * 1000.);
            gwe_profiler::plot("mt6/recovery_ms", recovery.pending.as_secs_f64() * 1000.);
            let batch = self.rt.schedule_frame(slice.as_secs_f32(), false);
            if batch.steps == 0 {
                continue;
            }
            let late = (now - due).as_secs_f64() * 1000.;
            late_ms = late_ms.max(late);
            gwe_profiler::plot("mt6/late_ms", late);
            for tick in batch.ticks() {
                let _step = gwe_profiler::zone!("mt6/step");
                let warm = (metrics && !(trace_start && steps < 10)).then(diagnostics::History::begin);
                let measure = (trace_start && steps < 10)
                    .then(|| (Instant::now(), self.rt.sim.times.world_step_ms));
                let plan = single_step(batch, tick);
                let input = commands.lock().unwrap().take();
                let pose = movement.as_ref().map(movement::Port::pose);
                if let Some(p) = pose {
                    p.sync(&mut self.rt.sim.physics)?;
                }
                if let Some(pl) = self.player.as_mut() {
                    pl.controller.set_step_length(input.step_length);
                }
                let local = self.player.as_mut().map(|pl| crate::player_frame::WorldInput {
                    prop: None,
                    player: Some(pl),
                    actor: None,
                    input: input.movement,
                    auto: input.auto,
                    host: None,
                    cull: None,
                    environment: self.environment.as_ref(),
                });
                let run_start = warm.map(|_| Instant::now());
                if let Some(shots) = self.shots.as_mut() {
                    shots.owner_listener = pose.map(|p| (glam::Vec3::from_array(p.aim.origin), p.id));
                }
                self.rt.run_ticks(&plan, local, self.shots.as_mut(), Some(&mut effects))?;
                let run_end = warm.map(|_| Instant::now());
                let pose = if let Some(pl) = self.player.as_ref() {
                    use gwe_physics::PhysicsWorld;
                    let state = self.rt.sim.physics.character_resume_state(pl.character)
                        .ok_or("lost scheduled player capsule")?;
                    Some(movement::Pose::new(pl, state, tick, now))
                } else {
                    pose
                };
                if let (Some(port), Some(p)) = (&movement, pose) {
                    port.refresh(&self.rt.sim.physics, p.id)?;
                }
                if let (Some(weapon), Some(p)) = (self.weapon.as_mut(), pose) {
                    let mut aim = p.aim;
                    if let Some((yaw, pitch)) = input.yaw_pitch {
                        aim.direction = player::look_dir(yaw, pitch).to_array();
                    }
                    weapon.apply_schedule(
                        &plan,
                        0.,
                        input.weapon,
                        aim,
                        &self.rt.sim.physics,
                        Some(p.id),
                        input.muzzle,
                        &mut effects,
                        None,
                    );
                }
                let _publish = gwe_profiler::zone!("mt6/publish");
                // The time between render frames is independent of the owner
                // clock. Show the committed pose instead of an old fractional pose.
                let version = self.views.publish_world_with_listener(
                    &self.rt.sim,
                    1.,
                    pose.as_ref().map(movement::Pose::listener_position),
                );
                // The request version is applied on every tick: a toggle that
                // happened between two ticks still invalidates the schedule
                // and the stored points immediately (plan 97 Â§3).
                self.cutaway.apply_request_revision(input.cut_revision);
                self.cutaway.compute(cutaway_app::CutawayInput {
                    options: input.cuts,
                    sim: Some(version),
                    world: Some(&self.rt.sim.physics),
                    npcs: None,
                    rendered: Some(input.rendered),
                    player_feet: pose.map(|p| p.body.feet),
                    camera_pos: input.camera,
                    time_ms: input.time_ms,
                });
                let active = self.cutaway.stats().enabled;
                let cuts = active.then(|| self.cutaway.result());
                let laser = input
                    .ray
                    .zip(self.laser.as_ref())
                    .map(|(request, config)| {
                        let w = laser::LaserWorld {
                            world: &self.rt.sim.physics,
                            exclude_character: pose.map(|p| p.id),
                        };
                        (request, laser::solve_laser(request.origin, request.dot, config, &w))
                    });
                let wall = input.wall_ray.map(|ray| ray.sample(&self.rt.sim.physics));
                let mut frame = self.frame(laser, wall, cuts);
                frame.npc_ground = input.npc_ground.resolve(&self.rt.sim.physics);
                if let Some(pl) = self.player.as_ref().filter(|_| input.camera_motion) {
                    frame.motion_sample = frame.motion_sample.checked(pl, &self.rt.sim.physics);
                }
                let flybys = self.shots.as_mut()
                    .map(|shots| shots.take_flybys(self.rt.world_epoch())).unwrap_or_default();
                let shots = self
                    .shots
                    .as_mut()
                    .and_then(|s| s.take(self.rt.world_epoch()));
                {
                    let mut out = output.lock().unwrap();
                    let current_tick = frame.view.header().tick;
                    out.flybys.retain(|pass| current_tick.saturating_sub(pass.tick) <= 8);
                    out.flybys.extend(flybys);
                    out.flybys.sort_by(sim_app::Flyby::compare);
                    out.flybys.truncate(sim_app::FLYBY_RAYS);
                    out.merge(plan, frame, &mut effects, shots);
                }
                if let (Some(start), Some(a), Some(b)) = (warm, run_start, run_end) {
                    history.finish(tick, self.rt.hz, start, a, b);
                }
                if let Some((start, before)) = measure {
                    cold.push((
                        tick,
                        (start - began).as_secs_f64() * 1000.,
                        start.elapsed().as_secs_f64() * 1000.,
                        self.rt.sim.times.world_step_ms - before,
                        carry.as_secs_f64() * 1000.,
                        plan.dropped_steps,
                    ));
                }
                steps += plan.steps as u64;
                lost += plan.dropped_steps as u64;
                clips += plan.clipped_time;
            }
        }
        let elapsed = began.elapsed().as_secs_f64();
        println!(
            "mt6 startup: peak_carry_ms={:.3}",
            peak_carry.as_secs_f64() * 1000.
        );
        println!(
            "mt6 recovery: deferrals={} peak_ms={:.3} pending_ms={:.3}",
            recovery.deferrals, recovery.peak.as_secs_f64() * 1000.,
            recovery.pending.as_secs_f64() * 1000.
        );
        history.report();
        for (tick, start, step, physics, backlog, dropped) in cold {
            println!(
                "mt6 cold: tick={tick} start_ms={start:.3} step_ms={step:.3} world_step_ms={physics:.3} batch_carry_ms={backlog:.3} dropped={dropped}"
            );
        }
        let out = output.lock().unwrap();
        println!("mt6 owner: ticks={steps} elapsed_s={elapsed:.4} hz={:.3} dropped_steps={lost} clipped_ms={:.3} max_late_ms={late_ms:.3} skipped_views={} replaced_views={} dropped_effects={}",steps as f64/elapsed.max(1e-9),clips*1000.,self.views.skipped(),out.replaced,out.dropped());
        if metrics {
            println!(
                "mt6 fx: peak_visuals={} peak_sounds={} peak_shots={} lost_visuals={} lost_sounds={} lost_shots={}",
                out.peak_visuals, out.peak_sounds, out.peak_shots,
                out.effects.dropped_visual, out.effects.dropped_sound, out.dropped_shots
            );
        }
        Ok(())
    }
}

type Worker = JoinHandle<Result<Box<World>, String>>;
pub(super) struct Owner {
    commands: Arc<Mutex<Commands>>,
    output: Arc<Mutex<Output>>,
    worker: Option<Worker>,
    deadline: Arc<deadline::Deadline>,
    movement: Option<movement::Driver>,
    pub frame: Frame,
    pub look: Option<player::PlayerController>,
    effects: Effects,
    shots: Vec<gwe_sound::PositionalShot>,
    pub flybys: Vec<sim_app::Flyby>,
    sound: Option<gwe_sound::SimSnapshot>,
    pub fresh: bool,
    remainder: f64,
    frames: u64,
    fresh_frames: u64,
    age_ms: f64,
    max_age: f64,
}

impl Owner {
    pub(super) fn request_companion(&self, request: crate::live_dialog::CompanionRequest) {
        if let Ok(mut commands) = self.commands.lock() {
            if !commands.stop {
                commands.companion = Some(request);
            }
        }
    }

    fn spawn(mut world: Box<World>, input: Input, player_tick: u64) -> Result<Self, String> {
        let frame = world.frame(None, None, None);
        let look = world.player.as_ref().map(|p| p.controller.clone());
        let remainder = world.rt.accumulator();
        // Recorded commands must sample the authoritative world at their
        // assigned tick. Live controls retain independent MT6 late movement.
        let movement = (if input.tape { None } else { world.player.take() })
            .map(|p| {
                // No local movement debt from loading, saving or starting a world.
                movement::Driver::spawn(
                    p,
                    &world.rt.sim.physics,
                    input,
                    player_tick,
                    Instant::now(),
                    world.environment.clone(),
                )
            })
            .transpose()?;
        let port = movement.as_ref().map(|m| m.port.clone());
        let commands = Arc::new(Mutex::new(Commands {
            held: input.held(),
            ..Default::default()
        }));
        let output = Arc::new(Mutex::new(Output::default()));
        let inq = commands.clone();
        let out = output.clone();
        let deadline = Arc::new(deadline::Deadline::new());
        let wake = Arc::clone(&deadline);
        let worker = thread::Builder::new()
            .name("gwe-sim-owner".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let mut world = world;
                let result = world.run(&inq, &out, port, &wake);
                gwe_profiler::flush_thread();
                result.map(|_| world)
            })
            .map_err(|e| format!("MT6 spawn: {e}"))?;
        println!(
            "mt6: gwe-sim-owner started epoch={} tick={}",
            frame.view.header().epoch,
            frame.view.header().tick
        );
        Ok(Self {
            commands,
            output,
            worker: Some(worker),
            deadline,
            movement,
            frame,
            look,
            effects: Effects::default(),
            shots: vec![],
            flybys: vec![],
            sound: None,
            fresh: false,
            remainder,
            frames: 0,
            fresh_frames: 0,
            age_ms: 0.,
            max_age: 0.,
        })
    }

    fn send(&self, mut input: Input) -> Result<(), String> {
        input.yaw_pitch = self.look.as_ref().map(|c| (c.player.yaw, c.player.pitch));
        if let Some(movement) = &self.movement {
            movement.send(input)?;
            // The movement thread owns the jump triple (press / held /
            // release); the world queue never needs it (plan 96b Â§3).
            input.movement.jump = false;
            input.movement.jump_held = false;
            input.movement.jump_release = false;
            input.jump_mark = None;
        }
        self.commands
            .lock()
            .map_err(|_| "MT6 input failure")?
            .offer(input)
    }

    pub fn read(
        &mut self,
        timeline: &mut crate::mt_timeline::Timeline,
        start: Instant,
        attempt: u64,
    ) -> Result<Option<(f64, f64)>, String> {
        let _zone = gwe_profiler::zone!("mt6/pin");
        if self.worker.as_ref().unwrap().is_finished() {
            return Err("MT6 owner ended during gameplay".into());
        }
        let (latest, clock) = {
            let mut o = self.output.lock().map_err(|_| "MT6 publication failure")?;
            std::mem::swap(&mut self.effects.visuals, &mut o.effects.visuals);
            std::mem::swap(&mut self.effects.sounds, &mut o.effects.sounds);
            self.shots.clear();
            self.flybys.clear();
            std::mem::swap(&mut self.flybys, &mut o.flybys);
            std::mem::swap(&mut self.shots, &mut o.shots);
            self.sound = o.sound.take();
            (o.latest.take(), o.clock.take())
        };
        self.fresh = latest.is_some();
        if let Some(frame) = latest {
            self.frame = frame;
            self.fresh_frames += 1;
        }
        if let Some(plan) = clock {
            self.remainder = plan.remainder;
            timeline.owner_schedule(&plan);
        } else {
            timeline.held_view(self.remainder);
        }
        let age = self.frame.at.elapsed().as_secs_f64() * 1000.;
        self.frames += 1;
        self.age_ms += age;
        self.max_age = self.max_age.max(age);
        let h = self.frame.view.header();
        timeline.publish_at(h.seq, h.tick, start, self.frame.at);
        gwe_profiler::plot("mt6/age_ms", age);
        gwe_profiler::plot("mt6/new_view", u8::from(self.fresh) as f64);
        let (player_tick, jump) = if let Some(movement) = &self.movement {
            let (tick, published, jump) = movement.read(&mut self.frame)?;
            timeline.player_pose(tick, published, start);
            (tick, jump)
        } else if self.frame.eye.is_some() {
            timeline.player_pose(h.tick, self.frame.at, start);
            (h.tick, None)
        } else {
            (timeline.player_tick(), None)
        };
        Ok(timeline.owner_frame(attempt, player_tick, start, jump))
    }

    pub fn sounds(&mut self) -> Option<(gwe_sound::SimSnapshot, &[gwe_sound::PositionalShot])> {
        self.sound.take().map(|s| (s, self.shots.as_slice()))
    }

    pub fn present(
        &mut self,
        renderer: &mut gwe_render::Renderer,
        audio: Option<&mut audio_app::AudioApp>,
        dt: f32,
    ) {
        self.effects.play(renderer, audio, dt);
    }

    pub fn views(&self, renderer: &mut gwe_render::Renderer) {
        if let (Some(eye), Some(c)) = (self.frame.eye, &self.look) {
            player::apply_player_views(
                renderer.views_mut(),
                eye,
                c.player.yaw,
                c.player.pitch,
                c.cfg.fov_y_deg,
                0.05,
                player::PLAY_VIEW_FAR_M,
            );
        }
    }

    fn close(&mut self) -> Result<Box<World>, String> {
        let _zone = gwe_profiler::zone!("mt6/drain");
        let handle = self.worker.take().expect("single owner join");
        self.commands.lock().unwrap_or_else(|p| p.into_inner()).stop = true;
        if let Some(m) = &self.movement {
            m.stop();
        }
        self.deadline.stop(handle.thread());
        let result = handle.join().map_err(|_| {
            format!(
                "MT6 owner panic after published tick {}",
                self.frame.view.header().tick
            )
        })?;
        let pending = self
            .commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .edges
            .len();
        println!("mt6 window: frames={} fresh={} avg_age_ms={:.3} max_age_ms={:.3} cancelled_edges={pending}",self.frames,self.fresh_frames,self.age_ms/self.frames.max(1) as f64,self.max_age);
        let mut world = result?;
        if let Some(m) = self.movement.take() {
            m.finish(&mut world)?;
        }
        Ok(world)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.close();
        }
    }
}

impl WindowedState {
    pub(super) fn playing(&self) -> bool {
        self.player.is_some() || self.owner.as_ref().is_some_and(|o| o.look.is_some())
    }
    pub(super) fn visible_tick(&self) -> u64 {
        self.owner
            .as_ref()
            .map(|o| o.frame.view.header().tick)
            .or_else(|| self.sim.as_ref().map(|s| s.ticks()))
            .unwrap_or(0)
    }
    pub(super) fn start_owner(&mut self, input: Input) -> Result<(), String> {
        if let Some(o) = &self.owner {
            return o.send(input);
        }
        let rt = self.sim.take().ok_or("MT6 missing local world")?;
        let epoch = rt.world_epoch();
        let views = std::mem::replace(
            &mut self.world_views,
            world_view::WorldViewStore::new(epoch),
        );
        let world = Box::new(World {
            environment: self.items.as_ref().map(crate::items_app::ItemsApp::environment),
            rt,
            player: self.player.take(),
            weapon: self.weapon.take(),
            views,
            cutaway: self.cutaway.for_owner(),
            laser: self.viewmodel.as_ref().and_then(|v| v.laser_config()),
            shots: self.sim_shots.take(),
            time: self.last_frame,
        });
        self.owner = Some(Owner::spawn(
            world,
            input,
            self.frame_stats.timeline.player_tick(),
        )?);
        Ok(())
    }
    /// Discard unconsumed input from a retired UI context. Do not execute it
    /// as part of the normal owner shutdown drain.
    pub(super) fn revoke_owner_input(&mut self, reason: &'static str) -> Result<(), String> {
        if let Some(owner) = self.owner.as_ref() {
            let cancelled = owner.commands.lock().unwrap_or_else(|e| e.into_inner()).revoke()
                + owner.movement.as_ref().map_or(0, movement::Driver::revoke);
            if cancelled != 0 {
                log::debug!("input ownership changed, cancelled {cancelled} pending commands");
            }
        }
        self.stop_owner(reason)
    }

    pub(super) fn stop_owner(&mut self, reason: &'static str) -> Result<(), String> {
        let Some(mut owner) = self.owner.take() else {
            return Ok(());
        };
        let movement = owner.movement.as_ref().map(|m| m.port.clone());
        let mut world = owner.close()?;
        if let Some(port) = movement {
            self.frame_stats.timeline.finish_player(port.pose().tick);
        } else if world.player.is_some() {
            self.frame_stats.timeline.finish_player(world.rt.ticks());
        }
        owner.effects.account(world.weapon.as_mut());
        let mut tail = std::mem::take(&mut *owner.output.lock().unwrap());
        // Retaining the version here would keep a writer slot pinned.
        tail.latest = None;
        let pending = tail.clock;
        println!(
            "mt6 drain: reason={reason} epoch={} tick={} pending_dropped_steps={} pending_clipped_ms={:.3}",
            world.rt.world_epoch(), world.rt.ticks(),
            pending.map_or(0, |p| p.dropped_steps),
            pending.map_or(0., |p| p.clipped_time * 1000.),
        );
        self.owner_tail = Some((world.rt.world_epoch(), tail));
        self.frame_stats
            .timeline
            .drain_owner(owner.frame.view.header().tick, pending, reason);
        if let (Some(c), Some(p)) = (owner.look.as_ref(), world.player.as_mut()) {
            p.controller.player.yaw = c.player.yaw;
            p.controller.player.pitch = c.player.pitch;
        }
        self.last_frame = Instant::now();
        self.sim = Some(world.rt);
        self.world_views = world.views;
        self.player = world.player;
        self.weapon = world.weapon;
        self.sim_shots = world.shots;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_core::fixed_clock::{FixedClock, PausePolicy};


    #[test]
    fn local_visibility_drains_once_and_rebases_only_the_first_visible_frame() {
        let mut state = LocalPresentation::default();
        assert!(!state.visibility(true, false));
        assert!(!state.begin_frame());
        for _ in 0..2 {
            assert!(state.visibility(true, true));
            assert!(!state.visibility(true, true));
            assert!(state.hidden());
            assert!(!state.begin_frame());
            assert!(!state.visibility(true, false));
            assert!(!state.visibility(true, false));
            assert!(!state.hidden());
            // A second minimize can interrupt the wake before any redraw.
            assert!(state.visibility(true, true));
            assert!(!state.visibility(true, false));
            assert!(state.begin_frame());
            assert!(!state.begin_frame());
        }
    }

    #[test]
    fn visibility_does_not_suspend_network_or_synchronous_worlds() {
        let mut state = LocalPresentation::default();
        for hidden in [true, true, false] {
            assert!(!state.visibility(false, hidden));
            assert!(!state.hidden());
            assert!(!state.begin_frame());
        }
    }

    #[test]
    fn first_local_redraw_excludes_setup_but_preserves_runtime_stalls() {
        let mut clock = FixedClock::new(60, 4);
        let setup = 0.570;
        let first = clock.schedule(gameplay_delta(true, 1, setup), PausePolicy::Run);
        assert_eq!(first.steps, 0);
        assert_eq!(first.lost_time(), 0.);
        assert_eq!(clock.remainder(), 0.);
        let second = clock.schedule(gameplay_delta(true, 2, 0.017), PausePolicy::Run);
        assert_eq!(second.ticks().collect::<Vec<_>>(), [1]);
        let stall = clock.schedule(gameplay_delta(true, 3, setup), PausePolicy::Run);
        assert_eq!(stall.steps, 4);
        assert!(stall.dropped_steps > 0 && stall.lost_time() > 0.3);
        assert_eq!(gameplay_delta(false, 1, setup), setup);
    }

    #[test]
    fn cold_owner_repays_elapsed_time_without_increasing_batch_size() {
        let mut clock = FixedClock::new(60, 4);
        let mut starting = true;
        let mut cursor = Duration::ZERO;
        let mut ticks = Vec::new();
        // One cold step, then four-step batches at 13 ms per tick.
        for ms in [17, 127, 179, 231, 283, 335] {
            let now = Duration::from_millis(ms);
            let d = startup_slice(now - cursor, clock.tick(), 60, &mut starting);
            cursor += d;
            let plan = clock.schedule(d.as_secs_f32(), PausePolicy::Run);
            assert!(plan.steps <= 4);
            ticks.extend(plan.ticks());
            assert_eq!(plan.lost_time(), 0.);
        }
        assert!(!starting);
        assert_eq!(cursor, Duration::from_millis(335));
        assert_eq!(ticks, (1..=20).collect::<Vec<_>>());
        assert!((clock.remainder() - (0.335 - 20. / 60.)).abs() < 1e-6);
        for (tick, ms, mut active) in [(20, 125, false), (60, 125, true), (1, 300, true)] {
            let dt = Duration::from_millis(ms);
            assert_eq!(startup_slice(dt, tick, 60, &mut active), dt);
            assert!(!active);
        }
    }

    #[test]
    fn short_stalls_are_repaid_in_order_with_the_original_clock_remainder() {
        for hz in [30, 60, 120] {
            for fraction in [0., 0.5, 0.99999] {
                let mut clock = FixedClock::new(hz, 4);
                let mut recovery = Recovery::default();
                let step = 1. / f64::from(hz);
                clock.restore(100, fraction * step);
                let mut cursor = Duration::ZERO;
                let mut ticks = Vec::new();
                for periods in [5.4, 7.7, 10.1, 11.25] {
                    let elapsed = Duration::from_secs_f64(periods * step) - cursor;
                    let due = Duration::from_secs_f64(step - clock.remainder());
                    if elapsed < due {
                        continue;
                    }
                    let slice = recovery.slice(elapsed, elapsed - due, hz);
                    cursor += slice;
                    let plan = clock.schedule(slice.as_secs_f32(), PausePolicy::Run);
                    assert!(plan.steps <= 4);
                    assert_eq!(plan.lost_time(), 0.);
                    ticks.extend(plan.ticks());
                }
                assert_eq!(recovery.deferrals, 1);
                assert!(recovery.peak.as_secs_f64() <= 2. * step);
                assert_eq!(recovery.pending, Duration::ZERO);
                assert_eq!(ticks, (101..=clock.tick()).collect::<Vec<_>>());
                let advanced = ticks.len() as f64 * step + clock.remainder();
                assert!((advanced - (11.25 + fraction) * step).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn sustained_overload_and_hitches_still_reach_the_drop_counters() {
        let mut r = Recovery::default();
        let dt = Duration::from_millis(94);
        let late = Duration::from_millis(80);
        for _ in 0..3 {
            assert!(r.slice(dt, late, 60) < dt);
        }
        assert_eq!(r.slice(dt, late, 60), dt);
        assert!(FixedClock::new(60, 4).schedule(dt.as_secs_f32(), PausePolicy::Run).dropped_steps > 0);
        r.slice(Duration::from_millis(17), Duration::ZERO, 60);
        assert!(r.slice(dt, late, 60) < dt);
        for ms in [140, 400] {
            let stall = Duration::from_millis(ms);
            let mut r = Recovery::default();
            assert_eq!(r.slice(stall, stall - Duration::from_millis(16), 60), stall);
            assert_eq!(r.pending, Duration::ZERO);
        }
    }

    #[test]
    fn per_tick_publications_preserve_clock_and_loss() {
        let mut c = FixedClock::new(60, 4);
        for dt in [0.003, 0.015, 0.04, 0.054, 0.076, 0.519, 0.25, 0.001, 0.02] {
            let mut previous = c.remainder();
            let batch = c.schedule(dt, PausePolicy::Run);
            if batch.steps == 0 {
                continue;
            }
            let mut accepted = 0.;
            let mut lost = 0.;
            for tick in batch.ticks() {
                let plan = single_step(batch, tick);
                assert_eq!(plan.ticks().collect::<Vec<_>>(), [tick]);
                let balance = previous + plan.accepted_dt
                    - plan.step
                    - plan.dropped_step_time
                    - plan.remainder;
                assert!(balance.abs() < 1e-10);
                previous = plan.remainder;
                accepted += plan.accepted_dt;
                lost += plan.lost_time();
            }
            assert!((accepted - batch.accepted_dt).abs() < 1e-10);
            assert_eq!(lost, batch.lost_time());
            assert_eq!(previous, batch.remainder);
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory, real owner vs synchronous snapshot"]
    fn factory_owner_replay() {
        let root = std::env::var("GWE_ROOT").unwrap();
        for n in [10_000, 50_000] {
            let mut rt = sim_app::SimRuntime::new_with_combat(&root, "factory", n, true).unwrap();
            // The serial reference below deliberately starts without the cache.
            let initial = rt.sim.save_snapshot().unwrap();
            rt.sim.warm_travel_contacts();
            assert!(rt.sim.save_snapshot().unwrap() == initial, "warm-up changed world n={n}");
            drop(initial);
            let mut views = world_view::WorldViewStore::new(rt.world_epoch());
            views.publish_world(&rt.sim, 0.);
            let world = Box::new(World {
                environment: None,
                rt,
                player: None,
                weapon: None,
                views,
                cutaway: cutaway_app::CutawayApp::new(vec![]),
                laser: None,
                shots: Some(sim_app::ShotFrame::default()),
                time: Instant::now(),
            });
            let mut owner = Owner::spawn(world, Input::default(), 0).unwrap();
            // The window retains tick zero and never submits or reads. The
            // other two slots must keep rotating without waiting for it.
            let start = Instant::now();
            while owner
                .output
                .lock()
                .unwrap()
                .latest
                .as_ref()
                .map_or(0, |f| f.view.header().tick)
                < 24
            {
                assert!(start.elapsed() < Duration::from_secs(30));
                assert!(!owner.worker.as_ref().unwrap().is_finished());
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(owner.frame.view.header().tick, 0);
            let world = owner.close().unwrap();
            let ticks = world.rt.ticks();
            assert_eq!(world.views.skipped(), 0);
            let out = owner.output.lock().unwrap();
            assert_eq!(out.replaced, ticks - 1);
            assert_eq!(out.latest.as_ref().unwrap().view.header().tick, ticks);
            assert_eq!(out.clock.unwrap().steps as u64, ticks);
            assert_eq!(out.dropped(), 0);
            let snapshot = world.rt.sim.save_snapshot().unwrap();
            drop(out);
            drop(owner);
            drop(world);
            let mut serial =
                sim_app::SimRuntime::new_with_combat(&root, "factory", n, true).unwrap();
            for _ in 0..ticks {
                serial.tick_once();
            }
            let expected = serial.sim.save_snapshot().unwrap();
            assert_eq!(snapshot.len(), expected.len());
            assert_eq!(
                snapshot.iter().zip(&expected).position(|(a, b)| a != b),
                None,
                "n={n} first mismatch"
            );
            println!(
                "MT6 exact n={n} ticks={ticks} snapshot_bytes={}",
                snapshot.len()
            );
        }
    }

    /// Recording sink for the `play_into` ordering test.
    #[derive(Default)]
    struct RecordingSink {
        advances: usize,
        visuals: Vec<(&'static str, u64)>,
    }

    impl WeaponFxSink for RecordingSink {
        fn advance(&mut self, _dt: f32) {
            self.advances += 1;
        }
        fn muzzle_flash(&mut self, tick: u64, _f: MuzzleFlash) -> bool {
            self.visuals.push(("flash", tick));
            true
        }
        fn tracer(&mut self, tick: u64, _t: Tracer) -> bool {
            self.visuals.push(("tracer", tick));
            true
        }
        fn impact(&mut self, tick: u64, _i: ImpactFx) -> bool {
            self.visuals.push(("impact", tick));
            true
        }
    }

    #[test]
    fn npc_fx_follow_committed_shots_once_with_or_without_audio() {
        let root = std::env::var("GWE_ROOT").unwrap_or_else(|_| "D:/Games/GlobalWarRust".into());
        if !std::path::Path::new(&root).join("gamedata/levels/labx8/level.cform").is_file() {
            eprintln!("skip: no labx8 under {root}");
            return;
        }
        let run = |owner: bool| {
            let mut rt = sim_app::SimRuntime::new_with_combat(&root, "labx8", 256, true).unwrap();
            let mut queued = Effects::default();
            let mut sink = RecordingSink::default();
            let mut audio = (!owner).then(sim_app::ShotFrame::default);
            let mut expected_flashes = 0;
            let mut expected_contacts = 0;
            for _ in 0..120 {
                let plan = rt.schedule_frame(1.0 / 60.0, false);
                let before = rt.sim.counters.shots;
                let before_hits = rt.sim.counters.hits;
                let fx: &mut dyn WeaponFxSink = if owner { &mut queued } else { &mut sink };
                rt.run_schedule_with_shots(&plan, audio.as_mut(), Some(fx));
                let fired = (rt.sim.counters.shots - before) as usize;
                if let Some(audio) = &mut audio {
                    assert_eq!(audio.take(rt.world_epoch()).unwrap().1.len(), fired);
                }
                expected_flashes += fired.min(gwe_render::FLASH_MAX);
                expected_contacts += ((rt.sim.counters.hits - before_hits) as usize).min(16);
                if owner {
                    queued.play_into(&mut sink, None, 0.0);
                    queued.play_into(&mut sink, None, 0.0);
                }
                assert_eq!(sink.visuals.len(), expected_flashes + 2 * expected_contacts);
                assert!(rt.sim.shot_events().is_empty());
            }
            assert!(expected_contacts > 0 && expected_contacts < expected_flashes);
            for (name, count) in [("flash", expected_flashes), ("tracer", expected_contacts), ("impact", expected_contacts)] {
                assert_eq!(sink.visuals.iter().filter(|(kind, _)| *kind == name).count(), count);
            }
            (sink.visuals, rt.shot_drain_counts())
        };
        assert_eq!(run(false), run(true));
    }

    fn flash_at(pos: [f32; 3]) -> MuzzleFlash {
        MuzzleFlash::new(pos, [0.0, 0.0, 1.0])
    }

    /// Plan 98 A/1: visual and deferred-sound queues have independent
    /// capacity reserves; every accepted request carries its tick and a
    /// channel-unique monotonic ID, and the 513th request is refused
    /// explicitly (returns `false`) and counted.
    #[test]
    fn fx_channel_tick_id_capacity_511_512_513() {
        let mut fx = Effects::default();
        fx.audio = true;
        for i in 0..511u64 {
            assert!(fx.muzzle_flash(i, flash_at([0.0; 3])));
        }
        assert!(fx.tracer(777, Tracer::new([0.0; 3], [0.0, 0.0, 1.0])));
        assert_eq!(fx.visuals.len(), MAX_EFFECTS);
        // 513th visual request: explicit refusal, counted, not silent.
        assert!(!fx.impact(12, ImpactFx::default()));
        assert_eq!(fx.dropped_visual, 1);
        assert_eq!(fx.dropped(), 1);
        // The refused request consumed no ID: the next accepted one continues.
        // (Visual queue is full, so check on the independent sound queue.)
        for i in 0..512u64 {
            assert!(fx.defer_shot(1000 + i, [1.0; 3], 0, false));
        }
        assert_eq!(fx.sounds.len(), MAX_SOUND_EFFECTS);
        assert!(!fx.defer_shot(5000, [1.0; 3], 0, false));
        assert_eq!(fx.dropped_sound, 1);
        // The full sound queue did not touch the visual refusal counter and
        // the full visual queue did not refuse the accepted sounds.
        assert_eq!(fx.dropped_visual, 1);
        // IDs and ticks: first 511 visuals carry ticks 0..=510, then the
        // tracer tick 777; sounds start at the next ID.
        let mut seen = std::collections::HashSet::new();
        for (i, ev) in fx.visuals.iter().enumerate() {
            assert_eq!(ev.id, i as u64, "visual id order");
            let want = if i < 511 { i as u64 } else { 777 };
            assert_eq!(ev.tick, want, "visual tick preserved");
            assert!(seen.insert(ev.id));
        }
        for (i, ev) in fx.sounds.iter().enumerate() {
            assert_eq!(ev.id, MAX_EFFECTS as u64 + i as u64, "sound id order");
            assert_eq!(ev.tick, 1000 + i as u64, "sound tick preserved");
            assert!(seen.insert(ev.id), "channel ids are unique");
        }
        assert_eq!(seen.len(), MAX_EFFECTS + MAX_SOUND_EFFECTS);
    }

    #[test]
    fn fx_merge_keeps_three_snapshots_in_order() {
        let mut out = Output::default();
        // One worker channel produces three snapshots before one playback, so
        // the IDs stay monotonic across the merged snapshots.
        let mut worker = Effects::default();
        worker.audio = true;
        for snap in 0..3u64 {
            for k in 0..200u64 {
                let tick = snap * 10_000 + k;
                assert!(worker.muzzle_flash(tick, flash_at([0.0; 3])));
            }
            assert!(worker.defer_shot(snap * 10_000, [0.0; 3], 0, false));
            out.absorb_effects(&mut worker);
            assert!(worker.visuals.is_empty() && worker.sounds.is_empty());
        }
        assert_eq!(out.effects.visuals.len(), 600);
        assert_eq!(out.effects.sounds.len(), 3);
        assert_eq!(out.dropped(), 0);
        let mut seen = std::collections::HashSet::new();
        let mut prev_id: Option<u64> = None;
        for (i, ev) in out.effects.visuals.iter().enumerate() {
            if let Some(p) = prev_id {
                assert!(ev.id > p, "merged ids keep insertion order");
            }
            prev_id = Some(ev.id);
            let want = (i as u64 / 200) * 10_000 + (i as u64 % 200);
            assert_eq!(ev.tick, want, "tick {i}");
            assert!(seen.insert(ev.id));
        }
        for (i, ev) in out.effects.sounds.iter().enumerate() {
            assert_eq!(ev.tick, i as u64 * 10_000);
            assert!(seen.insert(ev.id), "merged channel ids are unique");
        }
    }

    #[test]
    fn fx_backlog_counts_producer_and_window_overflows_once() {
        let mut out = Output::default();
        let mut worker = Effects { audio: true, ..Default::default() };
        let shot = gwe_sound::PositionalShot { position: [1.0; 3], volume: 1.0 };
        let shots = vec![shot; gwe_headless::sim::SHOT_EVENT_CAP];
        for tick in 0..sim_app::MAX_STEPS_PER_FRAME as u64 {
            for _ in 0..MAX_EFFECTS {
                assert!(worker.muzzle_flash(tick, flash_at([0.0; 3])));
            }
            for _ in 0..MAX_SOUND_EFFECTS {
                assert!(worker.defer_shot(tick, [0.0; 3], 0, false));
            }
            out.absorb_effects(&mut worker);
            out.append_shots(&shots);
        }
        assert_eq!(out.dropped(), 0);
        for _ in 0..MAX_EFFECTS {
            assert!(worker.muzzle_flash(99, flash_at([0.0; 3])));
        }
        assert!(!worker.muzzle_flash(99, flash_at([0.0; 3])));
        assert!(worker.defer_shot(99, [0.0; 3], 0, false));
        out.absorb_effects(&mut worker);
        out.append_shots(&[shot]);
        out.absorb_effects(&mut worker);
        assert_eq!(worker.dropped(), 0);
        assert_eq!(out.effects.visuals.len(), PENDING_VISUALS);
        assert_eq!(out.effects.sounds.len(), PENDING_SOUNDS);
        assert_eq!(out.shots.len(), PENDING_SHOTS);
        assert_eq!(out.effects.dropped_visual, MAX_EFFECTS as u64 + 1);
        assert_eq!(out.effects.dropped_sound, 1);
        assert_eq!(out.dropped_shots, 1);
        assert_eq!(out.dropped(), MAX_EFFECTS as u64 + 3);
    }

    #[test]
    fn fx_backlog_survives_seven_combat_ticks_and_drains_once() {
        let mut worker = Effects::default();
        let mut out = Output::default();
        for tick in 1..=7 {
            for _ in 0..64 {
                assert!(worker.muzzle_flash(tick, flash_at([0.0; 3])));
            }
            for _ in 0..16 {
                assert!(worker.tracer(tick, Tracer::new([0.0; 3], [0.0, 0.0, 1.0])));
                assert!(worker.impact(tick, ImpactFx::default()));
            }
            out.absorb_effects(&mut worker);
        }
        let mut consumer = Effects::default();
        std::mem::swap(&mut consumer.visuals, &mut out.effects.visuals);
        assert_eq!(consumer.visuals.len(), 672);
        for (i, event) in consumer.visuals.iter().enumerate() {
            assert_eq!((event.id, event.tick), (i as u64, 1 + i as u64 / 96));
        }
        assert!(worker.impact(8, ImpactFx::default()));
        out.absorb_effects(&mut worker);
        assert_eq!(out.effects.visuals.len(), 1);
        assert_eq!(out.effects.visuals[0].id, 672);
        assert_eq!(out.peak_visuals, 672);
        assert_eq!(out.dropped(), 0);
    }

    #[test]
    #[ignore = "requires Factory assets in GWE_ROOT"]
    fn factory_fx_bursts() {
        let root = std::env::var("GWE_ROOT").unwrap();
        for (n, ticks) in [(10_000, 720), (50_000, 1206)] {
            let mut rt = sim_app::SimRuntime::new_with_combat(&root, "factory", n, true).unwrap();
            let mut shots = sim_app::ShotFrame::default();
            let mut fx = Effects::default();
            let mut out = Output::default();
            let mut old_loss = 0;
            let mut old_shots = 0;
            let mut received = 0;
            for i in 1..=ticks {
                let plan = rt.schedule_frame(1.0 / 60.0, false);
                assert_eq!(plan.steps, 1);
                rt.run_ticks(&plan, None, Some(&mut shots), Some(&mut fx)).unwrap();
                out.absorb_effects(&mut fx);
                if let Some((_, events)) = shots.take(rt.world_epoch()) {
                    out.append_shots(events);
                }
                // A window that consumes only every 150 ms.
                if i % 9 == 0 {
                    old_loss += out.effects.visuals.len().saturating_sub(MAX_EFFECTS);
                    old_shots += out.shots.len().saturating_sub(gwe_headless::sim::SHOT_EVENT_CAP);
                    for event in out.effects.visuals.drain(..) {
                        assert_eq!(event.id, received);
                        received += 1;
                    }
                    out.shots.clear();
                }
            }
            println!(
                "FX {n} ticks={ticks} received={received} peaks={}/{} old_loss={old_loss}/{old_shots} lost={}",
                out.peak_visuals, out.peak_shots, out.dropped()
            );
            assert!(received > 0);
            assert_eq!(out.dropped(), 0);
        }
    }

    /// Plan 98 A/1: playback advances the visual clock once and plays the
    /// queued visual requests in insertion order with their ticks, then the
    /// deferred sound requests; the queues are empty afterwards.
    #[test]
    fn fx_play_preserves_order_and_ticks() {
        let mut fx = Effects::default();
        fx.audio = true;
        assert!(fx.muzzle_flash(4, flash_at([0.0; 3])));
        assert!(fx.tracer(
            5,
            Tracer::new([0.0; 3], [0.0, 0.0, 1.0])
        ));
        assert!(fx.impact(6, ImpactFx::default()));
        assert!(fx.defer_shot(6, [0.0; 3], 0, false));
        assert!(fx.defer_click(7, "weapon_empty"));
        let mut sink = RecordingSink::default();
        fx.play_into(&mut sink, None, 0.016);
        assert_eq!(sink.advances, 1);
        assert_eq!(
            sink.visuals,
            [("flash", 4), ("tracer", 5), ("impact", 6)]
        );
        assert!(fx.visuals.is_empty());
        assert!(fx.sounds.is_empty());
        // A second play has nothing left: no duplicate playback.
        fx.play_into(&mut sink, None, 0.016);
        assert_eq!(sink.visuals.len(), 3);
        assert_eq!(sink.advances, 2);
    }
}
