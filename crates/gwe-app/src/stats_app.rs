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
//!   `Device::allocator_report` (GPU allocator bytes / allocations / blocks;
//!   budget `None` on wgpu 31 — the full walk is throttled by monotonic
//!   clocks in [`StatsSampler::sample_gpu_report`], plan 63 M1);
//! * the simulation (`SimRuntime`): tick ms, ticks per second and the
//!   sim-seconds / wall-second ratio over the last one-second window, plus the
//!   agent count;
//! * the culler (visible / total visuals, batches), the details system
//!   (instance count) and the rendered NPC count;
//! * [`crate::os_stats::OsStats`]: process RSS / private / peak MB, process
//!   CPU % (percent of one core, can exceed 100 on several busy threads) and
//!   the OS thread count (re-read at most 4 times a second).
//!
//! Plan 63 M2: [`memory_report_lines`] prints one memory report with the
//! explicit source and unit of every value (OS / Rust / GPU / application
//! layer); unavailable values are printed as `unavailable`, never as zero,
//! and peaks sampled at different moments are never summed.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use gwe_render::{FrameReport, Renderer};
use gwe_rhi::MemoryReport;
use gwe_ui::FrameSample;

use crate::os_stats::{OsStats, ProcessStats};

/// Minimum interval between two full GPU allocator walks while a detailed
/// report consumer (F3 Detailed/Full overlay, open console) is active.
pub const GPU_REPORT_INTERVAL_SECS: f64 = 1.0;
// Full diagnostics are expensive when simulation catches up at 5-15 FPS.
// Pace automatic walks by presented frames too. Avoid stale data when the
// window resumes after a long pause. Explicit requests still bypass both.
const GPU_REPORT_MIN_FRAMES: u32 = 30;
const GPU_REPORT_MAX_AGE_SECS: f64 = 5.0;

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

/// Cached GPU allocator snapshot plus the counters of the throttling itself
/// (plan 63 M1).
///
/// The full Vulkan/wgpu allocator walk (`Renderer::allocator_report` →
/// `Device::allocator_report` → `generate_allocator_report`) locks the
/// allocator and visits every block/allocation: it is requested at most once
/// per [`GPU_REPORT_INTERVAL_SECS`] while a detailed consumer is active (or
/// on an explicit [`StatsSampler::request_gpu_report`]). Between walks the
/// cached numbers are returned with their age.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuReportSnapshot {
    /// `true` when the backend returned a memory report at least once.
    pub available: bool,
    /// `true` when the last full walk returned `None` (backend has no report).
    pub unsupported: bool,
    /// Monotonic clock (`now_secs`) of the last full walk (`0` = never).
    pub sampled_secs: f64,
    /// Sum of the bytes used by all live allocations.
    pub allocated_bytes: u64,
    /// Number of live allocations (`MemoryReport::allocation_count`).
    pub allocation_count: u32,
    /// Number of reserved memory blocks (`MemoryReport::block_count`),
    /// distinct from [`GpuReportSnapshot::allocation_count`].
    pub block_count: u32,
    /// Sum of reserved backing blocks, if supported by the backend.
    pub reserved_bytes: Option<u64>,
    /// Driver / OS memory budget (`None` = unavailable, never reported as 0).
    pub budget_bytes: Option<u64>,
    /// Number of full `allocator_report()` walks performed.
    pub full_walks: u64,
    /// Number of frames served from the cached snapshot.
    pub cached_frames: u64,
    /// Age of the cached snapshot at the last sample in seconds.
    pub age_secs: Option<f32>,
}

