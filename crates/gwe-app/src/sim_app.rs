//! World simulation embedded in the app: owns a `gwe_headless::sim::WorldSim`
//! built for the loaded level and ticks it.
//!
//! * headless mode runs exactly one fixed tick per rendered frame (deterministic);
//! * windowed mode integrates real frame time with an accumulator and runs fixed
//!   60 Hz steps (at most [`MAX_STEPS_PER_FRAME`] per frame).
//!
//! The accumulator arithmetic is the shared fixed-step rule
//! [`gwe_core::fixed_clock::plan_fixed_steps`] (plan 53 §4 T1), the same function
//! the player clock (`gwe_net_session::player_clock::FixedClock`) calls: for the
//! same frame sequence both drivers run the same number of steps and keep the same
//! remainder. The fractional remainder stays below one step; whole steps skipped
//! at the cap and frame time cut by [`gwe_core::fixed_clock::MAX_FRAME_DT`] are
//! counted in [`SimRuntime::dropped_steps`] / [`SimRuntime::dropped_time`].
//!
//! Tick wall times are sampled for the avg/p95/p99/max report lines.

use std::time::Instant;

use gwe_core::fixed_clock::{
    FixedClock, FrameSchedule, PausePolicy, DEFAULT_MAX_STEPS_PER_FRAME,
};
use gwe_headless::sim::{BulletKind, ShotEvent, SimConfig, WorldSim};
use gwe_render::Tracer;

mod phase_windows;
#[cfg(test)]
mod tick_tape;
mod shot_frame;
pub(crate) use shot_frame::{acoustic_blocked, Flyby, ShotFrame, FLYBY_RAYS};
use phase_windows::PhaseWindows;

/// Maximum fixed steps run inside one windowed frame (spike guard against
/// runaway catch-up after a long hitch).
pub const MAX_STEPS_PER_FRAME: usize = DEFAULT_MAX_STEPS_PER_FRAME as usize;

/// Maximum number of tick wall times kept in the ring: fixed, so the runtime
/// memory does not grow with the number of ticks (4096 samples = 32 KiB).
const SAMPLE_RING: usize = 4096;

// Leave capacity for player effects and for particles from previous ticks.
const NPC_CONTACT_FX_PER_TICK: usize = 16;

/// Bounded ring of tick wall times in milliseconds with a running average.
/// Percentiles sort a copy only when a report asks for them (never per tick).
#[derive(Clone, Debug)]
struct SampleRing {
    /// Backing storage (`buf.len() == SAMPLE_RING`), allocated once.
    buf: Vec<f64>,
    /// Slot of the next sample.
    next: usize,
    /// Filled slots (`<= buf.len()`).
    len: usize,
    /// Sum of the values currently in the ring (running average).
    sum: f64,
}

impl SampleRing {
    fn new() -> Self {
        Self {
            buf: vec![0.0; SAMPLE_RING],
            next: 0,
            len: 0,
            sum: 0.0,
        }
    }

    /// Records one sample, evicting the oldest value once the ring is full.
    fn push(&mut self, value: f64) {
        if self.len < self.buf.len() {
            self.len += 1;
            self.sum += value;
        } else {
            self.sum -= self.buf[self.next];
            self.sum += value;
        }
        self.buf[self.next] = value;
        self.next = (self.next + 1) % self.buf.len();
    }

    fn len(&self) -> usize {
        self.len
    }

    fn capacity(&self) -> usize {
        self.buf.len()
    }

    fn iter(&self) -> impl Iterator<Item = f64> + '_ {
        self.buf[..self.len].iter().copied()
    }

    fn avg(&self) -> f64 {
        if self.len == 0 {
            0.0
        } else {
            self.sum / self.len as f64
        }
    }

    fn max(&self) -> f64 {
        self.iter().fold(0.0f64, f64::max)
    }

    /// Nearest-rank percentile (`p` in `0..=1`) over the samples in the ring.
    fn percentile(&self, p: f64) -> f64 {
        if self.len == 0 {
            return 0.0;
        }
        let mut sorted = self.iter().collect::<Vec<f64>>();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = ((sorted.len() as f64) * p).ceil() as usize;
        sorted[idx.clamp(1, sorted.len()) - 1]
    }
}

/// Simulation runtime: the world sim, its fixed step and tick-time samples.
pub struct SimRuntime {
    pub sim: WorldSim,
    pub(crate) host_corpses: crate::moving_prop::ragdolls::Ragdolls,
    pub level: String,
    pub agents: usize,
    pub hz: u32,
    /// Actual fixed count/time limits used at construction (MT0).
    budget_line: String,
    /// Fixed tick step (seconds).
    pub dt: f32,
    /// Tick wall times in milliseconds: bounded ring of the last
    /// [`SAMPLE_RING`] ticks with a running average.
    samples: SampleRing,
    /// The single fixed-step clock owner of this world (plan 62 §4 T1):
    /// carried remainder, tick numbers and cumulative loss counters.
    clock: FixedClock,
    ticks: u64,
    world_epoch: u64,
    /// Wall time of the most recent [`SimRuntime::tick_once`] in ms.
    last_tick_ms: f64,
    phase_windows: Option<PhaseWindows>,
    /// Shot events drained from the world queue so far, independently of any
    /// consumer (sound, FX or none): total, `ShotFired`, `BulletImpact`.
    shot_events_drained: u64,
    shot_fired_drained: u64,
    bullet_impact_drained: u64,
    npc_flashes_submitted: u64,
    npc_flashes_skipped: u64,
    npc_tracers_submitted: u64,
    npc_impacts_submitted: u64,
}
impl SimRuntime {
    /// Builds the world sim for `level` (`level.cform` trimesh, `level.ai` nav
    /// graph, `agents` NPCs) with the default 60 Hz fixed step.
    #[cfg(test)]
    pub fn new(root: &str, level: &str, agents: usize) -> Result<Self, String> {
        Self::new_with_combat(root, level, agents, false)
    }

    /// Like [`Self::new`], with real combat (`--combat`) optionally enabled so
    /// the simulation fires and counts shots (`WorldSim::counters.shots`).
    #[cfg(test)]
    pub fn new_with_combat(
        root: &str,
        level: &str,
        agents: usize,
        combat: bool,
    ) -> Result<Self, String> {
        Self::new_with_cform(root, level, agents, combat, false, false, None)
    }

