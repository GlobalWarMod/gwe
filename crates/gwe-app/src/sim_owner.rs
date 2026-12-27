//! MT6 B. The local world has one owner. Only immutable poses and bounded
//! input / presentation messages cross the window boundary. No graphics,
//! Lua, save store, audio device or window handles enter the simulation.
use crate::{
    audio_app, body_app, cutaway_app, player, sim_app, viewmodel_app::laser, weapon_app,
    world_view, WindowedState,
};
use glam::Vec3;
use gwe_core::fixed_clock::FrameSchedule;
use gwe_render::{ImpactFx, MuzzleFlash, Tracer};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use weapon_app::{WeaponFxSink, WeaponInput};

const MAX_EDGES: usize = 64;
const MAX_EFFECTS: usize = 512;
const MAX_SHOTS: usize = 4096;

#[derive(Clone, Copy, Default)]
pub(super) struct Input {
    pub jump_mark: Option<(u64, f64)>,
    pub movement: player::PlayerInput,
    pub weapon: WeaponInput,
    pub camera: Vec3,
    pub muzzle: Option<[f32; 3]>,
    pub ray: Option<(Vec3, Vec3)>,
    pub cuts: cutaway_app::CutawayOptions,
    pub time_ms: f32,
    yaw_pitch: Option<(f32, f32)>,
}

impl Input {
    fn has_edge(&self) -> bool {
        self.movement.jump || self.weapon.fire || self.weapon.reload
    }
    fn held(mut self) -> Self {
        self.jump_mark = None;
        self.movement.jump = false;
        self.weapon = WeaponInput::default();
        self
    }
}

#[derive(Default)]
struct Commands {
    stop: bool,
    held: Input,
    edges: VecDeque<(Instant, Input)>,
}

impl Commands {
    fn offer(&mut self, input: Input) -> Result<(), String> {
        if self.stop {
            return Err("MT6 owner closed".into());
        }
        if input.has_edge() {
            if self.edges.len() >= MAX_EDGES {
                return Err("MT6 input queue full".into());
            }
            self.edges.push_back((Instant::now(), input));
        }
        self.held = input.held();
        Ok(())
    }
    fn take(&mut self) -> Input {
        if let Some((at, input)) = self.edges.pop_front() {
            gwe_profiler::plot("mt6/input_age_ms", at.elapsed().as_secs_f64() * 1000.);
            input
        } else {
            self.held
        }
    }
}

enum Effect {
    Flash(MuzzleFlash),
    Tracer(Tracer),
    Impact(ImpactFx),
    Shot([f32; 3]),
    Click(&'static str),
}

#[derive(Default)]
struct Effects {
    items: Vec<Effect>,
    dropped: u64,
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