/// Application-layer memory snapshot (plan 63 M2): only what the current
/// crates expose; every field is optional and `None` prints `unavailable`
/// rather than zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AppMemorySnapshot {
    /// `true` when a UI host (`LuaUiApp` / `UiScreen`) was attached.
    pub ui_present: bool,
    /// Unique interned text strings held by the `TextShaper`.
    pub ui_text_interned: Option<u32>,
    /// Bytes of the interned text strings.
    pub ui_text_bytes: Option<u64>,
    /// Shaped-text entries kept by the bounded shaper cache.
    pub ui_shaped_entries: Option<u32>,
    /// Total glyphs inside the cached shaped entries.
    pub ui_shaped_glyphs: Option<u64>,
    /// Shape cache entries (`ShapeKey -> shaped id`).
    pub ui_shape_cache: Option<u32>,
    /// Glyph placement cache entries.
    pub ui_glyph_cache: Option<u32>,
    /// Evicted shaped / interned entries since creation (plan 63 U1).
    pub ui_cache_evictions: Option<u64>,
    /// Allocated glyph atlas pages.
    pub ui_atlas_pages: Option<u32>,
    /// RGBA8 bytes of the glyph atlas pages.
    pub ui_atlas_bytes: Option<u64>,
    /// Resolved screen textures.
    pub ui_textures: Option<u32>,
    /// RGBA8 bytes of the resolved screen textures.
    pub ui_texture_bytes: Option<u64>,
    /// Lua VM snapshots / shared actor snapshots: not exposed yet.
    pub lua_snapshots: Option<u64>,
    /// Save slots: not exposed to the statistics layer yet.
    pub save_slots: Option<u64>,
    /// Service queues / working buffers: not exposed yet.
    pub service_queues_bytes: Option<u64>,
}

/// Last statistics summary shared with the console (`stats` command).
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSummary {
    /// Last `FrameSample` fed to the overlay.
    pub sample: FrameSample,
    /// Instantaneous FPS (`1000 / frame_ms`, `0` when unknown).
    pub fps: f32,
    /// Last GPU allocator snapshot (plan 63 M1).
    pub gpu: GpuReportSnapshot,
    /// Last OS process sample with its source / timestamp (plan 63 M2).
    pub process: ProcessStats,
    /// Last application-layer snapshot (plan 63 M2).
    pub app: AppMemorySnapshot,
    /// Monotonic clock (`now_secs`) of the last sample.
    pub now_secs: f64,
}

/// Shared handle of [`StatsSummary`] (the frame loop writes, the console
/// host reads).
pub type SharedStatsSummary = Rc<Cell<StatsSummary>>;

/// Creates the shared summary cell.
pub fn shared_summary() -> SharedStatsSummary {
    Rc::new(Cell::new(StatsSummary::default()))
}

/// Per-frame statistics sampler (OS throttle + one-second simulation window +
/// throttled GPU allocator walk).
#[derive(Debug, Default)]
pub struct StatsSampler {
    os: OsStats,
    /// Successful presents only, keyed by attempt, including periodic spikes.
    timings: VecDeque<(u64, f64)>,
    unfocused: bool,
    ui_memory: Option<(f64, AppMemorySnapshot)>,
    window_start: Option<f64>,
    window_ticks: u64,
    window_dt: f32,
    sim_ticks_per_s: f32,
    sim_ratio: f32,
    gpu: GpuReportSnapshot,
    gpu_force: bool,
    gpu_frames_since_walk: u32,
}

impl StatsSampler {
    const TIMING_CAPACITY: usize = 4096;

