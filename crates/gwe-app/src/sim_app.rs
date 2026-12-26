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
    interpolation_alpha, plan_fixed_steps, sanitize_remainder, StepPlan,
    DEFAULT_MAX_STEPS_PER_FRAME,
};
use gwe_headless::sim::{SimConfig, WorldSim};

/// Maximum fixed steps run inside one windowed frame (spike guard against
/// runaway catch-up after a long hitch).
pub const MAX_STEPS_PER_FRAME: usize = DEFAULT_MAX_STEPS_PER_FRAME as usize;

/// Maximum number of tick wall times kept in the ring: fixed, so the runtime
/// memory does not grow with the number of ticks (4096 samples = 32 KiB).
const SAMPLE_RING: usize = 4096;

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

/// Windowed fixed-step state of one runtime, advanced by the shared rule
/// [`gwe_core::fixed_clock::plan_fixed_steps`]. Keeps the fractional remainder
/// below one fixed step and counts the time dropped at the catch-up cap and at
/// the frame-delta limit (plan 53 §4 T1).
#[derive(Clone, Debug, Default)]
struct WindowClock {
    /// Residual time not yet simulated (`0 <= acc < 1 / hz`).
    acc: f64,
    /// Render interpolation factor of the residual (`0 <= alpha < 1`).
    alpha: f32,
    /// Cumulative whole steps skipped by the cap (diagnostic).
    dropped_steps: u64,
    /// Cumulative time dropped by the cap and the frame limit (diagnostic).
    dropped_time: f64,
}

impl WindowClock {
    fn new() -> Self {
        Self::default()
    }

    /// Schedules one windowed frame at `hz` (never paused from this driver: the
    /// window skips `SimRuntime::advance` entirely while paused).
    fn advance(&mut self, hz: u32, frame_dt: f32, max_steps: u32) -> StepPlan {
        let plan = plan_fixed_steps(self.acc, frame_dt, false, hz, max_steps);
        self.acc = plan.remainder;
        self.alpha = plan.alpha;
        self.dropped_steps += u64::from(plan.dropped_steps);
        self.dropped_time += plan.dropped_time();
        plan
    }

    /// Restores the residual from a save: non-finite or negative becomes `0`,
    /// the rest is clamped below one step; alpha follows the residual.
    fn restore(&mut self, hz: u32, acc: f64) {
        self.acc = sanitize_remainder(acc, hz);
        self.alpha = interpolation_alpha(self.acc, hz);
    }

    fn accumulator(&self) -> f64 {
        self.acc
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn dropped_steps(&self) -> u64 {
        self.dropped_steps
    }

    fn dropped_time(&self) -> f64 {
        self.dropped_time
    }
}

/// Simulation runtime: the world sim, its fixed step and tick-time samples.
pub struct SimRuntime {
    pub sim: WorldSim,
    pub level: String,
    pub agents: usize,
    pub hz: u32,
    /// Fixed tick step (seconds).
    pub dt: f32,
    /// Tick wall times in milliseconds: bounded ring of the last
    /// [`SAMPLE_RING`] ticks with a running average.
    samples: SampleRing,
    /// Windowed fixed-step clock (shared rule; residual below one step).
    clock: WindowClock,
    ticks: u64,
    /// Wall time of the most recent [`SimRuntime::tick_once`] in ms.
    last_tick_ms: f64,
}
impl SimRuntime {
    /// Builds the world sim for `level` (`level.cform` trimesh, `level.ai` nav
    /// graph, `agents` NPCs) with the default 60 Hz fixed step.
    pub fn new(root: &str, level: &str, agents: usize) -> Result<Self, String> {
        Self::new_with_combat(root, level, agents, false)
    }

    /// Like [`Self::new`], with real combat (`--combat`) optionally enabled so
    /// the simulation fires and counts shots (`WorldSim::counters.shots`).
    pub fn new_with_combat(
        root: &str,
        level: &str,
        agents: usize,
        combat: bool,
    ) -> Result<Self, String> {
        let _z = gwe_profiler::zone!("sim/build");
        let cfg = SimConfig {
            root: root.to_owned(),
            level: level.to_owned(),
            agents,
            hz: 60,
            combat,
            // Plan 44A: deterministic stepping — the per-tick plan/nav counts
            // (`plan_budget` / `nav_budget`, default 32) still bound the work,
            // but wall-clock time budgets would make the tick outcome depend
            // on machine load and break save/load continuation determinism.
            plan_budget_us: 0,
            nav_budget_us: 0,
            ..SimConfig::default()
        };
        let sim = WorldSim::new(&cfg).map_err(|e| format!("world sim: {e}"))?;
        Ok(Self {
            sim,
            level: level.to_owned(),
            agents,
            hz: cfg.hz,
            dt: 1.0 / cfg.hz as f32,
            samples: SampleRing::new(),
            clock: WindowClock::new(),
            ticks: 0,
            last_tick_ms: 0.0,
        })
    }