    pub fn new_with_cform(
        root: &str,
        level: &str,
        agents: usize,
        combat: bool,
        alife: bool,
        campaign: bool,
        prepared: Option<(&gwe_assets_xray::CformMesh, usize)>,
    ) -> Result<Self, String> {
        Self::new_with_cform_and_ice(root, level, agents, combat, alife, campaign, prepared, false)
    }

    pub fn new_with_cform_and_ice(
        root: &str,
        level: &str,
        agents: usize,
        combat: bool,
        alife: bool,
        campaign: bool,
        prepared: Option<(&gwe_assets_xray::CformMesh, usize)>,
        prepare_ice: bool,
    ) -> Result<Self, String> {
        let _z = gwe_profiler::zone!("sim/build");
        let cfg = SimConfig {
            root: root.to_owned(),
            level: level.to_owned(),
            agents,
            hz: 60,
            lua_module: campaign.then(|| "gwe_campaign".to_owned()),
            lua_tick_interval: if campaign { 1 } else { SimConfig::default().lua_tick_interval },
            alife,
            combat,
            // Plan 44A: deterministic stepping — the per-tick plan/nav counts
            // (`plan_budget` / `nav_budget`, default 32) still bound the work,
            // but wall-clock time budgets would make the tick outcome depend
            // on machine load and break save/load continuation determinism.
            plan_budget_us: 0,
            nav_budget_us: 0,
            ..SimConfig::default()
        };
        let cover_profile = crate::level::cover_capture_profile(level)?;
        let npc_air_qa = std::env::var("GWE_NPC_AIR_QA").as_deref() == Ok("1");
        if npc_air_qa && cover_profile != Some(gwe_configs::cover_profiles::CoverProfile::LowWall) {
            return Err("GWE_NPC_AIR_QA requires GWE_COVER_CAPTURE_PROFILE=LowWall".into());
        }
        let sim = if let Some(profile) = cover_profile {
            if agents != 2 || !combat || alife || campaign {
                return Err("cover capture requires --sim --sim-agents 2 --combat".into());
            }
            if npc_air_qa {
                WorldSim::new_npc_air_qa(&cfg)?
            } else {
                WorldSim::new_cover_capture(&cfg, profile)?
            }
        } else {
            let mut sim = WorldSim::new_with_cform_and_ice(&cfg, prepared, prepare_ice)
                .map_err(|e| format!("world sim: {e}"))?;
            if std::env::var("GWE_ESCAPE_DUEL").as_deref() == Ok("1") {
                if level != "l01_escape" || agents != 2 || !combat || alife || campaign || cfg.hz != 60 {
                    return Err("GWE_ESCAPE_DUEL requires l01_escape, --sim --sim-agents 2 --combat at 60 Hz".into());
                }
                sim.setup_escape_duel()?;
            } else {
                crate::pda_app::populate_residents(root, level, &mut sim)?;
            }
            sim
        };
        Ok(Self {
            sim,
            host_corpses: Default::default(),
            level: level.to_owned(),
            agents,
            hz: cfg.hz,
            budget_line: format!(
                "sim budgets: plan={} plan_us={} nav={} nav_us={} combat={}",
                cfg.plan_budget, cfg.plan_budget_us, cfg.nav_budget, cfg.nav_budget_us, cfg.combat
            ),
            dt: 1.0 / cfg.hz as f32,
            samples: SampleRing::new(),
            clock: FixedClock::new(cfg.hz, MAX_STEPS_PER_FRAME as u32),
            ticks: 0,
            world_epoch: 1,
            last_tick_ms: 0.0,
            phase_windows: PhaseWindows::from_env(),
            shot_events_drained: 0,
            shot_fired_drained: 0,
            bullet_impact_drained: 0,
            npc_flashes_submitted: 0,
            npc_flashes_skipped: 0,
            npc_tracers_submitted: 0,
            npc_impacts_submitted: 0,
        })
    }

    /// Runs exactly one fixed tick and records its wall time (ms).
    #[allow(dead_code)] // one-step diagnostics and tests
    pub fn tick_once(&mut self) -> f64 {
        self.tick_collect(None, &mut None, None)
    }

