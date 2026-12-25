//! Statistics overlay sampling (plan 40 §4): turns the live renderer /
//! simulation / culling / OS numbers into one `gwe_ui::FrameSample` per frame
//! (plain `Copy` data, no allocation on the hot path) and keeps the shared
//! summary the console `stats` command prints.
//!
//! Sources:
//! * `FrameReport` — frame index, CPU ms (encode / submit portions), GPU
//!   total, draw calls, UI draw calls, views;
//! * `Renderer::last_gpu_passes` — per-pass GPU durations of the last
//!   harvested timestamped frame (`--profile metrics|all`, GPU timestamp
//!   capable adapters);
//! * `Renderer::tracked_memory_mb` (textures / geometry MB) and
//!   `Device::allocator_report` (GPU allocator bytes / blocks; budget `None`
//!   on wgpu 31, the `VRAM` line then shows the used size alone);
//! * the simulation (`SimRuntime`): tick ms, ticks per second and the
//!   sim-seconds / wall-second ratio over the last one-second window, plus the
//!   agent count;
//! * the culler (visible / total visuals, batches), the details system
//!   (instance count) and the rendered NPC count;
//! * [`crate::os_stats::OsStats`]: process RSS / private / peak MB, process
//!   CPU % (percent of one core, can exceed 100 on several busy threads) and
//!   the OS thread count (re-read at most 4 times a second).

use std::cell::Cell;
use std::rc::Rc;

use gwe_render::{FrameReport, Renderer};
use gwe_ui::FrameSample;

use crate::os_stats::OsStats;

/// Simulation numbers of one frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct SimSnapshot {
    /// Total simulation ticks executed so far (`SimRuntime::ticks`).
    pub ticks: u64,
    /// Wall time of the latest tick in ms (`SimRuntime::last_tick_ms`).
    pub last_tick_ms: f32,
    /// Fixed simulation step in seconds (`1 / hz`).
    pub dt: f32,
    /// Simulated agents (`WorldSim::agent_count`).
    pub agents: u32,
}

/// Scene numbers of one frame (culler / details / rendered NPCs).
#[derive(Clone, Copy, Debug, Default)]
pub struct SceneSnapshot {
    /// Skinned NPCs rendered this frame (`SimNpcView::rendered_last` / ring).
    pub npcs_rendered: u32,
    /// Visuals visible after culling (`CullContext::last_frame_stats`).
    pub visible_visuals: u32,
    /// Visuals in the level bounds table.
    pub total_visuals: u32,
    /// Material batches visible after culling.
    pub batches: u32,
    /// Detail instances uploaded this frame (`DetailsSystem::frame_instances`).
    pub details_instances: u32,
}

/// Last statistics summary shared with the console (`stats` command).
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSummary {
    /// Last `FrameSample` fed to the overlay.
    pub sample: FrameSample,
    /// Instantaneous FPS (`1000 / frame_ms`, `0` when unknown).
    pub fps: f32,
}

/// Shared handle of [`StatsSummary`] (the frame loop writes, the console
/// host reads).
pub type SharedStatsSummary = Rc<Cell<StatsSummary>>;

/// Creates the shared summary cell.
pub fn shared_summary() -> SharedStatsSummary {
    Rc::new(Cell::new(StatsSummary::default()))
}

/// Per-frame statistics sampler (OS throttle + one-second simulation window).
#[derive(Clone, Debug, Default)]
pub struct StatsSampler {
    os: OsStats,
    window_start: Option<f64>,
    window_ticks: u64,
    window_dt: f32,
    sim_ticks_per_s: f32,
    sim_ratio: f32,
}