    fn push(&mut self, event: Effect) -> bool {
        if self.items.len() >= MAX_EFFECTS {
            self.dropped += 1;
            return false;
        }
        self.items.push(event);
        true
    }
    fn play(
        &mut self,
        renderer: &mut gwe_render::Renderer,
        mut audio: Option<&mut audio_app::AudioApp>,
        dt: f32,
    ) {
        let mut fx = weapon_app::RendererFx::new(renderer);
        if dt > 0. {
            fx.advance(dt);
        }
        for item in self.items.drain(..) {
            match item {
                Effect::Flash(f) => {
                    fx.muzzle_flash(f);
                }
                Effect::Tracer(t) => {
                    fx.tracer(t);
                }
                Effect::Impact(i) => {
                    fx.impact(i);
                }
                Effect::Shot(p) => {
                    if let Some(a) = audio.as_deref_mut() {
                        self.shots_played +=
                            u64::from(a.play_weapon_shot(p, weapon_app::PLAYER_SHOT_VOLUME));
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
            }
        }
    }
}

impl WeaponFxSink for Effects {
    fn advance(&mut self, _dt: f32) {}
    fn muzzle_flash(&mut self, f: MuzzleFlash) -> bool {
        self.push(Effect::Flash(f))
    }
    fn tracer(&mut self, t: Tracer) -> bool {
        self.push(Effect::Tracer(t))
    }
    fn impact(&mut self, i: ImpactFx) -> bool {
        self.push(Effect::Impact(i))
    }
    fn defer_shot(&mut self, p: [f32; 3]) {
        if self.audio {
            self.push(Effect::Shot(p));
        }
    }
    fn defer_click(&mut self, role: &'static str) -> bool {
        self.audio && self.push(Effect::Click(role))
    }
}

pub(super) struct Frame {
    pub view: Arc<world_view::WorldView>,
    pub body: Option<body_app::BodyInput>,
    pub listener: Option<gwe_sound::PlayerState>,
    pub eye: Option<Vec3>,
    pub laser: Option<laser::LaserSolve>,
    pub cuts: Option<cutaway_app::CutFrame>,
    pub last_ms: f32,
    pub at: Instant,
}

#[derive(Default)]
pub(super) struct Output {
    jump: Option<(u64, f64, u64, Instant)>,
    // Replaceable presentation, independent of the one-shot streams.
    latest: Option<Frame>,
    clock: Option<FrameSchedule>,
    effects: Effects,
    shots: Vec<gwe_sound::PositionalShot>,
    sound: Option<gwe_sound::SimSnapshot>,
    dropped: u64,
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
            a.frame(0., false, state, Some((snapshot, &self.shots)));
        }
        self.effects.play(renderer, audio, 0.);
        self.effects.account(weapon);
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
        for e in effects.items.drain(..) {
            self.effects.push(e);
        }
        self.dropped +=
            std::mem::take(&mut effects.dropped) + std::mem::take(&mut self.effects.dropped);
        if let Some((snap, events)) = shots {
            self.sound = Some(snap);
            let take = events.len().min(MAX_SHOTS - self.shots.len());
            self.shots.extend_from_slice(&events[..take]);
            self.dropped += (events.len() - take) as u64;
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
    rt: sim_app::SimRuntime,
    player: Option<player::PlayerSystem>,
    weapon: Option<weapon_app::WeaponApp>,
    views: world_view::WorldViewStore,
    cutaway: cutaway_app::CutawayApp,
    laser: Option<gwe_items::hud::LaserConfig>,
    shots: Option<sim_app::ShotFrame>,
    time: Instant,
}

impl World {
    fn frame(
        &self,
        laser: Option<laser::LaserSolve>,
        cuts: Option<cutaway_app::CutFrame>,
    ) -> Frame {
        let pl = self.player.as_ref();
        Frame {
            view: self
                .views
                .reader()
                .pin(self.rt.world_epoch())
                .expect("MT6 initial publication"),
            listener: pl.map(audio_app::player_state),
            body: pl.map(|p| body_app::BodyInput {
                feet: p.controller.player.position,
                ..body_app::BodyInput::from_player(p, false)
            }),
            eye: pl.map(|p| p.controller.interpolated_eye(1.) + p.view_offset()),
            laser,
            cuts,
            last_ms: self.rt.last_tick_ms() as f32,
            at: Instant::now(),
        }
    }

    fn run(&mut self, commands: &Mutex<Commands>, output: &Mutex<Output>) -> Result<(), String> {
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
        loop {
            let due = self.time
                + Duration::from_secs_f64((1. / self.rt.hz as f64 - self.rt.accumulator()).max(0.));
            let stopping = {
                let c = commands.lock().unwrap();
                c.stop && c.edges.is_empty()
            };
            if stopping {
                break;
            }
            let now = Instant::now();
            if now < due {
                let _wait = gwe_profiler::tracy_zone!("mt6/deadline_wait");
                thread::park_timeout(due - now);
                continue;
            }
            let _cycle = gwe_profiler::zone!("mt6/owner");
            let raw = (now - self.time).as_secs_f32();
            self.time = now;
            let batch = self.rt.schedule_frame(raw, false);
            // The player mirror must keep the original fractional remainder and
            // diagnostics. Only the authoritative schedule decides how many
            // one-step movement calls can run, interleaved with world ticks.
            let player_clock = if let Some(p) = self.player.as_ref() {
                let mut clock = p.player_clock().clone();
                if clock.advance(raw, false) != batch.steps {
                    return Err("MT6 player/world clocks diverged".into());
                }
                Some(clock)
            } else {
                None
            };
            if batch.steps == 0 {
                if let (Some(p), Some(clock)) = (self.player.as_mut(), player_clock) {
                    *p.player_clock_mut() = clock;
                }
                continue;
            }
            let late = (now - due).as_secs_f64() * 1000.;
            late_ms = late_ms.max(late);
            gwe_profiler::plot("mt6/late_ms", late);
            for tick in batch.ticks() {
                let _step = gwe_profiler::zone!("mt6/step");
                let plan = single_step(batch, tick);
                let input = commands.lock().unwrap().take();
                if let Some(pl) = self.player.as_mut() {
                    if let Some((yaw, pitch)) = input.yaw_pitch {
                        pl.controller.player.yaw = yaw;
                        pl.controller.player.pitch = pitch;
                    }
                    *pl.player_clock_mut() = Default::default();
                    let ran = crate::player_frame::advance(
                        pl,
                        None,
                        &input.movement,
                        plan.step as f32,
                        false,
                        Some(&mut self.rt.sim.physics),
                    )?;
                    if ran != plan.steps as usize {
                        return Err(format!(
                            "MT6 clock mismatch: player {ran}, world {}",
                            plan.steps
                        ));
                    }
                }
                let jump = input
                    .jump_mark
                    .map(|(id, arrived)| (id, arrived, tick, Instant::now()));
                self.rt.run_schedule_with_shots(&plan, self.shots.as_mut());
                if let (Some(weapon), Some(player)) = (self.weapon.as_mut(), self.player.as_ref()) {
                    weapon.apply_schedule(
                        &plan,
                        0.,
                        input.weapon,
                        weapon_app::aim_from_player(player),
                        &self.rt.sim.physics,
                        Some(player.character),
                        input.muzzle,
                        &mut effects,
                        None,
                    );
                }
                let _publish = gwe_profiler::zone!("mt6/publish");
                // The time between render frames is independent of the owner
                // clock. Show the committed pose instead of an old fractional pose.
                let version = self.views.publish_world(&self.rt.sim, 1.);
                let cuts = if input.cuts.settings.enabled {
                    self.cutaway.compute(
                        input.cuts,
                        Some(version),
                        Some(&self.rt.sim.physics),
                        None,
                        self.player.as_ref(),
                        input.camera,
                        input.time_ms,
                    );
                    Some(self.cutaway.result())
                } else {
                    None
                };
                let laser = input
                    .ray
                    .zip(self.laser.as_ref())
                    .map(|((cam, dot), config)| {
                        let w = laser::LaserWorld {
                            world: &self.rt.sim.physics,
                            exclude_character: self.player.as_ref().map(|p| p.character),
                        };
                        laser::solve_laser(cam, dot, config, &w)
                    });
                let frame = self.frame(laser, cuts);
                let shots = self
                    .shots
                    .as_mut()
                    .and_then(|s| s.take(self.rt.world_epoch()));
                {
                    let mut out = output.lock().unwrap();
                    if out.jump.is_none() {
                        out.jump = jump;
                    }
                    out.merge(plan, frame, &mut effects, shots);
                }
                steps += plan.steps as u64;
                lost += plan.dropped_steps as u64;
                clips += plan.clipped_time;
            }
            if let (Some(p), Some(clock)) = (self.player.as_mut(), player_clock) {
                p.set_alpha(clock.alpha());
                *p.player_clock_mut() = clock;
            }
        }
        let elapsed = began.elapsed().as_secs_f64();
        let out = output.lock().unwrap();
        println!("mt6 owner: ticks={steps} elapsed_s={elapsed:.4} hz={:.3} dropped_steps={lost} clipped_ms={:.3} max_late_ms={late_ms:.3} skipped_views={} replaced_views={} dropped_effects={}",steps as f64/elapsed.max(1e-9),clips*1000.,self.views.skipped(),out.replaced,out.dropped);
        Ok(())
    }
}

type Worker = JoinHandle<Result<Box<World>, String>>;
pub(super) struct Owner {
    commands: Arc<Mutex<Commands>>,
    output: Arc<Mutex<Output>>,
    worker: Option<Worker>,
    pub frame: Frame,
    pub look: Option<player::PlayerController>,
    effects: Effects,
    shots: Vec<gwe_sound::PositionalShot>,
    sound: Option<gwe_sound::SimSnapshot>,
    pub fresh: bool,
    remainder: f64,
    frames: u64,
    fresh_frames: u64,
    age_ms: f64,
    max_age: f64,
}

impl Owner {
    pub fn requested(local: bool) -> bool {
        match std::env::var("GWE_MT_OWNER").as_deref() {
            Ok("thread") if local => {
                println!("mt6: local threaded owner requested");
                true
            }
            Ok("thread") => {
                println!("mt6: using window owner (requires local --sim without networking)");
                false
            }
            Ok("window") | Err(std::env::VarError::NotPresent) => false,
            _ => {
                log::warn!("invalid GWE_MT_OWNER (window, thread), using window");
                false
            }
        }
    }

    fn spawn(world: Box<World>, input: Input) -> Result<Self, String> {
        let frame = world.frame(None, None);
        let look = world.player.as_ref().map(|p| p.controller.clone());
        let remainder = world.rt.accumulator();
        let commands = Arc::new(Mutex::new(Commands {
            held: input.held(),
            ..Default::default()
        }));
        let output = Arc::new(Mutex::new(Output::default()));
        let inq = commands.clone();
        let out = output.clone();
        let worker = thread::Builder::new()
            .name("gwe-sim-owner".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let mut world = world;
                let result = world.run(&inq, &out);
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
            frame,
            look,
            effects: Effects::default(),
            shots: vec![],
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
        let (latest, clock, jump) = {
            let mut o = self.output.lock().map_err(|_| "MT6 publication failure")?;
            std::mem::swap(&mut self.effects.items, &mut o.effects.items);
            self.shots.clear();
            std::mem::swap(&mut self.shots, &mut o.shots);
            self.sound = o.sound.take();
            (o.latest.take(), o.clock.take(), o.jump.take())
        };
        self.fresh = latest.is_some();
        if let Some(frame) = latest {
            self.frame = frame;
            self.fresh_frames += 1;
        }
        if let Some(plan) = clock {
            self.remainder = plan.remainder;
            timeline.schedule(&plan);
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
        Ok(timeline.owner_frame(attempt, h.tick, start, jump))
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
        handle.thread().unpark();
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
        result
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
            rt,
            player: self.player.take(),
            weapon: self.weapon.take(),
            views,
            cutaway: self.cutaway.for_owner(),
            laser: self.viewmodel.as_ref().and_then(|v| v.laser_config()),
            shots: self.sim_shots.take(),
            time: self.last_frame,
        });
        self.owner = Some(Owner::spawn(world, input)?);
        Ok(())
    }
    pub(super) fn stop_owner(&mut self) -> Result<(), String> {
        let Some(mut owner) = self.owner.take() else {
            return Ok(());
        };
        let mut world = owner.close()?;
        owner.effects.account(world.weapon.as_mut());
        let mut tail = std::mem::take(&mut *owner.output.lock().unwrap());
        // Retaining the version here would keep a writer slot pinned.
        tail.latest = None;
        let pending = tail.clock;
        self.owner_tail = Some((world.rt.world_epoch(), tail));
        self.frame_stats
            .timeline
            .drain_owner(owner.frame.view.header().tick, pending);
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
    fn edges_survive_overwrite_in_fifo_order_and_do_not_repeat() {
        let mut q = Commands::default();
        for i in 0..MAX_EDGES {
            let mut input = Input::default();
            input.movement.jump = true;
            input.weapon.fire = i % 2 == 0;
            input.time_ms = i as f32;
            q.offer(input).unwrap();
        }
        let mut last = Input::default();
        last.weapon.reload = true;
        assert!(q.offer(last).is_err());
        last.weapon.reload = false;
        last.movement.strafe = -1.;
        q.offer(last).unwrap();
        for i in 0..MAX_EDGES {
            let input = q.take();
            assert!(input.movement.jump);
            assert_eq!(input.weapon.fire, i % 2 == 0);
            assert_eq!(input.time_ms, i as f32);
        }
        assert!(!q.take().has_edge());
        assert_eq!(q.take().movement.strafe, -1.);
        q.stop = true;
        assert!(q.offer(last).is_err());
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
            let rt = sim_app::SimRuntime::new_with_combat(&root, "factory", n, true).unwrap();
            let mut views = world_view::WorldViewStore::new(rt.world_epoch());
            views.publish_world(&rt.sim, 0.);
            let world = Box::new(World {
                rt,
                player: None,
                weapon: None,
                views,
                cutaway: cutaway_app::CutawayApp::new(vec![]),
                laser: None,
                shots: Some(sim_app::ShotFrame::default()),
                time: Instant::now(),
            });
            let mut owner = Owner::spawn(world, Input::default()).unwrap();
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
            assert_eq!(out.dropped, 0);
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
}
