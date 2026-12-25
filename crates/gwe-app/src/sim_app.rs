//! World simulation embedded in the app: owns a `gwe_headless::sim::WorldSim`
//! built for the loaded level and ticks it.
//!
//! * headless mode runs exactly one fixed tick per rendered frame (deterministic);
//! * windowed mode integrates real frame time with an accumulator and runs fixed
//!   60 Hz steps (at most [`MAX_STEPS_PER_FRAME`] per frame).
//!
//! Tick wall times are sampled for the avg/p95/max report lines.

use std::time::Instant;

use gwe_headless::sim::{SimConfig, WorldSim};

/// Maximum fixed steps run inside one windowed frame (spike guard against
/// runaway catch-up after a long hitch).
pub const MAX_STEPS_PER_FRAME: usize = 4;

/// Simulation runtime: the world sim, its fixed step and tick-time samples.
pub struct SimRuntime {
    pub sim: WorldSim,
    pub level: String,
    pub agents: usize,
    pub hz: u32,
    /// Fixed tick step (seconds).
    pub dt: f32,
    /// Tick wall times in milliseconds (one per tick since construction).
    samples_ms: Vec<f64>,
    /// Windowed accumulator (seconds not yet simulated).
    acc: f64,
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
            ..SimConfig::default()
        };
        let sim = WorldSim::new(&cfg).map_err(|e| format!("world sim: {e}"))?;
        Ok(Self {
            sim,
            level: level.to_owned(),
            agents,
            hz: cfg.hz,
            dt: 1.0 / cfg.hz as f32,
            samples_ms: Vec::with_capacity(1024),
            acc: 0.0,
            ticks: 0,
            last_tick_ms: 0.0,
        })
    }

    /// Runs exactly one fixed tick and records its wall time (ms).
    pub fn tick_once(&mut self) -> f64 {
        let t = Instant::now();
        self.sim.tick();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        self.samples_ms.push(ms);
        self.ticks += 1;
        self.last_tick_ms = ms;
        ms
    }

    /// Windowed loop: adds `frame_dt` seconds to the accumulator and runs fixed
    /// steps while it covers the step (`MAX_STEPS_PER_FRAME` cap). Returns the
    /// number of ticks executed.
    pub fn advance(&mut self, frame_dt: f32) -> usize {
        let step = 1.0 / self.hz as f64;
        let dt = if frame_dt.is_finite() {
            (frame_dt as f64).clamp(0.0, 0.25)
        } else {
            0.0
        };
        self.acc += dt;
        let mut ran = 0usize;
        while self.acc >= step && ran < MAX_STEPS_PER_FRAME {
            self.tick_once();
            self.acc -= step;
            ran += 1;
        }
        if ran == MAX_STEPS_PER_FRAME {
            // Drop the backlog instead of spiralling after a long stall.
            self.acc = self.acc.min(step);
        }
        ran
    }

    /// Average tick wall time (ms).
    /// Number of simulation ticks executed so far (fixed 60 Hz steps; not the
    /// render frame count). Drives the `sim_tick` value shown to Lua/UIs.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }


    /// Wall time of the most recent [`SimRuntime::tick_once`] in ms (`0`
    /// before the first tick) — the statistics overlay's `sim tick` line.
    pub fn last_tick_ms(&self) -> f64 {
        self.last_tick_ms
    }
    pub fn avg_ms(&self) -> f64 {
        if self.samples_ms.is_empty() {
            0.0
        } else {
            self.samples_ms.iter().sum::<f64>() / self.samples_ms.len() as f64
        }
    }

    /// 95th percentile tick wall time (ms).
    pub fn p95_ms(&self) -> f64 {
        if self.samples_ms.is_empty() {
            return 0.0;
        }
        let mut sorted = self.samples_ms.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = ((sorted.len() as f64) * 0.95).ceil() as usize;
        sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
    }

    /// Largest tick wall time (ms).
    pub fn max_ms(&self) -> f64 {
        self.samples_ms.iter().copied().fold(0.0f64, f64::max)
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
                "sim: level={} | {} agents online ({} spawned) | {} ticks @ {} Hz | tick avg {:.3} ms p95 {:.3} ms max {:.3} ms",
                self.level,
                self.sim.agent_count(),
                self.agents,
                self.ticks,
                self.hz,
                self.avg_ms(),
                self.p95_ms(),
                self.max_ms()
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