    fn tick_collect(
        &mut self,
        mut sounds: Option<&mut ShotFrame>,
        fx: &mut Option<&mut dyn crate::weapon_app::WeaponFxSink>,
        player: Option<&crate::player::PlayerSystem>,
    ) -> f64 {
        let t = Instant::now();
        let lake = player
            .and_then(|pl| pl.climate_tracks())
            .filter(|_| self.sim.physics.local_ice_ready())
            .map(|t| (t, t.water_motion()))
            .filter(|(t, motion)| motion.npc_budget > 0
                && (motion.npc_swim.is_some() || motion.npc_kg > 0. && t.ice_active()));
        if let Some((tracks, motion)) = lake {
            let mut contact = |feet: gwe_physics::Vec3, speed, dt| {
                if motion.npc_kg > 0. && tracks.ice_active() {
                    tracks.ice_contact_mass(feet.to_array(), speed, dt, motion.npc_kg).is_some()
                } else {
                    tracks.ice_closed(feet.x, feet.z)
                }
            };
            if let Some(settings) = motion.npc_swim {
                let exit = motion.npc_exit.filter(|_| motion.npc_kg > 0. && tracks.ice_active());
                self.sim.tick_with_npc_water_motion(
                    motion.npc_budget, settings, motion.current, exit, &mut contact, &|x, z| {
                        tracks.water_height_at(x, z).map(|height| (height, tracks.ice_closed(x, z)))
                    },
                );
            } else {
                self.sim.tick_with_npc_ice(motion.npc_budget, &mut contact);
            }
        } else {
            self.sim.tick();
        }
        if let Some(frame) = sounds.as_deref_mut() {
            let listener = player.map(|player| (
                glam::Vec3::from_array(crate::audio_app::listener_position(player)),
                player.character,
            )).or(frame.owner_listener);
            if let Some((eye, character)) = listener {
                frame.collect_flybys(self.sim.flight_segments(), &self.sim.physics, eye, character);
            }
        }
        // Drain once per committed tick even with no sound device. Otherwise
        // the bounded queue overflows and its saved drop counter depends on
        // whether playback was enabled or how many ticks ran per presentation.
        // The drain accounting below runs for every consumer (sound, FX or
        // none): each fact is drained exactly once, so a run without a sound
        // device neither loses nor duplicates shot facts.
        if !self.sim.shot_events().is_empty() {
            let _z = gwe_profiler::zone!("sim/shot_events");
            let events = self.sim.shot_events();
            self.shot_events_drained += events.len() as u64;
            // Bound visual work per committed tick even during simultaneous
            // volleys. Sound and drain accounting still see every fact.
            let mut attempted = 0usize;
            let mut shown = 0usize;
            let mut contacts = 0;
            let mut previous = None;
            for ev in events {
                let fired = previous.replace(ev);
                match ev {
                    ShotEvent::ShotFired { tick, origin, direction, seed, .. } => {
                        self.shot_fired_drained += 1;
                        if let Some(sink) = fx.as_deref_mut() {
                            if attempted < gwe_render::FLASH_MAX {
                                let mut flash = gwe_render::MuzzleFlash::new(*origin, *direction);
                                flash.seed = *seed;
                                shown += usize::from(sink.muzzle_flash(*tick, flash));
                            }
                            attempted += 1;
                        }
                    }
                    ShotEvent::BulletImpact { tick, shooter, bullet, kind, point, normal, surface, .. } => {
                        self.bullet_impact_drained += 1;
                        // The authoritative stream emits the two facts together. Drop an
                        // orphan (queue overflow) rather than invent a start or a contact.
                        if let (Some(sink), Some(ShotEvent::ShotFired {
                            bullet: fired_id, tick: fired_tick, shooter: fired_shooter, origin, direction, ..
                        })) = (fx.as_deref_mut(), fired) {
                            if *kind != BulletKind::Miss && tick == fired_tick
                                && bullet == fired_id && shooter == fired_shooter && contacts < NPC_CONTACT_FX_PER_TICK
                            {
                                contacts += 1;
                                self.npc_tracers_submitted += u64::from(sink.tracer(*tick, Tracer::new(*origin, *point)));
                                let impact = crate::weapon_app::contact_fx(
                                    *point, direction.map(|x| -x), *normal, *surface, *kind,
                                );
                                self.npc_impacts_submitted += u64::from(sink.impact(*tick, impact));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if attempted > 0 {
                self.npc_flashes_submitted += shown as u64;
                self.npc_flashes_skipped += (attempted - shown) as u64;
                gwe_profiler::plot("sim/shot_flashes_accepted", shown as f64);
                gwe_profiler::plot("sim/shot_flashes_skipped", (attempted - shown) as f64);
            }
            if let Some(frame) = sounds {
                frame.collect(events);
            }
        }
        self.sim.clear_shot_events();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        self.samples.push(ms);
        self.ticks += 1;
        self.last_tick_ms = ms;
        if let Some(phases) = &mut self.phase_windows {
            phases.record(&self.sim, self.world_epoch, ms);
        }
        ms
    }

    /// Schedules one frame of this world from the raw real frame delta
    /// `raw_dt` (seconds, unclamped — the clock applies the
    /// [`gwe_core::fixed_clock::MAX_FRAME_DT`] clamp and reports the clipped
    /// part) under the pause policy `paused` (`PausePolicy::Hold` when `true`:
    /// no time is accounted, no step is due, the remainder and alpha freeze).
    ///
    /// The returned [`FrameSchedule`] is the single source of the frame's step
    /// count and tick numbers: the caller runs exactly `plan.ticks()` in every
    /// phase (player/actions before the world physics, then the publication).
    /// Cancelling `plan.steps` is done by simply not calling [`Self::run_schedule`]:
    /// the clock already consumed the time (a cancelled step is reported as
    /// simulated, never silently replayed).
    pub fn schedule_frame(&mut self, raw_dt: f32, paused: bool) -> FrameSchedule {
        self.schedule_paced(raw_dt, paused, 0)
    }

    pub(crate) fn schedule_paced(&mut self, raw_dt: f32, paused: bool, cap: u32) -> FrameSchedule {
        let _z = gwe_profiler::zone!("sim/schedule");
        // `ticks` is the single tick counter: a tick executed outside the
        // schedule (`tick_once` by a deterministic one-tick driver, a save
        // restore) is reflected in the schedule numbering; the remainder of the
        // clock is untouched.
        if self.clock.tick() != self.ticks {
            let remainder = self.clock.remainder();
            self.clock.restore(self.ticks, remainder);
        }
        self.clock.schedule_paced(raw_dt, PausePolicy::from_paused(paused), cap)
    }

    /// Runs exactly the fixed ticks of `plan` (`plan.ticks()`) and returns how
    /// many ran. Tick `k` is the `k`-th tick of the world: one `WorldSim::tick`
    /// each, numbered `plan.first_tick ..= plan.last_tick`.
    pub fn run_schedule(&mut self, plan: &FrameSchedule) -> usize {
        self.run_schedule_with_shots(plan, None, None)
    }

    pub(crate) fn run_schedule_with_shots(
        &mut self,
        plan: &FrameSchedule,
        sounds: Option<&mut ShotFrame>,
        fx: Option<&mut dyn crate::weapon_app::WeaponFxSink>,
    ) -> usize {
        self.run_ticks(plan, None, sounds, fx).expect("no local movement")
    }

    pub(crate) fn run_ticks(
        &mut self,
        plan: &FrameSchedule,
        input: Option<crate::player_frame::WorldInput<'_>>,
        sounds: Option<&mut ShotFrame>,
        fx: Option<&mut dyn crate::weapon_app::WeaponFxSink>,
    ) -> Result<usize, String> {
        self.run_ticks_observed(plan, input, sounds, fx, |_, _, _| {})
    }

    fn run_ticks_observed(
        &mut self,
        plan: &FrameSchedule,
        mut input: Option<crate::player_frame::WorldInput<'_>>,
        mut sounds: Option<&mut ShotFrame>,
        mut fx: Option<&mut dyn crate::weapon_app::WeaponFxSink>,
        mut committed: impl FnMut(u64, &mut WorldSim, Option<&crate::player::PlayerSystem>),
    ) -> Result<usize, String> {
        if let Some(input) = &mut input {
            input.prepare(plan);
        }
        let _z = gwe_profiler::zone!("sim/run_schedule");
        gwe_profiler::plot("sim/steps_per_frame", plan.steps as f64);
        gwe_profiler::plot("sim/dropped_steps", plan.dropped_steps as f64);
        gwe_profiler::plot("sim/lost_ms", plan.lost_time() * 1000.0);
        let steps = plan.steps as usize;
        gwe_profiler::plot("sim/held", u8::from(plan.held) as f64);
        if let Some(frame) = sounds.as_deref_mut() {
            frame.begin();
        }
        for tick in plan.ticks() {
            if let Some(input) = &mut input {
                input.before(&mut self.sim, tick)?;
            }
            let listener = input.as_ref().and_then(|input| input.player.as_deref());
            self.tick_collect(sounds.as_deref_mut(), &mut fx, listener);
            if let Some(input) = &mut input {
                input.after(&mut self.sim);
                if let Some(host) = input.host.as_deref_mut() {
                    self.host_corpses.after_tick(&mut self.sim);
                    self.host_corpses.publish(host, self.sim.tick);
                }
            }
            committed(tick, &mut self.sim, input.as_ref().and_then(|i| i.player.as_deref()));
        }
        if let Some(frame) = sounds {
            frame.publish(self.world_epoch, self.sim.counters.shots);
        }
        debug_assert_eq!(
            self.ticks, plan.last_tick,
            "ticks executed ({}) must match the schedule ({})",
            self.ticks, plan.last_tick
        );
        Ok(steps)
    }

    /// Windowed loop: feeds `frame_dt` seconds into the shared fixed-step rule
    /// ([`gwe_core::fixed_clock::plan_fixed_steps`], at most
    /// [`MAX_STEPS_PER_FRAME`] steps per frame, remainder kept below one step)
    /// and runs that many fixed ticks. Returns the number of ticks executed.
    ///
    /// The backlog of a long hitch is dropped at the cap and counted in
    /// [`Self::dropped_steps`] / [`Self::dropped_time`]; `frame_dt` above
    /// [`gwe_core::fixed_clock::MAX_FRAME_DT`] is clamped the same way. A
    /// non-finite or negative delta contributes no time and runs no step.
    #[allow(dead_code)] // test / diagnostic helper (the windowed loop schedules first)
    pub fn advance(&mut self, frame_dt: f32) -> usize {
        let plan = self.schedule_frame(frame_dt, false);
        self.run_schedule(&plan)
    }

    /// Shot facts drained from the world queue so far: `(all events,
    /// ShotFired, BulletImpact)`. Counted once per drained event for every
    /// consumer, including runs without a sound device.
    pub fn shot_drain_counts(&self) -> (u64, u64, u64) {
        (
            self.shot_events_drained,
            self.shot_fired_drained,
            self.bullet_impact_drained,
        )
    }

    /// Number of simulation ticks executed so far (fixed 60 Hz steps; not the
    /// render frame count). Drives the `sim_tick` value shown to Lua/UIs.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Windowed fixed-step accumulator residual (seconds not yet simulated) —
    /// plan 44A save state accessor. Always smaller than one fixed step.
    pub fn accumulator(&self) -> f64 {
        self.clock.remainder()
    }

    /// Render interpolation factor of the windowed residual (`0 <= alpha < 1`),
    /// from the same shared rule as the player clock.
    pub fn alpha(&self) -> f32 {
        self.clock.alpha()
    }

    /// Whole fixed steps skipped by the catch-up cap since this runtime was
    /// built (cumulative diagnostic counter).
    #[allow(dead_code)] // diagnostics of the clock owner (plan 62 §4 T1)
    pub fn dropped_steps(&self) -> u64 {
        self.clock.dropped_steps()
    }

    /// Time in seconds not simulated because a frame exceeded the frame-delta
    /// limit or the catch-up cap (cumulative diagnostic counter).
    #[allow(dead_code)] // diagnostics of the clock owner (plan 62 §4 T1)
    pub fn dropped_time(&self) -> f64 {
        self.clock.lost_time()
    }

    /// Restores the tick counter and accumulator residual from a save
    /// (sanitised: non-finite / negative accumulator becomes `0`, the rest is
    /// clamped below one fixed step; alpha follows the restored residual).
    /// The dropped-time diagnostics are not reset by a restore.
    pub fn restore_clock_state(&mut self, ticks: u64, acc: f64) {
        self.host_corpses.clear(&mut self.sim.physics);
        self.world_epoch += 1;
        if let Some(phases) = &mut self.phase_windows {
            phases.reset(&self.sim);
        }
        self.samples = SampleRing::new();
        self.last_tick_ms = 0.0;
        self.ticks = ticks;
        self.clock.restore(ticks, acc);
    }

    pub(crate) fn enter_epoch(&mut self, epoch:u64){self.world_epoch=epoch;}
    pub(crate) fn world_epoch(&self) -> u64 {
        self.world_epoch
    }

    /// Wall time of the most recent [`SimRuntime::tick_once`] in ms (`0`
    /// before the first tick) — the statistics overlay's `sim tick` line.
    pub fn last_tick_ms(&self) -> f64 {
        self.last_tick_ms
    }

    /// Number of tick samples currently held (at most the ring capacity).
    #[allow(dead_code)]
    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    /// Fixed capacity of the tick sample ring (bounded memory: it never grows
    /// past this many samples, however long the run).
    #[allow(dead_code)]
    pub fn sample_capacity(&self) -> usize {
        self.samples.capacity()
    }

    /// Average tick wall time over the samples currently in the ring (ms).
    pub fn avg_ms(&self) -> f64 {
        self.samples.avg()
    }

    /// 95th percentile tick wall time (ms).
    pub fn p95_ms(&self) -> f64 {
        self.samples.percentile(0.95)
    }

    /// 99th percentile tick wall time (ms).
    pub fn p99_ms(&self) -> f64 {
        self.samples.percentile(0.99)
    }

    /// Largest tick wall time (ms) in the ring.
    pub fn max_ms(&self) -> f64 {
        self.samples.max()
    }

    /// Build/load diagnostics of the world sim (cform trimesh, spawn, nav).
    pub fn build_lines(&self) -> Vec<String> {
        let b = &self.sim.build;
        let mut out = Vec::new();
        out.push(format!(
            "sim build: level={} agents={} hz={} | cform bytes={} ({:.1} MB) verts={} faces={} | read={:.1} ms parse={:.1} ms trimesh={:.1} ms ({} tris, {} verts) body={:.1} ms spawn={:.1} ms",
            self.level,
            self.agents,
            self.hz,
            b.file_bytes,
            b.file_bytes as f64 / (1024.0 * 1024.0),
            b.verts,
            b.faces,
            b.read_ms,
            b.parse_ms,
            b.trimesh_prep_ms,
            b.tris_used,
            b.verts_used,
            b.body_ms,
            b.spawn_ms
        ));
        out.push(format!(
            "sim spawn: spawned={} walkable={} waypoints={} | nav: {} (nodes {} links {} | read {:.1} ms parse {:.1} ms grid {:.1} ms | y offset {:+.3} m)",
            b.spawned,
            b.walkable,
            b.waypoints,
            if b.nav_loaded {
                format!("level.ai bytes={}", b.nav_bytes)
            } else {
                "not loaded (straight-line goals)".to_string()
            },
            b.nav_nodes,
            b.nav_links,
            b.nav_read_ms,
            b.nav_parse_ms,
            b.nav_grid_ms,
            b.nav_y_offset
        ));
        out.push(self.budget_line.clone());
        out.push(self.sim.workload_settings());
        out
    }

    /// Runtime diagnostics of the simulation (ticks, timings, agent states).
    pub fn report_lines(&self) -> Vec<String> {
        let c = &self.sim.counters;
        let ph = self.sim.avg_phase_times();
        let w = self.sim.workload();
        let pairs = self.sim.contact_totals();
        let grounded_pct = c.grounded as f64 / c.samples.max(1) as f64 * 100.0;
        let mut lines = vec![
            format!(
                "sim: level={} | {} agents online ({} spawned) | {} ticks @ {} Hz | tick avg {:.3} ms p95 {:.3} ms p99 {:.3} ms max {:.3} ms (window {} of {} samples)",
                self.level,
                self.sim.agent_count(),
                self.agents,
                self.ticks,
                self.hz,
                self.avg_ms(),
                self.p95_ms(),
                self.p99_ms(),
                self.max_ms(),
                self.samples.len(),
                self.samples.capacity()
            ),
            format!(
                "sim agents: moving(last tick) {} | grounded {:.1}% | resnapped {} | arrivals {} reached-goal {} stuck {} | phases avg (ms/tick): sensors {:.3} planning {:.3} nav_request {:.3} nav_paths {:.3} nav_follow {:.3} moves {:.3} move_batch {:.3} world_step {:.3} commit {:.3}",
                c.moving_last,
                grounded_pct,
                c.resnapped,
                c.arrivals,
                self.sim.agent_count() - self.sim.agents_without_goal(),
                c.stuck,
                ph.sensors_ms,
                ph.planning_ms,
                ph.nav_request_ms,
                ph.nav_paths_ms,
                ph.nav_follow_ms,
                ph.moves_ms,
                ph.move_batch_ms,
                ph.world_step_ms,
                ph.commit_ms
            ),
            {
                format!("sim contacts: residual_ticks={} deep_ticks={} max_before_mm={:.2} max_after_mm={:.2} wall_rejected={} ground_rejected={} last_pairs={}",
                    pairs.residual_ticks, pairs.deep_ticks, pairs.max_pen_before * 1000.,
                    pairs.max_pen_after * 1000., pairs.wall_rejected, pairs.ground_rejected,
                    self.sim.last_contact_report().residual_pairs)
            },
            {
                let [routes, holds, contacts] = self.sim.escort_counts();
                let m = self.sim.mutant_support_metrics();
                format!("sim support: escort_routes={routes} holds={holds} contacts={contacts} threats={} candidates={} assigned={} held_fire_behind={} expired={}",
                    m.threats, m.candidates, m.assigned, m.held_fire_behind, m.expired)
            },
            {
                let [scheduled, pairs, rejected, flanks] = self.sim.zone_tactics_counts();
                format!("sim tactics: scheduled={scheduled} pairs={pairs} rejected={rejected} flanks={flanks}")
            },
            {
                let d = self.sim.avg_phase_detail();
                format!(
                    "sim tick detail (ms/tick): combat_sensors {:.3} combat_fire {:.3} shots {:.3} orders {:.3} workload {:.3} contacts {:.3} (collect {:.3} resolve {:.3} apply {:.3}) publish {:.3} residual {:.3} | tick wall {:.3}",
                    d.combat_sensors_ms,
                    d.combat_fire_ms,
                    d.shots_ms,
                    d.orders_ms,
                    d.workload_ms,
                    d.contacts_ms,
                    d.contacts_collect_ms,
                    d.contacts_resolve_ms,
                    d.contacts_apply_ms,
                    d.publish_ms,
                    d.residual_ms,
                    d.tick_ms
                )
            },
            // Read the existing counters once at report time. Keep end-of-run
            // state separate from cumulative work and all timings (MT0).
            format!(
                "sim workload: rayon={} alive={} online={} in_combat={} moved={} plan_backlog={} nav_age={} nav_queries={} los={} shots={} candidates={} corrections={} residual={} invalid={} rejected={}",
                rayon::current_num_threads(), w.agents_alive, w.agents_online, w.in_combat,
                w.moved, w.plan_backlog, w.nav_pending_age_max, c.nav_queries, c.combat_los,
                c.shots, pairs.candidates, pairs.corrections, pairs.residual_pairs,
                pairs.invalid_inputs, pairs.budget_rejected
            ),
        ];
        let shot_events = self.sim.shot_summary();
        lines.push(format!(
            "sim shot events: pending={} dropped={} | NPC flashes submitted={} skipped={} | NPC tracers={} impacts={}",
            shot_events.pending_events, shot_events.stats.events_dropped,
            self.npc_flashes_submitted, self.npc_flashes_skipped,
            self.npc_tracers_submitted, self.npc_impacts_submitted
        ));
        if let Some(phases) = &self.phase_windows {
            phases.append(&mut lines, &self.sim, self.world_epoch);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_ring_percentiles_match_nearest_rank() {
        let mut ring = SampleRing::new();
        for i in 1..=100 {
            ring.push(i as f64);
        }
        assert_eq!(ring.len(), 100);
        assert!((ring.avg() - 50.5).abs() < 1e-9);
        assert_eq!(ring.max(), 100.0);
        assert_eq!(ring.percentile(0.95), 95.0);
        assert_eq!(ring.percentile(0.99), 99.0);
        assert_eq!(ring.percentile(1.0), 100.0);
        // Nearest-rank of a tiny set: ceil(5 * 0.95) = 5 -> the max.
        let mut small = SampleRing::new();
        for v in [4.0, 1.0, 3.0, 2.0, 5.0] {
            small.push(v);
        }
        assert_eq!(small.percentile(0.95), 5.0);
        assert_eq!(small.percentile(0.99), 5.0);
        assert_eq!(small.percentile(0.5), 3.0);
    }

    #[test]
    fn sample_ring_is_empty_by_default() {
        let ring = SampleRing::new();
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.capacity(), SAMPLE_RING);
        assert_eq!(ring.avg(), 0.0);
        assert_eq!(ring.max(), 0.0);
        assert_eq!(ring.percentile(0.95), 0.0);
        assert_eq!(ring.percentile(0.99), 0.0);
    }

    #[test]
    fn sample_ring_wraps_and_keeps_bounded_memory() {
        let mut ring = SampleRing::new();
        // 10 001 samples: 2.4x the ring size; memory must stay at the fixed
        // capacity while the statistics describe only the newest window.
        let total = SAMPLE_RING + 1809;
        for i in 1..=total {
            ring.push(i as f64);
        }
        assert_eq!(ring.len(), SAMPLE_RING);
        assert_eq!(ring.capacity(), SAMPLE_RING);
        assert_eq!(ring.buf.len(), SAMPLE_RING);
        let first = (total - SAMPLE_RING + 1) as f64;
        let last = total as f64;
        let expected_avg = (first + last) / 2.0;
        assert!(
            (ring.avg() - expected_avg).abs() < 1e-6,
            "avg {} vs {}",
            ring.avg(),
            expected_avg
        );
        assert_eq!(ring.max(), last);
        // The newest value sits at `next - 1` after wrap: p100 is the max.
        assert_eq!(ring.percentile(1.0), last);
        // Standard 4096-sample nearest rank: p95 and p99 are the top values
        // of the window, not of the evicted history.
        let p95 = first + ((SAMPLE_RING as f64 * 0.95).ceil() as f64 - 1.0);
        let p99 = first + ((SAMPLE_RING as f64 * 0.99).ceil() as f64 - 1.0);
        assert!((ring.percentile(0.95) - p95).abs() < 1e-6);
        assert!((ring.percentile(0.99) - p99).abs() < 1e-6);

        // Re-pushing the same constant keeps the running sum exact enough.
        let mut flat = SampleRing::new();
        for _ in 0..(SAMPLE_RING * 3 + 7) {
            flat.push(2.5);
        }
        assert!((flat.avg() - 2.5).abs() < 1e-9);
        assert_eq!(flat.max(), 2.5);
        assert_eq!(flat.len(), SAMPLE_RING);
    }

    // ---- shared fixed-step rule (plan 53 §4 T1) ---------------------------

    // The world clock owner (plan 62 §4 T1) and the player clock (plan 53 §4
    // T1, net-session) must agree on the same frame sequence.
    use gwe_core::fixed_clock::FixedClock;
    use gwe_net_session::player_clock::{
        FixedClock as PlayerClock, FIXED_HZ, MAX_STEPS_PER_FRAME as PLAYER_MAX_STEPS,
    };

    /// The windowed world clock and the player clock must run the same number
    /// of steps and keep the same remainder / alpha for the same frames.
    #[test]
    fn window_clock_and_player_clock_agree_on_the_same_frame_sequence() {
        let frames_ms = [
            0.0f32, 8.0, 17.0, 33.0, 67.0, 100.0, 250.0, 1000.0, 5000.0, 0.0, 8.0, 17.0, 33.0,
            33.0, 8.0, 8.0, 8.0, 100.0, 4.0, 4.0, 4.0, 250.0, 16.0, 17.0, 1.0, 67.0, 8.0,
        ];
        let mut window = FixedClock::new(FIXED_HZ, MAX_STEPS_PER_FRAME as u32);
        let mut player = PlayerClock::new();
        let step = gwe_core::fixed_clock::fixed_step(FIXED_HZ);
        let mut total_steps = 0u64;
        for ms in frames_ms {
            let dt = ms / 1000.0;
            let plan = window.schedule(dt, PausePolicy::Run);
            let player_steps = player.advance(dt, false);
            assert_eq!(plan.steps, player_steps, "steps for {ms} ms");
            assert!(plan.steps <= MAX_STEPS_PER_FRAME as u32);
            assert!(player_steps <= PLAYER_MAX_STEPS);
            assert_eq!(
                window.remainder(),
                player.accumulator(),
                "remainder for {ms} ms"
            );
            assert_eq!(window.alpha(), player.alpha(), "alpha for {ms} ms");
            assert_eq!(
                window.dropped_steps(),
                player.dropped_steps(),
                "dropped steps for {ms} ms"
            );
            assert!(
                (window.lost_time() - player.dropped_time()).abs() < 1.0e-9,
                "dropped time for {ms} ms: {} vs {}",
                window.lost_time(),
                player.dropped_time()
            );
            assert!(window.tick() == total_steps + u64::from(plan.steps));
            assert!((0.0..1.0).contains(&window.alpha()));
            assert!(window.remainder() >= 0.0 && window.remainder() < step);
            total_steps += u64::from(plan.steps);
        }
        assert!(total_steps > 0);
        // The 100 ms / 250 ms / long-stop frames must have counted their loss.
        assert!(window.dropped_steps() > 0);
        assert!(window.lost_time() > 4.0);
    }

    #[test]
    fn window_clock_caps_a_long_stop_and_counts_the_loss() {
        let mut clock = FixedClock::new(60, MAX_STEPS_PER_FRAME as u32);
        let plan = clock.schedule(5.0, PausePolicy::Run);
        assert_eq!(plan.steps, MAX_STEPS_PER_FRAME as u32);
        assert_eq!(plan.dropped_steps, 11);
        assert!((plan.clipped_time - 4.75).abs() < 1.0e-12);
        assert!((clock.lost_time() - 4.933_333_333_333_333).abs() < 1.0e-9);
        assert_eq!(clock.dropped_steps(), 11);
        assert_eq!(clock.clipped_time(), 4.75);
        // The backlog is gone: the next 1/60 s frame runs exactly one step.
        let next = clock.schedule(1.0 / 60.0, PausePolicy::Run);
        assert_eq!(next.steps, 1);
        assert_eq!(next.ticks().collect::<Vec<_>>(), vec![5]);
    }

    #[test]
    fn window_clock_restore_matches_the_save_contract() {
        let mut clock = FixedClock::new(60, MAX_STEPS_PER_FRAME as u32);
        clock.restore(0, 0.005);
        assert!((clock.remainder() - 0.005).abs() < 1.0e-12);
        assert!((clock.alpha() - 0.30).abs() < 1.0e-5);
        // A zero-length frame leaves the restored residual alone.
        assert_eq!(clock.schedule(0.0, PausePolicy::Run).steps, 0);
        assert!((clock.remainder() - 0.005).abs() < 1.0e-12);
        // Non-finite / negative residuals become 0, oversized ones are clamped
        // below one step (never replayed as a burst of ticks).
        clock.restore(0, f64::NAN);
        assert_eq!(clock.remainder(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        clock.restore(0, -1.0);
        assert_eq!(clock.remainder(), 0.0);
        clock.restore(0, 0.25);
        assert!(clock.remainder() < 1.0 / 60.0);
        assert!((0.0..1.0).contains(&clock.alpha()));
        assert_eq!(clock.schedule(0.0, PausePolicy::Run).steps, 0);
        // Diagnostics survive a restore.
        clock.restore(0, 0.0);
        clock.schedule(5.0, PausePolicy::Run);
        clock.restore(0, 0.0);
        assert_eq!(clock.dropped_steps(), 11);
        assert!(clock.lost_time() > 4.0);
    }

    #[test]
    fn window_clock_regular_frames_do_not_drift() {
        let step = gwe_core::fixed_clock::fixed_step(60);
        for fps in [60u32, 120, 240] {
            let frames = 10_000u32;
            let dt = 1.0f32 / fps as f32;
            let mut clock = FixedClock::new(60, MAX_STEPS_PER_FRAME as u32);
            let mut steps = 0u64;
            for _ in 0..frames {
                let plan = clock.schedule(dt, PausePolicy::Run);
                assert!((0.0..1.0).contains(&plan.alpha), "{fps} fps: alpha {}", plan.alpha);
                assert_eq!(plan.dropped_steps, 0, "{fps} fps hit the cap");
                steps += u64::from(plan.steps);
            }
            let total = f64::from(dt) * f64::from(frames);
            let simulated = steps as f64 * step;
            assert!(
                (simulated + clock.remainder() - total).abs() <= 1.0e-9 + total * 1.0e-12,
                "{fps} fps: simulated {simulated} + remainder {} vs total {total}",
                clock.remainder()
            );
            assert!((0.0..1.0).contains(&clock.alpha()));
            assert_eq!(clock.dropped_steps(), 0);
            assert_eq!(clock.tick(), steps);
        }
    }

    /// End-to-end check of `SimRuntime::advance` against the player clock on a
    /// real level (skipped when the level assets are not present).
    #[test]
    fn sim_runtime_advance_matches_the_player_clock_on_a_real_level() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        const LEVEL: &str = "labx8";
        let cform = std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join(LEVEL)
            .join("level.cform");
        if !cform.is_file() {
            eprintln!("skip: {LEVEL} level files are not present under {ROOT}");
            return;
        }
        let mut rt = SimRuntime::new(ROOT, LEVEL, 4).expect("build sim");
        let mut player = PlayerClock::new();
        for ms in [
            0.0f32, 8.0, 17.0, 33.0, 67.0, 100.0, 250.0, 5000.0, 8.0, 17.0, 33.0,
        ] {
            let dt = ms / 1000.0;
            let before = rt.ticks();
            let ran = rt.advance(dt);
            assert_eq!(rt.ticks() - before, ran as u64, "ticks for {ms} ms");
            assert_eq!(ran as u32, player.advance(dt, false), "steps for {ms} ms");
            assert_eq!(
                rt.accumulator(),
                player.accumulator(),
                "remainder for {ms} ms"
            );
            assert_eq!(rt.alpha(), player.alpha(), "alpha for {ms} ms");
            assert_eq!(
                rt.dropped_steps(),
                player.dropped_steps(),
                "dropped steps for {ms} ms"
            );
            assert!(
                (rt.dropped_time() - player.dropped_time()).abs() < 1.0e-9,
                "dropped time for {ms} ms: {} vs {}",
                rt.dropped_time(),
                player.dropped_time()
            );
            assert!((0.0..1.0).contains(&rt.alpha()));
            assert!(rt.accumulator() < 1.0 / f64::from(FIXED_HZ));
        }
        // Save fields stay compatible: tick counter + residual round-trip.
        rt.restore_clock_state(4242, 0.005);
        assert_eq!(rt.world_epoch(), 2);
        assert_eq!(rt.samples.len(), 0);
        assert_eq!(rt.last_tick_ms(), 0.0);
        assert_eq!(rt.ticks(), 4242);
        assert!((rt.accumulator() - 0.005).abs() < 1.0e-12);
        assert!((rt.alpha() - 0.30).abs() < 1.0e-6);
        assert_eq!(rt.advance(0.0), 0);
        // A corrupt residual is sanitised instead of replaying steps.
        rt.restore_clock_state(4242, f64::NAN);
        assert_eq!(rt.accumulator(), 0.0);
        assert_eq!(rt.alpha(), 0.0);
        rt.restore_clock_state(4242, 0.25);
        assert!(rt.accumulator() < 1.0 / 60.0);
        assert_eq!(rt.advance(0.0), 0);
        // From a clean residual a 1/60 s frame runs exactly one tick.
        rt.restore_clock_state(0, 0.0);
        let before = rt.ticks();
        assert_eq!(rt.advance(1.0 / 60.0), 1);
        assert_eq!(rt.ticks() - before, 1);
    }

    // ---- Plan 62 §4 T1: one clock owner, one order for window and headless ----

    /// Minimal frame pipeline model of the windowed loop (plan 62 §4 T1):
    /// the clock owner schedules the frame, the one-shot input of the frame is
    /// bound to the first executed tick (queued while zero steps run), the
    /// continuous axis is applied once per frame and is never cleared by a
    /// zero-step frame.
    struct PipelineModel {
        clock: FixedClock,
        pending_one_shot: bool,
        continuous_frames: u32,
        one_shot_ticks: Vec<u64>,
        tick_log: Vec<u64>,
    }

    impl Default for PipelineModel {
        fn default() -> Self {
            Self {
                clock: FixedClock::new(60, MAX_STEPS_PER_FRAME as u32),
                pending_one_shot: false,
                continuous_frames: 0,
                one_shot_ticks: Vec::new(),
                tick_log: Vec::new(),
            }
        }
    }

    impl PipelineModel {
        fn frame(&mut self, raw_dt: f32, paused: bool, one_shot: bool, axis: f32) -> FrameSchedule {
            // 1) close the command batch: one-shot latched, continuous kept.
            if one_shot {
                self.pending_one_shot = true;
            }
            if axis != 0.0 && !paused {
                self.continuous_frames += 1;
            }
            // 2) the single clock owner schedules the frame.
            let plan = self.clock.schedule(raw_dt, PausePolicy::from_paused(paused));
            // 3) run exactly the scheduled ticks: the one-shot input belongs
            //    to the first tick only; catch-up ticks never repeat it.
            for (i, tick) in plan.ticks().enumerate() {
                if i == 0 && self.pending_one_shot {
                    self.one_shot_ticks.push(tick);
                    self.pending_one_shot = false;
                }
                self.tick_log.push(tick);
            }
            plan
        }
    }

    #[test]
    fn one_input_tape_runs_the_same_ticks_in_the_window_and_in_headless() {
        // Window: real frame deltas with a one-shot press on four frames.
        let tape: &[(f32, bool)] = &[
            (0.008, true),  // 8 ms: 0 steps, the press is queued for the first tick
            (0.008, false), // 16 ms: still 0 steps
            (0.008, true),  // 24 ms: 1 step (tick 1), the first press fires on it
            (0.090, true),  // 4 steps (ticks 2..=5), 1 dropped; the press fires on tick 2
            (0.011, false), // 1 step (tick 6) from the kept remainder
            (0.500, false), // 4 steps (ticks 7..=10), 11 dropped, 250 ms clipped
            (0.017, true),  // 1 step (tick 11); the press fires on tick 11
        ];
        let mut window = PipelineModel::default();
        let mut plans = Vec::new();
        for &(dt, press) in tape {
            plans.push(window.frame(dt, false, press, 1.0));
        }
        assert_eq!(
            plans.iter().map(|p| p.steps).collect::<Vec<_>>(),
            vec![0, 0, 1, 4, 1, 4, 1],
            "step counts of the tape"
        );
        assert_eq!(plans[3].dropped_steps, 1);
        assert_eq!(plans[5].dropped_steps, 11);
        assert!((plans[5].clipped_time - 0.25).abs() < 1.0e-12);
        assert_eq!(window.tick_log, (1..=11).collect::<Vec<u64>>());
        assert_eq!(
            window.one_shot_ticks,
            vec![1, 2, 11],
            "one press per frame, fired once on the frame's first executed tick"
        );
        assert_eq!(window.clock.tick(), 11);
        assert_eq!(
            window.clock.dropped_steps(),
            12,
            "1 dropped at the 90 ms frame + 11 at the 5 s hitch"
        );
        assert!((window.clock.clipped_time() - 0.25).abs() < 1.0e-12);
        assert!(
            (window.clock.lost_time() - (0.25 + 12.0 / 60.0)).abs() < 1.0e-9,
            "lost time counted: {}",
            window.clock.lost_time()
        );
        // The continuous axis was applied on every running frame, including
        // the zero-step frames of the tape (never cleared by 0 steps).
        assert_eq!(window.continuous_frames, tape.len() as u32);

        // Headless: one deterministic tick per frame, the same per-tick
        // one-shot targets [1, 2, 11].
        let mut headless = PipelineModel::default();
        for tick in 1..=11u64 {
            let press = matches!(tick, 1 | 2 | 11);
            let plan = headless.frame(1.0 / 60.0, false, press, 1.0);
            assert_eq!(plan.steps, 1, "headless runs exactly one tick per frame");
            assert_eq!(plan.last_tick, tick);
        }
        assert_eq!(headless.tick_log, window.tick_log, "same target ticks");
        assert_eq!(headless.one_shot_ticks, window.one_shot_ticks);
        assert_eq!(headless.clock.dropped_steps(), 0);
        assert_eq!(headless.clock.clipped_time(), 0.0);

        // Pause: 0 steps, the remainder and the tick number are held, the
        // one-shot input of the paused frame is not queued, and the continuous
        // axis is not applied.
        let before = (window.clock.remainder(), window.clock.tick());
        let held = window.frame(0.5, true, true, 1.0);
        assert!(held.held);
        assert_eq!(held.steps, 0);
        assert_eq!(window.clock.remainder(), before.0);
        assert_eq!(window.clock.tick(), before.1);
        assert_eq!(window.one_shot_ticks, vec![1, 2, 11]);
        assert_eq!(window.continuous_frames, tape.len() as u32);
        // Resume: the next frame continues from the held remainder.
        let resumed = window.frame(0.012, false, false, 1.0);
        assert_eq!(resumed.steps, 1);
        assert_eq!(resumed.last_tick, 12);
    }
}