    /// Runs exactly one fixed tick and records its wall time (ms).
    pub fn tick_once(&mut self) -> f64 {
        let t = Instant::now();
        self.sim.tick();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        self.samples.push(ms);
        self.ticks += 1;
        self.last_tick_ms = ms;
        ms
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
    pub fn advance(&mut self, frame_dt: f32) -> usize {
        let plan = self
            .clock
            .advance(self.hz, frame_dt, MAX_STEPS_PER_FRAME as u32);
        let steps = plan.steps as usize;
        for _ in 0..steps {
            self.tick_once();
        }
        steps
    }

    /// Number of simulation ticks executed so far (fixed 60 Hz steps; not the
    /// render frame count). Drives the `sim_tick` value shown to Lua/UIs.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Windowed fixed-step accumulator residual (seconds not yet simulated) —
    /// plan 44A save state accessor. Always smaller than one fixed step.
    pub fn accumulator(&self) -> f64 {
        self.clock.accumulator()
    }

    /// Render interpolation factor of the windowed residual (`0 <= alpha < 1`),
    /// from the same shared rule as the player clock.
    pub fn alpha(&self) -> f32 {
        self.clock.alpha()
    }

    /// Whole fixed steps skipped by the catch-up cap since this runtime was
    /// built (cumulative diagnostic counter).
    pub fn dropped_steps(&self) -> u64 {
        self.clock.dropped_steps()
    }

    /// Time in seconds not simulated because a frame exceeded the frame-delta
    /// limit or the catch-up cap (cumulative diagnostic counter).
    pub fn dropped_time(&self) -> f64 {
        self.clock.dropped_time()
    }

    /// Restores the tick counter and accumulator residual from a save
    /// (sanitised: non-finite / negative accumulator becomes `0`, the rest is
    /// clamped below one fixed step; alpha follows the restored residual).
    /// The dropped-time diagnostics are not reset by a restore.
    pub fn restore_clock_state(&mut self, ticks: u64, acc: f64) {
        self.ticks = ticks;
        self.clock.restore(self.hz, acc);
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
        out
    }

    /// Runtime diagnostics of the simulation (ticks, timings, agent states).
    pub fn report_lines(&self) -> Vec<String> {
        let c = &self.sim.counters;
        let ph = self.sim.avg_phase_times();
        let grounded_pct = c.grounded as f64 / c.samples.max(1) as f64 * 100.0;
        vec![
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
        ]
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

    use gwe_net_session::player_clock::{
        FixedClock, FIXED_HZ, MAX_STEPS_PER_FRAME as PLAYER_MAX_STEPS,
    };

    /// The windowed world clock and the player clock must run the same number
    /// of steps and keep the same remainder / alpha for the same frames.
    #[test]
    fn window_clock_and_player_clock_agree_on_the_same_frame_sequence() {
        let frames_ms = [
            0.0f32, 8.0, 17.0, 33.0, 67.0, 100.0, 250.0, 1000.0, 5000.0, 0.0, 8.0, 17.0, 33.0,
            33.0, 8.0, 8.0, 8.0, 100.0, 4.0, 4.0, 4.0, 250.0, 16.0, 17.0, 1.0, 67.0, 8.0,
        ];
        let mut window = WindowClock::new();
        let mut player = FixedClock::new();
        let step = gwe_core::fixed_clock::fixed_step(FIXED_HZ);
        let mut total_steps = 0u64;
        for ms in frames_ms {
            let dt = ms / 1000.0;
            let plan = window.advance(FIXED_HZ, dt, MAX_STEPS_PER_FRAME as u32);
            let player_steps = player.advance(dt, false);
            assert_eq!(plan.steps, player_steps, "steps for {ms} ms");
            assert!(plan.steps <= MAX_STEPS_PER_FRAME as u32);
            assert!(player_steps <= PLAYER_MAX_STEPS);
            assert_eq!(
                window.accumulator(),
                player.accumulator(),
                "remainder for {ms} ms"
            );
            assert_eq!(window.alpha(), player.alpha(), "alpha for {ms} ms");
            assert_eq!(
                window.dropped_steps(),
                player.dropped_steps(),
                "dropped steps for {ms} ms"
            );
            assert_eq!(
                window.dropped_time(),
                player.dropped_time(),
                "dropped time for {ms} ms"
            );
            assert_eq!(window.alpha(), plan.alpha);
            assert!((0.0..1.0).contains(&window.alpha()));
            assert!(window.accumulator() >= 0.0 && window.accumulator() < step);
            total_steps += u64::from(plan.steps);
        }
        assert!(total_steps > 0);
        // The 100 ms / 250 ms / long-stop frames must have counted their loss.
        assert!(window.dropped_steps() > 0);
        assert!(window.dropped_time() > 4.0);
    }

    #[test]
    fn window_clock_caps_a_long_stop_and_counts_the_loss() {
        let mut clock = WindowClock::new();
        let plan = clock.advance(60, 5.0, MAX_STEPS_PER_FRAME as u32);
        assert_eq!(plan.steps, MAX_STEPS_PER_FRAME as u32);
        assert_eq!(plan.dropped_steps, 11);
        assert!((plan.over_limit_time - 4.75).abs() < 1.0e-12);
        assert!((clock.dropped_time() - 4.933_333_333_333_333).abs() < 1.0e-9);
        assert_eq!(clock.dropped_steps(), 11);
        // The backlog is gone: the next 1/60 s frame runs exactly one step.
        assert_eq!(clock.advance(60, 1.0 / 60.0, MAX_STEPS_PER_FRAME as u32).steps, 1);
    }

    #[test]
    fn window_clock_restore_matches_the_save_contract() {
        let mut clock = WindowClock::new();
        clock.restore(60, 0.005);
        assert!((clock.accumulator() - 0.005).abs() < 1.0e-12);
        assert!((clock.alpha() - 0.30).abs() < 1.0e-5);
        // A zero-length frame leaves the restored residual alone.
        assert_eq!(clock.advance(60, 0.0, 4).steps, 0);
        assert!((clock.accumulator() - 0.005).abs() < 1.0e-12);
        // Non-finite / negative residuals become 0, oversized ones are clamped
        // below one step (never replayed as a burst of ticks).
        clock.restore(60, f64::NAN);
        assert_eq!(clock.accumulator(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        clock.restore(60, -1.0);
        assert_eq!(clock.accumulator(), 0.0);
        clock.restore(60, 0.25);
        assert!(clock.accumulator() < 1.0 / 60.0);
        assert!((0.0..1.0).contains(&clock.alpha()));
        assert_eq!(clock.advance(60, 0.0, 4).steps, 0);
        // Diagnostics survive a restore.
        clock.restore(60, 0.0);
        clock.advance(60, 5.0, 4);
        clock.restore(60, 0.0);
        assert_eq!(clock.dropped_steps(), 11);
        assert!(clock.dropped_time() > 4.0);
    }

    #[test]
    fn window_clock_regular_frames_do_not_drift() {
        let step = gwe_core::fixed_clock::fixed_step(60);
        for fps in [60u32, 120, 240] {
            let frames = 10_000u32;
            let dt = 1.0f32 / fps as f32;
            let mut clock = WindowClock::new();
            let mut steps = 0u64;
            for _ in 0..frames {
                let plan = clock.advance(60, dt, MAX_STEPS_PER_FRAME as u32);
                assert!((0.0..1.0).contains(&plan.alpha), "{fps} fps: alpha {}", plan.alpha);
                assert_eq!(plan.dropped_steps, 0, "{fps} fps hit the cap");
                steps += u64::from(plan.steps);
            }
            let total = f64::from(dt) * f64::from(frames);
            let simulated = steps as f64 * step;
            assert!(
                (simulated + clock.accumulator() - total).abs() <= 1.0e-9 + total * 1.0e-12,
                "{fps} fps: simulated {simulated} + remainder {} vs total {total}",
                clock.accumulator()
            );
            assert!((0.0..1.0).contains(&clock.alpha()));
            assert_eq!(clock.dropped_steps(), 0);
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
        let mut player = FixedClock::new();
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
            assert_eq!(
                rt.dropped_time(),
                player.dropped_time(),
                "dropped time for {ms} ms"
            );
            assert!((0.0..1.0).contains(&rt.alpha()));
            assert!(rt.accumulator() < 1.0 / f64::from(FIXED_HZ));
        }
        // Save fields stay compatible: tick counter + residual round-trip.
        rt.restore_clock_state(4242, 0.005);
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
}