    /// Windowed MT1 probe. Called after the statistics zone, before
    /// frame_mark / flush, only when collecting metrics.
    pub fn record_statistics_ms(&mut self, attempt: u64, ms: f64) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if self.timings.is_empty() {
            self.timings.reserve(Self::TIMING_CAPACITY);
        }
        if self.timings.len() == Self::TIMING_CAPACITY {
            self.timings.pop_front();
        }
        self.timings.push_back((attempt, ms));
    }

    /// Sort only on exit. Exact nearest ranks over the last bounded window.
    pub fn statistics_line(&self) -> Option<String> {
        let first = self.timings.front()?.0;
        let last = self.timings.back()?.0;
        let mut rows: Vec<_> = self.timings.iter().copied().collect();
        rows.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
        let n = rows.len();
        let rank = |p: usize| rows[(n * p).div_ceil(100) - 1].1;
        let (worst, max) = rows[n - 1];
        Some(format!(
            "frame/statistics: {n} samples attempts {first}..{last} | ms p50 {:.4} p95 {:.4} p99 {:.4} max {max:.4} (attempt {worst})",
            rank(50), rank(95), rank(99)
        ))
    }

    /// Fresh sampler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests one fresh full allocator report on the next sample (explicit
    /// F3 / console request; bypasses the one-second interval once).
    pub fn request_gpu_report(&mut self) {
        self.gpu_force = true;
    }

    /// Keep the cheap frame counters running but stop scheduling expensive
    /// background queries while the application is unfocused.
    pub fn set_focused(&mut self, focused: bool) {
        self.unfocused = !focused;
    }

    /// Walk the UI caches only when consumed, at the OS counter cadence.
    pub fn sample_ui_memory(
        &mut self,
        now: f64,
        wanted: bool,
        fetch: impl FnOnce() -> AppMemorySnapshot,
    ) -> AppMemorySnapshot {
        if self.unfocused {
            return self.ui_memory.map(|(_, value)| value).unwrap_or_default();
        }
        if !wanted {
            self.ui_memory = None;
            return AppMemorySnapshot::default();
        }
        if let Some((at, cached)) = self.ui_memory {
            if now >= at && now - at < crate::os_stats::SAMPLE_INTERVAL_SECS {
                return cached;
            }
        }
        let _zone = gwe_profiler::zone!("stats/ui_memory");
        let value = fetch();
        self.ui_memory = Some((now, value));
        value
    }

    /// Last cached GPU allocator snapshot (never walks the allocator).
    pub fn gpu_report(&self) -> GpuReportSnapshot {
        self.gpu
    }

    /// Whether a full allocator walk is due at `now_secs`.
    fn gpu_report_due(&mut self, now_secs: f64, want_detail: bool) -> bool {
        self.gpu_frames_since_walk = self.gpu_frames_since_walk.saturating_add(1);
        if self.unfocused {
            return false;
        }
        if self.gpu_force {
            self.gpu_force = false;
            return true;
        }
        if !want_detail {
            return false;
        }
        if self.gpu.full_walks == 0 {
            return true;
        }
        if now_secs < self.gpu.sampled_secs {
            // Clock reset / backwards jump: refresh once.
            return true;
        }
        let age = now_secs - self.gpu.sampled_secs;
        age >= GPU_REPORT_MAX_AGE_SECS
            || (age >= GPU_REPORT_INTERVAL_SECS && self.gpu_frames_since_walk >= GPU_REPORT_MIN_FRAMES)
    }

    /// Updates the cached GPU allocator snapshot for one frame (plan 63 M1).
    ///
    /// `want_detail` is `true` only while a detailed report consumer is
    /// active (F3 Detailed/Full overlay, open console) or after
    /// [`StatsSampler::request_gpu_report`]. Only then may `fetch` be called,
    /// and at most once per [`GPU_REPORT_INTERVAL_SECS`]. On frames without a
    /// consumer `fetch` is never invoked (zero full walks over 600 frames);
    /// the cached snapshot is returned with its updated age instead.
    pub fn sample_gpu_report<F>(
        &mut self,
        now_secs: f64,
        want_detail: bool,
        fetch: F,
    ) -> GpuReportSnapshot
    where
        F: FnOnce() -> Option<MemoryReport>,
    {
        let now = if now_secs.is_finite() {
            now_secs
        } else {
            self.gpu.sampled_secs
        };
        if self.gpu_report_due(now, want_detail) {
            let _zone = gwe_profiler::zone!("stats/gpu_allocator");
            let report = fetch();
            self.gpu_frames_since_walk = 0;
            self.gpu.full_walks = self.gpu.full_walks.saturating_add(1);
            self.gpu.sampled_secs = now;
            match report {
                Some(mem) => {
                    self.gpu.available = true;
                    self.gpu.unsupported = false;
                    self.gpu.allocated_bytes = mem.allocated_bytes;
                    self.gpu.allocation_count = mem.allocation_count;
                    self.gpu.block_count = mem.block_count;
                    self.gpu.budget_bytes = mem.budget_bytes;
                    self.gpu.reserved_bytes = mem.reserved_bytes;
                }
                None => {
                    self.gpu.available = false;
                    self.gpu.unsupported = true;
                    self.gpu.allocated_bytes = 0;
                    self.gpu.allocation_count = 0;
                    self.gpu.block_count = 0;
                    self.gpu.budget_bytes = None;
                    self.gpu.reserved_bytes = None;
                }
            }
            self.gpu.age_secs = Some(0.0);
        } else if self.gpu.full_walks > 0 {
            self.gpu.cached_frames = self.gpu.cached_frames.saturating_add(1);
            if now >= self.gpu.sampled_secs {
                self.gpu.age_secs = Some((now - self.gpu.sampled_secs) as f32);
            }
        }
        self.gpu
    }

    /// Samples one frame: `now_secs` is a monotonic clock in seconds,
    /// `frame_ms` the wall time between the previous and this frame, `report`
    /// the renderer's [`FrameReport`] of this frame, `app` the application
    /// layer memory snapshot and `want_gpu_detail` whether a detailed
    /// allocator report consumer is active. Fills `summary` too.
    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &mut self,
        now_secs: f64,
        frame_ms: f32,
        report: &FrameReport,
        renderer: &Renderer,
        sim: Option<SimSnapshot>,
        scene: SceneSnapshot,
        app: AppMemorySnapshot,
        want_gpu_detail: bool,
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
        // GPU memory: throttled allocator usage (plan 63 M1 — the full walk
        // only runs on the monotonic-clock schedule while a detailed report
        // consumer is active) + the renderer's cheap tracked payload.
        let gpu = self.sample_gpu_report(now_secs, want_gpu_detail, || renderer.allocator_report());
        {
            const MB: f32 = 1024.0 * 1024.0;
            sample.gpu_alloc_mb = gpu.allocated_bytes as f32 / MB;
            // Legacy field name: carries the live allocation count; the
            // separate `gpu_block_count` carries the reserved block count.
            sample.gpu_alloc_blocks = gpu.allocation_count;
            sample.gpu_allocations = gpu.allocation_count;
            sample.gpu_block_count = gpu.block_count;
            sample.gpu_reserved_mb = gpu.reserved_bytes.map(|b| b as f32 / MB).unwrap_or(0.0);
            sample.gpu_budget_mb = gpu.budget_bytes.map(|b| b as f32 / MB).unwrap_or(0.0);
            sample.gpu_report_available = gpu.available;
            sample.gpu_budget_known = gpu.budget_bytes.is_some();
            sample.gpu_report_age_secs = gpu.age_secs.unwrap_or(-1.0);
        }
        let (textures_mb, geometry_mb) = renderer.tracked_memory_mb();
        sample.textures_mb = textures_mb;
        sample.geometry_mb = geometry_mb;
        // OS process counters (throttled inside).
        let os = self.os.sample(now_secs, want_gpu_detail && !self.unfocused);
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
        summary.set(StatsSummary {
            sample,
            fps,
            gpu,
            process: os,
            app,
            now_secs,
        });
        sample
    }
}