impl StatsSampler {
    /// Fresh sampler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Samples one frame: `now_secs` is a monotonic clock in seconds,
    /// `frame_ms` the wall time between the previous and this frame, `report`
    /// the renderer's [`FrameReport`] of this frame. Fills `summary` too.
    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &mut self,
        now_secs: f64,
        frame_ms: f32,
        report: &FrameReport,
        renderer: &Renderer,
        sim: Option<SimSnapshot>,
        scene: SceneSnapshot,
        summary: &SharedStatsSummary,
    ) -> FrameSample {
        let mut sample = FrameSample {
            frame_index: report.frame_index,
            frame_ms: frame_ms.max(0.0),
            cpu_ms: report.cpu_ms as f32,
            encode_ms: report.encode_cpu_ms as f32,
            submit_ms: report.submit_ms as f32,
            gpu_ms: report.gpu_frame_ms as f32,
            draw_calls: report.draw_calls,
            ui_draw_calls: report.ui_draw_calls,
            views: report.views.len() as u32,
            npcs_rendered: scene.npcs_rendered,
            visible_visuals: scene.visible_visuals,
            total_visuals: scene.total_visuals,
            batches: scene.batches,
            details_instances: scene.details_instances,
            ..FrameSample::default()
        };
        // GPU pass table of the last harvested timestamped frame.
        for (name, ms) in renderer.last_gpu_passes() {
            if name.is_empty() || !ms.is_finite() || *ms <= 0.0 {
                continue;
            }
            sample.push_pass(name, *ms);
        }
        // GPU memory: allocator usage (when the backend reports it) + the
        // renderer's tracked texture / geometry payload.
        if let Some(mem) = renderer.allocator_report() {
            const MB: f32 = 1024.0 * 1024.0;
            sample.gpu_alloc_mb = mem.allocated_bytes as f32 / MB;
            sample.gpu_alloc_blocks = mem.allocation_count;
            sample.gpu_budget_mb = mem.budget_bytes.map(|b| b as f32 / MB).unwrap_or(0.0);
        }
        let (textures_mb, geometry_mb) = renderer.tracked_memory_mb();
        sample.textures_mb = textures_mb;
        sample.geometry_mb = geometry_mb;
        // OS process counters (throttled inside).
        let os = self.os.sample(now_secs);
        sample.process_rss_mb = os.rss_mb;
        sample.process_private_mb = os.private_mb;
        sample.process_peak_mb = os.peak_mb;
        sample.process_cpu_pct = os.cpu_pct;
        sample.threads = os.threads;
        // Simulation: tick ms from the latest tick, tick rate and sim/real
        // ratio over a one-second window.
        if let Some(sim) = sim {
            sample.sim_tick_ms = sim.last_tick_ms.max(0.0);
            sample.sim_agents = sim.agents;
            match self.window_start {
                None => {
                    self.window_start = Some(now_secs);
                    self.window_ticks = sim.ticks;
                    self.window_dt = sim.dt;
                }
                Some(start) if now_secs >= start + 1.0 => {
                    let wall = now_secs - start;
                    let ticks = sim.ticks.saturating_sub(self.window_ticks);
                    self.sim_ticks_per_s = (ticks as f64 / wall) as f32;
                    let sim_secs = ticks as f64 * sim.dt.max(0.0) as f64;
                    self.sim_ratio = (sim_secs / wall) as f32;
                    self.window_start = Some(now_secs);
                    self.window_ticks = sim.ticks;
                    self.window_dt = sim.dt;
                }
                Some(_) => {}
            }
            sample.sim_ticks_per_s = self.sim_ticks_per_s;
            sample.sim_ratio = self.sim_ratio;
        } else {
            self.window_start = None;
            self.sim_ticks_per_s = 0.0;
            self.sim_ratio = 0.0;
        }
        let fps = if sample.frame_ms > 0.0 {
            1000.0 / sample.frame_ms
        } else {
            0.0
        };
        summary.set(StatsSummary { sample, fps });
        sample
    }
}

/// Text lines of the console `stats` command for `summary` and the current
/// overlay mode name.
pub fn report_lines(summary: &StatsSummary, mode: &str) -> Vec<String> {
    let s = &summary.sample;
    let mut out = Vec::new();
    out.push(format!(
        "stats: overlay mode {mode} | FPS {:.1} | frame {:.2} ms (#{})",
        summary.fps, s.frame_ms, s.frame_index
    ));
    out.push(format!(
        "  cpu {:.2} ms (encode {:.2}, submit {:.2}) | gpu {:.2} ms | draws {} (ui {}) | views {}",
        s.cpu_ms, s.encode_ms, s.submit_ms, s.gpu_ms, s.draw_calls, s.ui_draw_calls, s.views
    ));
    let passes: Vec<String> = s
        .passes_iter()
        .map(|(name, ms)| format!("{name} {ms:.2}"))
        .collect();
    if !passes.is_empty() {
        out.push(format!("  gpu passes: {}", passes.join(", ")));
    }
    out.push(format!(
        "  sim: tick {:.2} ms, {:.0} Hz, {} agents, sim/real {:.2}",
        s.sim_tick_ms, s.sim_ticks_per_s, s.sim_agents, s.sim_ratio
    ));
    out.push(format!(
        "  scene: vis {}/{} | batches {} | npcs {} | details {}",
        s.visible_visuals, s.total_visuals, s.batches, s.npcs_rendered, s.details_instances
    ));
    out.push(format!(
        "  process: rss {:.0} MB (priv {:.0}, peak {:.0}) | cpu {:.0}% | {} thr",
        s.process_rss_mb, s.process_private_mb, s.process_peak_mb, s.process_cpu_pct, s.threads
    ));
    if s.gpu_alloc_mb > 0.0 {
        out.push(format!(
            "  vram: alloc {:.0} MB / {} blocks | budget {:.0} MB | tex {:.0} MB | geom {:.0} MB",
            s.gpu_alloc_mb, s.gpu_alloc_blocks, s.gpu_budget_mb, s.textures_mb, s.geometry_mb
        ));
    }
    out
}