/// Formats a byte count for the memory report (explicit units: MB and B).
fn fmt_bytes_opt(bytes: Option<u64>) -> String {
    match bytes {
        Some(b) => format!("{:.2} MB ({} B)", b as f64 / (1024.0 * 1024.0), b),
        None => "unavailable".to_owned(),
    }
}

/// Formats a count for the memory report (`unavailable` when `None`).
fn fmt_count_opt(v: Option<u64>) -> String {
    match v {
        Some(v) => v.to_string(),
        None => "unavailable".to_owned(),
    }
}

/// Unified memory report of the last sample (plan 63 M2): one line per layer
/// with the explicit source and unit of every value. Unavailable values are
/// printed as `unavailable` (never zero); peaks from different moments are
/// reported separately and never summed.
pub fn memory_report_lines(summary: &StatsSummary) -> Vec<String> {
    let mut out = Vec::with_capacity(8);
    out.push(
        "  memory: units MB = 1024*1024 B; each layer names its source; peaks are per source and never summed"
            .to_owned(),
    );
    // ---- OS layer --------------------------------------------------------
    let p = &summary.process;
    if p.available || p.private_available || p.peak_available || p.cpu_available || p.threads_available
    {
        let rss = if p.rss_available {
            format!("{:.0} MB", p.rss_mb)
        } else {
            "unavailable".to_owned()
        };
        let private = if p.private_available {
            format!("{:.0} MB", p.private_mb)
        } else {
            "unavailable".to_owned()
        };
        let peak = if p.peak_available {
            format!("{:.0} MB", p.peak_mb)
        } else {
            "unavailable".to_owned()
        };
        let cpu = if p.cpu_available {
            format!("{:.0}%", p.cpu_pct)
        } else {
            "unavailable".to_owned()
        };
        let threads = if let Some(at) = p.threads_sampled_secs.filter(|_| p.threads_available) {
            let age = (summary.now_secs - at).max(0.0);
            format!("{} threads @ {at:.2} s (age {age:.2} s)", p.threads)
        } else {
            "threads unavailable".to_owned()
        };
        out.push(format!(
            "  memory/os [{} @ {:.2} s]: rss/working set {} | private commit/VmData {} | peak working set {} | cpu {} | {}",
            p.source, p.sampled_secs, rss, private, peak, cpu, threads
        ));
    } else {
        out.push(format!(
            "  memory/os [{}]: unavailable (no OS memory counter read)",
            p.source
        ));
    }
    // ---- Rust / process layer -------------------------------------------
    #[cfg(feature = "alloc-report")]
    out.push(format!("  memory/rust: system requested bytes {}", crate::alloc_report::snapshot()));
    #[cfg(not(feature = "alloc-report"))]
    out.push("  memory/rust: unavailable (enable gwe-app/alloc-report)".to_owned());
    // ---- GPU layers ------------------------------------------------------
    let s = &summary.sample;
    out.push(format!(
        "  memory/gpu/payload [Renderer::tracked_memory_mb]: textures {:.0} MB | geometry {:.0} MB",
        s.textures_mb.max(0.0),
        s.geometry_mb.max(0.0)
    ));
    let g = &summary.gpu;
    let status = if g.available {
        "available"
    } else if g.full_walks > 0 {
        "unsupported (backend returned no report)"
    } else {
        "not sampled (no detailed-report consumer yet)"
    };
    let reserved = match g.reserved_bytes {
        Some(b) => format!("{:.2} MB ({} B)", b as f64 / (1024.0 * 1024.0), b),
        None => "unavailable".to_owned(),
    };
    let age = match g.age_secs {
        Some(a) => format!("{a:.2} s"),
        None => "unavailable".to_owned(),
    };
    let alloc = if g.available || g.full_walks > 0 {
        format!(
            "{:.2} MB ({} B)",
            g.allocated_bytes as f64 / (1024.0 * 1024.0),
            g.allocated_bytes
        )
    } else {
        "unavailable".to_owned()
    };
    out.push(format!(
        "  memory/gpu/allocator [Device::allocator_report via gwe-rhi-wgpu]: {status} | allocated {alloc} | reserved {reserved} | blocks {} | allocations {} | budget {} | last walk at {:.2} s, age {age} | full walks {}, cached frames {}",
        if g.full_walks > 0 {
            g.block_count.to_string()
        } else {
            "unavailable".to_owned()
        },
        if g.full_walks > 0 {
            g.allocation_count.to_string()
        } else {
            "unavailable".to_owned()
        },
        fmt_bytes_opt(g.budget_bytes),
        g.sampled_secs,
        g.full_walks,
        g.cached_frames
    ));
    // ---- Application layer ----------------------------------------------
    let a = &summary.app;
    if a.ui_present {
        out.push(format!(
            "  memory/app/ui [TextShaper + UI host]: text interned {} entries / {} | shaped {} entries / {} glyphs | shape cache {} | glyph cache {} | evictions {} | atlas {} pages / {} | textures {} / {}",
            fmt_count_opt(a.ui_text_interned.map(u64::from)),
            fmt_bytes_opt(a.ui_text_bytes),
            fmt_count_opt(a.ui_shaped_entries.map(u64::from)),
            fmt_count_opt(a.ui_shaped_glyphs),
            fmt_count_opt(a.ui_shape_cache.map(u64::from)),
            fmt_count_opt(a.ui_glyph_cache.map(u64::from)),
            fmt_count_opt(a.ui_cache_evictions),
            fmt_count_opt(a.ui_atlas_pages.map(u64::from)),
            fmt_bytes_opt(a.ui_atlas_bytes),
            fmt_count_opt(a.ui_textures.map(u64::from)),
            fmt_bytes_opt(a.ui_texture_bytes),
        ));
    } else {
        out.push("  memory/app/ui: unavailable (no UI text shaper attached)".to_owned());
    }
    out.push(format!(
        "  memory/app/services: lua snapshots {} | save slots {} | service queues {} (only exposed counters are reported)",
        fmt_count_opt(a.lua_snapshots),
        fmt_count_opt(a.save_slots),
        fmt_bytes_opt(a.service_queues_bytes)
    ));
    out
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
    let threads = if summary.process.threads_available {
        format!("{} thr", summary.process.threads)
    } else {
        "threads unavailable".to_owned()
    };
    out.push(format!(
        "  process: rss {:.0} MB (priv {:.0}, peak {:.0}) | cpu {:.0}% | {threads}",
        s.process_rss_mb, s.process_private_mb, s.process_peak_mb, s.process_cpu_pct
    ));
    // GPU memory summary (plan 63 M1): allocations and reserved blocks are
    // reported separately, a missing budget is `unavailable` (never 0 MB).
    if s.gpu_alloc_mb > 0.0 || summary.gpu.available {
        let budget = if s.gpu_budget_known && s.gpu_budget_mb > 0.0 {
            format!("{:.0} MB", s.gpu_budget_mb)
        } else if s.gpu_budget_mb > 0.0 {
            format!("{:.0} MB", s.gpu_budget_mb)
        } else {
            "unavailable".to_owned()
        };
        out.push(format!(
            "  vram: alloc {:.0} MB | allocations {} | blocks {} | reserved unavailable | budget {} | tex {:.0} MB | geom {:.0} MB",
            s.gpu_alloc_mb,
            s.gpu_alloc_blocks,
            if s.gpu_block_count > 0 {
                s.gpu_block_count
            } else {
                s.gpu_alloc_blocks
            },
            budget,
            s.textures_mb,
            s.geometry_mb
        ));
    }
    let g = &summary.gpu;
    let gpu_state = if g.available {
        "available"
    } else if g.full_walks > 0 {
        "unsupported"
    } else {
        "not sampled"
    };
    out.push(format!(
        "  gpu report: {gpu_state} | last sample at {:.2} s | age {} | full walks {} | cached frames {}",
        g.sampled_secs,
        g.age_secs
            .map(|a| format!("{a:.2} s"))
            .unwrap_or_else(|| "unavailable".to_owned()),
        g.full_walks,
        g.cached_frames
    ));
    out.extend(memory_report_lines(summary));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(alloc: u64, allocations: u32, blocks: u32, budget: Option<u64>) -> MemoryReport {
        MemoryReport {
            allocated_bytes: alloc,
            allocation_count: allocations,
            block_count: blocks,
            reserved_bytes: Some(42_000),
            budget_bytes: budget,
        }
    }

    #[test]
    fn statistics_tail_includes_periodic_spikes_and_evicts_old_samples() {
        for period in [2, 3, 16] {
            let mut s = StatsSampler::new();
            s.record_statistics_ms(1, f64::NAN);
            assert!(s.statistics_line().is_none());
            s.record_statistics_ms(2, 999.0);
            for i in 1..=4096 {
                let ms = if i % period == 0 { 4.0 } else { 0.1 };
                s.record_statistics_ms(i + 2, ms);
            }
            let line = s.statistics_line().unwrap();
            assert!(line.contains("4096 samples attempts 3..4098"), "{line}");
            assert!(line.contains("p95 4.0000 p99 4.0000 max 4.0000"), "{line}");
        }
        let mut s = StatsSampler::new();
        for i in 1..=100 {
            s.record_statistics_ms(i * 2, i as f64);
        }
        let line = s.statistics_line().unwrap();
        assert!(line.contains("p95 95.0000 p99 99.0000 max 100.0000 (attempt 200)"), "{line}");
    }

    #[test]
    fn ui_walks_are_demand_driven_and_focus_suspends_expensive_walks() {
        let mut sampler = StatsSampler::new();
        let ui = AppMemorySnapshot {
            ui_present: true,
            ..AppMemorySnapshot::default()
        };
        assert!(!sampler.sample_ui_memory(0.0, false, || panic!()).ui_present);
        assert_eq!(sampler.sample_ui_memory(0.1, true, || ui), ui);
        assert_eq!(sampler.sample_ui_memory(0.2, true, || panic!()), ui);
        assert_eq!(sampler.sample_ui_memory(0.4, true, || ui), ui);
        sampler.set_focused(false);
        sampler.request_gpu_report();
        sampler.sample_gpu_report(1.0, true, || panic!());
        assert_eq!(sampler.sample_ui_memory(1.0, true, || panic!()), ui);
        sampler.set_focused(true);
        assert_eq!(sampler.sample_ui_memory(1.1, true, || ui), ui);
        let gpu = sampler.sample_gpu_report(1.1, true, || None);
        assert_eq!(gpu.full_walks, 1);
    }

    #[test]
    fn idle_frames_do_zero_full_allocator_walks() {
        let mut sampler = StatsSampler::new();
        let calls = Cell::new(0u32);
        for i in 0..600 {
            let snap = sampler.sample_gpu_report(i as f64 / 60.0, false, || {
                calls.set(calls.get() + 1);
                Some(mem(128 * 1024 * 1024, 20, 3, None))
            });
            assert!(!snap.available, "no report without a consumer");
        }
        assert_eq!(calls.get(), 0, "zero automatic full walks without consumer");
        let g = sampler.gpu_report();
        assert_eq!(g.full_walks, 0);
        assert_eq!(g.cached_frames, 0);
    }

    #[test]
    fn consumer_walks_once_per_second_by_monotonic_clock() {
        let mut sampler = StatsSampler::new();
        let calls = Cell::new(0u32);
        for i in 0..600 {
            let now = 100.0 + i as f64 / 60.0;
            let snap = sampler.sample_gpu_report(now, true, || {
                calls.set(calls.get() + 1);
                Some(mem(512 * 1024 * 1024, 200, 3, None))
            });
            assert!(snap.available);
        }
        // Walk at t=100 (first sample), then at 101, 102, ..., 109 (10 total).
        assert_eq!(calls.get(), 10, "one walk per second over 10 s");
        let g = sampler.gpu_report();
        assert_eq!(g.full_walks, 10);
        assert_eq!(g.cached_frames, 590);
        assert_eq!(g.block_count, 3);
        assert_eq!(g.allocation_count, 200);
        assert_eq!(g.budget_bytes, None);
        assert_eq!(g.reserved_bytes, Some(42_000));
        let age = g.age_secs.expect("age after cached frames");
        assert!((age - (599.0 / 60.0 - 9.0)).abs() < 1e-3, "age {age}");
    }

    #[test]
    fn slow_frames_limit_automatic_walks_and_still_show_their_real_age() {
        let mut sampler = StatsSampler::new();
        for i in 0..60 {
            let snap = sampler.sample_gpu_report(i as f64 / 10.0, true, || {
                Some(mem(1024, 1, 1, None))
            });
            assert_eq!(snap.full_walks, if i < 30 { 1 } else { 2 });
            assert!((snap.age_secs.unwrap() - (i % 30) as f32 / 10.0).abs() < 1e-6);
        }
        sampler.request_gpu_report();
        let snap = sampler.sample_gpu_report(6.0, false, || None);
        assert_eq!(snap.full_walks, 3);
        assert!(!snap.available);
        let snap = sampler.sample_gpu_report(11.0, true, || Some(mem(1024, 1, 1, None)));
        assert_eq!(snap.full_walks, 4);
        assert!(snap.available);
        let snap = sampler.sample_gpu_report(1.0, true, || None);
        assert_eq!(snap.full_walks, 5);
    }

    #[test]
    fn explicit_request_forces_one_walk_between_intervals() {
        let mut sampler = StatsSampler::new();
        let calls = Cell::new(0u32);
        let fetch = |calls: &Cell<u32>| {
            calls.set(calls.get() + 1);
            Some(mem(64 * 1024 * 1024, 10, 2, Some(8 * 1024 * 1024 * 1024)))
        };
        let _ = sampler.sample_gpu_report(10.0, true, || fetch(&calls));
        assert_eq!(calls.get(), 1);
        // Inside the interval without a request: cached.
        let _ = sampler.sample_gpu_report(10.1, true, || fetch(&calls));
        assert_eq!(calls.get(), 1);
        // Explicit request (F3 / `stats`) bypasses the interval once.
        sampler.request_gpu_report();
        let snap = sampler.sample_gpu_report(10.1, false, || fetch(&calls));
        assert_eq!(calls.get(), 2);
        assert_eq!(snap.budget_bytes, Some(8 * 1024 * 1024 * 1024));
        // The forced walk does not reset the request into a permanent force.
        let _ = sampler.sample_gpu_report(10.2, false, || fetch(&calls));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn unsupported_backend_keeps_zero_walks_when_idle_and_reports_unavailable() {
        let mut sampler = StatsSampler::new();
        let calls = Cell::new(0u32);
        let snap = sampler.sample_gpu_report(0.0, true, || {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(calls.get(), 1);
        assert!(!snap.available);
        assert!(snap.unsupported);
        assert_eq!(snap.budget_bytes, None);
        // Next frames inside the interval with a consumer stay cached.
        for i in 1..30 {
            let _ = sampler.sample_gpu_report(i as f64 / 60.0, true, || {
                calls.set(calls.get() + 1);
                None
            });
        }
        assert_eq!(calls.get(), 1, "unsupported backend is not re-walked each frame");
    }

    #[test]
    fn thread_count_has_its_own_age_even_when_memory_is_missing() {
        let mut summary = StatsSummary::default();
        summary.now_secs = 9.0;
        summary.process.cpu_available = true;
        summary.process.sampled_secs = 8.9;
        let missing = report_lines(&summary, "full").join("\n");
        assert!(missing.contains("threads unavailable"));
        assert!(!missing.contains("0 thr"));
        summary.process.threads_available = true;
        summary.process.threads_sampled_secs = Some(8.25);
        summary.process.threads = 17;
        let text = report_lines(&summary, "full").join("\n");
        assert!(text.contains("17 threads @ 8.25 s (age 0.75 s)"), "{text}");
    }

    #[test]
    fn report_separates_blocks_and_allocations_and_never_prints_budget_zero() {
        let mut summary = StatsSummary::default();
        summary.sample.gpu_alloc_mb = 512.0;
        summary.sample.gpu_alloc_blocks = 200;
        summary.sample.gpu_allocations = 200;
        summary.sample.gpu_block_count = 3;
        summary.sample.gpu_report_available = true;
        summary.sample.gpu_report_age_secs = 0.5;
        summary.gpu = GpuReportSnapshot {
            available: true,
            sampled_secs: 12.0,
            allocated_bytes: 512 * 1024 * 1024,
            allocation_count: 200,
            block_count: 3,
            reserved_bytes: None,
            budget_bytes: None,
            full_walks: 12,
            cached_frames: 700,
            age_secs: Some(0.5),
            ..GpuReportSnapshot::default()
        };
        summary.process = ProcessStats {
            rss_mb: 559.0,
            private_mb: 1371.0,
            peak_mb: 1900.0,
            cpu_pct: 37.0,
            threads: 24,
            available: true,
            rss_available: true,
            private_available: true,
            peak_available: true,
            cpu_available: true,
            threads_available: true,
            threads_sampled_secs: Some(12.0),
            sampled_secs: 12.3,
            source: crate::os_stats::OS_SOURCE,
        };
        summary.app = AppMemorySnapshot {
            ui_present: true,
            ui_text_interned: Some(512),
            ui_text_bytes: Some(256 * 1024),
            ui_shaped_entries: Some(512),
            ui_shaped_glyphs: Some(30_000),
            ui_shape_cache: Some(512),
            ui_glyph_cache: Some(1180),
            ui_cache_evictions: Some(488),
            ui_atlas_pages: Some(3),
            ui_atlas_bytes: Some(12 * 1024 * 1024),
            ui_textures: Some(24),
            ui_texture_bytes: Some(2 * 1024 * 1024),
            ..AppMemorySnapshot::default()
        };
        let text = report_lines(&summary, "detailed").join("\n");
        assert!(text.contains("blocks 3"), "{text}");
        assert!(text.contains("allocations 200"), "{text}");
        assert!(text.contains("budget unavailable"), "{text}");
        assert!(text.contains("reserved unavailable"), "{text}");
        assert!(!text.contains("budget 0 MB"), "{text}");
        assert!(text.contains("gpu report: available"), "{text}");
        assert!(text.contains("age 0.50 s"), "{text}");
        assert!(text.contains("memory/os ["), "{text}");
        assert!(text.contains(crate::os_stats::OS_SOURCE), "{text}");
        #[cfg(not(feature = "alloc-report"))]
        assert!(text.contains("memory/rust: unavailable"), "{text}");
        #[cfg(feature = "alloc-report")]
        assert!(text.contains("memory/rust: system requested bytes live="), "{text}");
        assert!(text.contains("memory/gpu/payload"), "{text}");
        assert!(text.contains("memory/gpu/allocator"), "{text}");
        assert!(text.contains("memory/app/ui"), "{text}");
        assert!(text.contains("512 entries"), "{text}");
        assert!(text.contains("evictions 488"), "{text}");
        assert!(text.contains("lua snapshots unavailable"), "{text}");
    }

    #[test]
    fn report_prints_unavailable_for_missing_gpu_and_os_values() {
        let summary = StatsSummary::default();
        let text = report_lines(&summary, "off").join("\n");
        assert!(text.contains("gpu report: not sampled"), "{text}");
        assert!(text.contains("memory/os"), "{text}");
        assert!(text.contains("unavailable (no OS memory counter read)"), "{text}");
        assert!(text.contains("memory/rust: unavailable"), "{text}");
        assert!(text.contains("memory/app/ui: unavailable"), "{text}");
        // No VRAM row and no fabricated zeros for unavailable budget.
        assert!(!text.contains("vram:"), "{text}");
    }
}
