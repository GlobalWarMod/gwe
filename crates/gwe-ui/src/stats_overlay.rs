//! In-game runtime statistics / FPS overlay widget.
//!
//! * [`StatsOverlay`] — plain state the host application feeds once per frame
//!   with [`StatsOverlay::sample`] (a [`FrameSample`] plus a monotonic clock in
//!   seconds). It keeps ring buffers (percentiles, sparkline), EMA-smoothed
//!   FPS / frame / GPU numbers and hitch counters; the text lines are formatted
//!   at most every [`STATS_TEXT_REFRESH_SECS`] and only while the mode is not
//!   [`OverlayMode::Off`], the smoothed numbers update on every sample.
//! * [`build_stats_overlay`] — retained-layout panel (top-left translucent
//!   strip, one text row per line, clipped to the viewport, no pointer events,
//!   no input handling). Returns `None` while the overlay is off, so a disabled
//!   overlay costs zero nodes and zero draw work.
//!
//! Modes: `Compact` = one summary line, `Detailed` = summary + CPU / process /
//! VRAM / sim / scene / hitches rows, `Full` = `Detailed` + a per-GPU-pass table
//! and a frame-time sparkline. Zero / unknown values are omitted gracefully
//! (`GPU n/a`, no `VRAM` row when the GPU allocator is unknown).

use std::cmp::Ordering;
use std::collections::VecDeque;

use crate::style::{Color, TextWrap};
use crate::tree::{Anchor, NodeId, NodeProps, UiTree};
use crate::units::{Dimension, UiScale};

/// Maximum number of per-GPU-pass rows carried by one [`FrameSample`].
pub const MAX_GPU_PASSES: usize = 16;
/// Number of recent samples kept for percentiles and the sparkline.
pub const STATS_RING_LEN: usize = 240;
/// Number of newest ring samples drawn in the full-mode sparkline.
pub const STATS_SPARK_LEN: usize = 60;
/// Minimum interval between two text re-formats (4 Hz).
pub const STATS_TEXT_REFRESH_SECS: f64 = 0.25;
/// Time constant of the EMA-smoothed numbers.
pub const STATS_EMA_TAU_SECS: f32 = 0.25;
/// Frame time above which a frame counts as a hitch (60 FPS budget).
pub const HITCH_16_MS: f32 = 16.7;
/// Frame time above which a frame counts as a severe hitch.
pub const HITCH_33_MS: f32 = 33.0;
/// Outer margin of the overlay panel in `dp`.
pub const STATS_OVERLAY_MARGIN: f32 = 16.0;
/// Panel inner padding in `dp`.
pub const STATS_OVERLAY_PADDING: f32 = 8.0;
/// Gap between two panel rows in `dp`.
pub const STATS_OVERLAY_GAP: f32 = 2.0;
/// Height of one overlay text row in `dp`.
pub const STATS_OVERLAY_ROW_HEIGHT: f32 = 18.0;
/// Font size of every overlay text row in `dp` (shares the console / HUD page).
pub const STATS_OVERLAY_FONT_SIZE: f32 = 14.0;

/// Smallest time-based EMA weight (keeps sub-millisecond frames from
/// freezing the average).
const EMA_MIN_ALPHA: f32 = 0.001;
/// EMA weight used when two samples share a timestamp (or the clock jumps
/// backwards), so a burst of identical timestamps still converges.
const EMA_ZERO_DT_ALPHA: f32 = 0.05;
/// GPU times below this are treated as "no data" when formatting.
const GPU_MIN_REPORT_MS: f32 = 0.005;

const PANEL_BG: Color = Color::from_rgba8(8, 10, 14, 204);
const PANEL_BORDER: Color = Color::from_rgba8(70, 80, 96, 255);
const TEXT_INFO: Color = Color::from_rgba8(200, 206, 216, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const TEXT_ACCENT: Color = Color::from_rgba8(150, 190, 235, 255);
const FPS_GOOD: Color = Color::from_rgba8(130, 220, 140, 255);
const FPS_WARN: Color = Color::from_rgba8(224, 176, 64, 255);
const FPS_BAD: Color = Color::from_rgba8(238, 110, 110, 255);
/// Sparkline ramp from the shortest to the tallest bar.
const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Visibility / verbosity of the statistics overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlayMode {
    /// Hidden — [`build_stats_overlay`] creates no nodes.
    #[default]
    Off,
    /// One summary line.
    Compact,
    /// Summary + CPU / process / VRAM / sim / scene / hitches rows.
    Detailed,
    /// `Detailed` + GPU pass table + frame-time sparkline.
    Full,
}

impl OverlayMode {
    /// Parses a console / CLI / cvar spelling: `off|0|1|2|3|compact|detailed|full`
    /// (case-insensitive, surrounding whitespace ignored).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "0" => Some(Self::Off),
            "compact" | "1" => Some(Self::Compact),
            "detailed" | "detail" | "2" => Some(Self::Detailed),
            "full" | "3" => Some(Self::Full),
            _ => None,
        }
    }

    /// Canonical lower-case name (`"off"`, `"compact"`, `"detailed"`, `"full"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Compact => "compact",
            Self::Detailed => "detailed",
            Self::Full => "full",
        }
    }

    /// `true` for every mode that draws something.
    pub fn is_on(self) -> bool {
        self != Self::Off
    }

    /// Next mode of the toggle cycle: Off → Compact → Detailed → Full → Off.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Compact,
            Self::Compact => Self::Detailed,
            Self::Detailed => Self::Full,
            Self::Full => Self::Off,
        }
    }
}

/// One frame worth of numbers, filled by the application every frame.
///
/// Every field is plain `Copy` data; zero means "unknown / not measured" and
/// the corresponding sub-item is then omitted from the formatted lines.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameSample {
    /// Monotonic frame counter (`#123456` in the Detailed header).
    pub frame_index: u64,
    /// Wall time between the previous and the current frame in ms.
    pub frame_ms: f32,
    /// CPU time spent inside the frame in ms.
    pub cpu_ms: f32,
    /// Portion of `cpu_ms` spent recording the command encoder, in ms.
    pub encode_ms: f32,
    /// Portion of `cpu_ms` spent in `queue.submit`, in ms.
    pub submit_ms: f32,
    /// Sum of the GPU pass timestamps in ms (`0` when unavailable).
    pub gpu_ms: f32,
    /// Present / vsync wait in ms.
    pub present_ms: f32,
    /// Total draw calls submitted this frame.
    pub draw_calls: u32,
    /// Draw calls emitted by the UI pass.
    pub ui_draw_calls: u32,
    /// Number of scene views / cameras rendered.
    pub views: u32,
    /// Per-GPU-pass timings; only the first `pass_count` entries are used.
    pub passes: [(&'static str, f32); MAX_GPU_PASSES],
    /// Number of valid entries in `passes`.
    pub pass_count: u8,
    /// Simulation tick duration in ms.
    pub sim_tick_ms: f32,
    /// Simulation tick rate in Hz.
    pub sim_ticks_per_s: f32,
    /// Simulated seconds per real second.
    pub sim_ratio: f32,
    /// Simulated agents this frame.
    pub sim_agents: u32,
    /// NPCs that survived culling and were rendered.
    pub npcs_rendered: u32,
    /// Visible visuals after culling.
    pub visible_visuals: u32,
    /// Total visuals before culling.
    pub total_visuals: u32,
    /// Render batches.
    pub batches: u32,
    /// Triangles submitted this frame.
    pub triangles: u64,
    /// Detail instances drawn.
    pub details_instances: u32,
    /// Process resident set size in MB.
    pub process_rss_mb: f32,
    /// Process private commit in MB.
    pub process_private_mb: f32,
    /// Process peak working set in MB.
    pub process_peak_mb: f32,
    /// Process CPU usage in % (may exceed 100 on multiple cores).
    pub process_cpu_pct: f32,
    /// OS thread count of the process.
    pub threads: u32,
    /// GPU allocator bytes in use in MB.
    pub gpu_alloc_mb: f32,
    /// Legacy field: GPU allocator live allocation count (the reserved block
    /// count is [`FrameSample::gpu_block_count`]).
    pub gpu_alloc_blocks: u32,
    /// GPU memory budget in MB (`0` when unknown).
    pub gpu_budget_mb: f32,
    /// GPU allocator live allocation count.
    pub gpu_allocations: u32,
    /// GPU allocator reserved block count (`block_count`, `0` when unknown).
    pub gpu_block_count: u32,
    /// GPU allocator total reserved block bytes in MB (`0` when unavailable).
    pub gpu_reserved_mb: f32,
    /// `true` when the backend returned an allocator report at least once.
    pub gpu_report_available: bool,
    /// `true` when [`FrameSample::gpu_budget_mb`] is a real budget.
    pub gpu_budget_known: bool,
    /// Age of the cached allocator report in seconds (`< 0` = unknown).
    pub gpu_report_age_secs: f32,
    /// Texture memory in MB.
    pub textures_mb: f32,
    /// Geometry memory in MB.
    pub geometry_mb: f32,
    /// Heap usage in MB (`0` when unknown).
    pub heap_mb: f32,
}

impl FrameSample {
    /// Appends one GPU pass timing (ignored once [`MAX_GPU_PASSES`] is full).
    pub fn push_pass(&mut self, name: &'static str, ms: f32) {
        let count = (self.pass_count as usize).min(MAX_GPU_PASSES);
        if count < MAX_GPU_PASSES {
            self.passes[count] = (name, ms);
            self.pass_count = (count + 1) as u8;
        }
    }

    /// Iterates the named GPU passes with a positive finite duration.
    pub fn passes_iter(&self) -> impl Iterator<Item = (&'static str, f32)> + '_ {
        let count = (self.pass_count as usize).min(MAX_GPU_PASSES);
        self.passes[..count]
            .iter()
            .copied()
            .filter(|(name, ms)| !name.is_empty() && ms.is_finite() && *ms > 0.0)
    }
}

/// Percentiles of one ring-buffer window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowStats {
    /// Number of finite non-negative samples in the window.
    pub samples: usize,
    /// Arithmetic mean in ms.
    pub avg_ms: f32,
    /// 95th percentile in ms (nearest rank).
    pub p95_ms: f32,
    /// 99th percentile in ms (nearest rank).
    pub p99_ms: f32,
    /// Largest sample in ms.
    pub max_ms: f32,
}

/// Nearest-rank percentile of an ascending slice (`p` in `0..=100`).
fn percentile_sorted(sorted: &[f32], p: f32) -> f32 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    let rank = (p.clamp(0.0, 100.0) / 100.0 * n as f32).ceil();
    let index = (rank as usize).saturating_sub(1).min(n - 1);
    sorted[index]
}

/// Mean / p95 / p99 / max over a sample window (non-finite and negative
/// values are skipped). Empty or all-invalid input yields all zeros.
pub fn window_stats(samples: &[f32]) -> WindowStats {
    let mut values: Vec<f32> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .collect();
    if values.is_empty() {
        return WindowStats::default();
    }
    let sum: f64 = values.iter().map(|v| *v as f64).sum();
    let n = values.len();
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    WindowStats {
        samples: n,
        avg_ms: (sum / n as f64) as f32,
        p95_ms: percentile_sorted(&values, 95.0),
        p99_ms: percentile_sorted(&values, 99.0),
        max_ms: values[n - 1],
    }
}

/// Visual role of one formatted overlay line (selects the text colour).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsLineKind {
    /// Summary line, coloured by the current FPS.
    Header,
    /// Normal readout.
    Info,
    /// Secondary / table row.
    Muted,
    /// Sparkline / decorative row.
    Accent,
}

/// [`Color`] of the summary line for a given FPS value.
pub fn fps_color(fps: f32) -> Color {
    if !fps.is_finite() {
        return TEXT_MUTED;
    }
    if fps >= 55.0 {
        FPS_GOOD
    } else if fps >= 28.0 {
        FPS_WARN
    } else {
        FPS_BAD
    }
}

/// `0` for non-finite or negative input.
fn non_neg(v: f32) -> f32 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        0.0
    }
}

/// Compact triangle counter (`4.1M`, `12.1k`, `950`).
fn format_tris(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 10_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn push_ring(ring: &mut VecDeque<f32>, value: f32) {
    if ring.len() >= STATS_RING_LEN {
        ring.pop_front();
    }
    ring.push_back(value);
}

/// Statistics / FPS overlay state: ring buffers, EMA smoothing, hitch counters
/// and the cached formatted lines of the current [`OverlayMode`].
#[derive(Clone, Debug)]
pub struct StatsOverlay {
    mode: OverlayMode,
    frame_ring: VecDeque<f32>,
    gpu_ring: VecDeque<f32>,
    fps_ema: f32,
    frame_ms_ema: f32,
    gpu_ms_ema: f32,
    ema_init: bool,
    gpu_valid: bool,
    hitches_16: u64,
    hitches_33: u64,
    samples: u64,
    last_sample: FrameSample,
    last_secs: f64,
    last_text_secs: f64,
    lines: Vec<String>,
    line_kinds: Vec<StatsLineKind>,
    lines_mode: OverlayMode,
    has_text: bool,
}

impl Default for StatsOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl StatsOverlay {
    /// Hidden overlay with empty ring buffers.
    pub fn new() -> Self {
        Self {
            mode: OverlayMode::Off,
            frame_ring: VecDeque::with_capacity(STATS_RING_LEN),
            gpu_ring: VecDeque::with_capacity(STATS_RING_LEN),
            fps_ema: 0.0,
            frame_ms_ema: 0.0,
            gpu_ms_ema: 0.0,
            ema_init: false,
            gpu_valid: false,
            hitches_16: 0,
            hitches_33: 0,
            samples: 0,
            last_sample: FrameSample::default(),
            last_secs: 0.0,
            last_text_secs: 0.0,
            lines: Vec::new(),
            line_kinds: Vec::new(),
            lines_mode: OverlayMode::Off,
            has_text: false,
        }
    }

    /// Overlay showing `mode` from the first sample on.
    pub fn with_mode(mode: OverlayMode) -> Self {
        let mut overlay = Self::new();
        overlay.set_mode(mode);
        overlay
    }

    /// Current mode.
    pub fn mode(&self) -> OverlayMode {
        self.mode
    }

    /// `true` when the overlay draws something.
    pub fn is_on(&self) -> bool {
        self.mode.is_on()
    }

    /// Switches the mode and re-formats the cached lines for it.
    pub fn set_mode(&mut self, mode: OverlayMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        if mode.is_on() {
            self.rebuild_text();
        } else {
            self.clear_text();
        }
    }

    /// Cycles Off → Compact → Detailed → Full → Off; returns the new mode.
    pub fn toggle(&mut self) -> OverlayMode {
        let next = self.mode.next();
        self.set_mode(next);
        next
    }

    /// Feeds one frame. `now_secs` is a monotonic clock in seconds.
    ///
    /// Ring buffers, EMA numbers and hitch counters always update (a handful
    /// of floats); the text lines are re-formatted at most every
    /// [`STATS_TEXT_REFRESH_SECS`] and only while the mode is not `Off`.
    pub fn sample(&mut self, sample: &FrameSample, now_secs: f64) {
        let now = if now_secs.is_finite() {
            now_secs
        } else {
            self.last_secs
        };
        let frame_ms = non_neg(sample.frame_ms);
        let gpu_ms = non_neg(sample.gpu_ms);
        push_ring(&mut self.frame_ring, frame_ms);
        push_ring(&mut self.gpu_ring, gpu_ms);

        let alpha = if self.ema_init {
            let dt = (now - self.last_secs).clamp(0.0, 1.0) as f32;
            if dt > 0.0 {
                (1.0 - (-dt / STATS_EMA_TAU_SECS).exp()).clamp(EMA_MIN_ALPHA, 1.0)
            } else {
                EMA_ZERO_DT_ALPHA
            }
        } else {
            1.0
        };
        let fps = if frame_ms > 0.0 {
            1000.0 / frame_ms
        } else {
            0.0
        };
        if self.ema_init {
            self.fps_ema += (fps - self.fps_ema) * alpha;
            self.frame_ms_ema += (frame_ms - self.frame_ms_ema) * alpha;
            self.gpu_ms_ema += (gpu_ms - self.gpu_ms_ema) * alpha;
        } else {
            self.fps_ema = fps;
            self.frame_ms_ema = frame_ms;
            self.gpu_ms_ema = gpu_ms;
            self.ema_init = true;
        }
        self.gpu_valid = gpu_ms >= GPU_MIN_REPORT_MS;

        if frame_ms > HITCH_16_MS {
            self.hitches_16 = self.hitches_16.saturating_add(1);
        }
        if frame_ms > HITCH_33_MS {
            self.hitches_33 = self.hitches_33.saturating_add(1);
        }
        self.samples = self.samples.saturating_add(1);
        self.last_sample = *sample;
        self.last_secs = now;

        if self.mode.is_on() {
            let due = !self.has_text
                || self.lines_mode != self.mode
                || now < self.last_text_secs
                || now - self.last_text_secs >= STATS_TEXT_REFRESH_SECS;
            if due {
                self.rebuild_text();
                self.last_text_secs = now;
            }
        } else if self.has_text {
            self.clear_text();
        }
    }

    /// Cached formatted lines of the current mode (empty while `Off`).
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Visual role of line `index` (out-of-range yields [`StatsLineKind::Info`]).
    pub fn line_kind(&self, index: usize) -> StatsLineKind {
        self.line_kinds
            .get(index)
            .copied()
            .unwrap_or(StatsLineKind::Info)
    }

    /// Smoothed frames per second.
    pub fn fps(&self) -> f32 {
        non_neg(self.fps_ema)
    }

    /// Smoothed wall time between frames in ms.
    pub fn frame_ms(&self) -> f32 {
        non_neg(self.frame_ms_ema)
    }

    /// Smoothed GPU pass total in ms; `None` while GPU timings are unavailable.
    pub fn gpu_ms(&self) -> Option<f32> {
        if self.gpu_valid {
            Some(non_neg(self.gpu_ms_ema))
        } else {
            None
        }
    }

    /// `(hitches above 16.7 ms, hitches above 33 ms)` since creation.
    pub fn hitches(&self) -> (u64, u64) {
        (self.hitches_16, self.hitches_33)
    }

    /// Number of samples fed so far.
    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// Most recent sample as received from the application.
    pub fn last_sample(&self) -> &FrameSample {
        &self.last_sample
    }

    /// Recent frame times in ms, oldest first (at most [`STATS_RING_LEN`]).
    pub fn frame_ring(&self) -> impl Iterator<Item = f32> + '_ {
        self.frame_ring.iter().copied()
    }

    /// Percentiles over the recent frame times.
    pub fn frame_window_stats(&self) -> WindowStats {
        let values: Vec<f32> = self.frame_ring.iter().copied().collect();
        window_stats(&values)
    }

    /// Percentiles over the recent GPU totals.
    pub fn gpu_window_stats(&self) -> WindowStats {
        let values: Vec<f32> = self.gpu_ring.iter().copied().collect();
        window_stats(&values)
    }

    /// Block-character sparkline of the newest [`STATS_SPARK_LEN`] frame times
    /// scaled to the window maximum (empty without a positive sample).
    pub fn sparkline(&self) -> String {
        let len = self.frame_ring.len();
        if len == 0 {
            return String::new();
        }
        let start = len.saturating_sub(STATS_SPARK_LEN);
        let window: Vec<f32> = self.frame_ring.iter().skip(start).copied().collect();
        let max = window.iter().copied().fold(0.0_f32, f32::max);
        if max <= 0.0 {
            return String::new();
        }
        window
            .iter()
            .map(|v| {
                let level = ((v / max).clamp(0.0, 1.0) * 7.0).round() as usize;
                SPARK_BLOCKS[level.min(SPARK_BLOCKS.len() - 1)]
            })
            .collect()
    }

    // ---- formatting ------------------------------------------------------

    fn clear_text(&mut self) {
        self.lines.clear();
        self.line_kinds.clear();
        self.lines_mode = self.mode;
        self.has_text = false;
    }

    fn rebuild_text(&mut self) {
        let built = self.format_lines();
        self.lines.clear();
        self.line_kinds.clear();
        self.lines.reserve(built.len());
        self.line_kinds.reserve(built.len());
        for (text, kind) in built {
            self.lines.push(text);
            self.line_kinds.push(kind);
        }
        self.lines_mode = self.mode;
        self.has_text = self.mode.is_on();
    }

    fn format_lines(&self) -> Vec<(String, StatsLineKind)> {
        let mut out = Vec::new();
        match self.mode {
            OverlayMode::Off => {}
            OverlayMode::Compact => out.push((self.summary_line(false), StatsLineKind::Header)),
            OverlayMode::Detailed => out = self.detailed_lines(),
            OverlayMode::Full => {
                out = self.detailed_lines();
                self.push_gpu_pass_lines(&mut out);
                let spark = self.sparkline();
                let line = if spark.is_empty() {
                    "frame ms n/a".to_owned()
                } else {
                    format!(
                        "frame ms {spark} max {:.1}",
                        self.frame_window_stats().max_ms
                    )
                };
                out.push((line, StatsLineKind::Accent));
            }
        }
        out
    }

    /// Summary line; `with_frame` appends `| frame #N`.
    fn summary_line(&self, with_frame: bool) -> String {
        let stats = self.frame_window_stats();
        let mut out = format!(
            "FPS {:.0} | frame {:.1} ms (p99 {:.1}, max {:.1})",
            self.fps(),
            self.frame_ms(),
            stats.p99_ms,
            stats.max_ms
        );
        match self.gpu_part() {
            Some(gpu) => {
                out.push_str(" | ");
                out.push_str(&gpu);
            }
            None => out.push_str(" | GPU n/a"),
        }
        out.push_str(&format!(" | draws {}", self.last_sample.draw_calls));
        if with_frame {
            out.push_str(&format!(" | frame #{}", self.last_sample.frame_index));
        }
        out
    }

    fn gpu_part(&self) -> Option<String> {
        if !self.gpu_valid {
            return None;
        }
        let gpu = non_neg(self.gpu_ms_ema);
        let frame = non_neg(self.frame_ms_ema);
        let pct = if frame > 0.0 {
            (gpu / frame * 100.0).clamp(0.0, 999.0)
        } else {
            0.0
        };
        Some(format!("GPU {gpu:.2} ms ({pct:.0}%)"))
    }

    fn detailed_lines(&self) -> Vec<(String, StatsLineKind)> {
        let mut out = Vec::with_capacity(8);
        out.push((self.summary_line(true), StatsLineKind::Header));
        for line in [
            self.cpu_line(),
            self.process_line(),
            self.vram_line(),
            self.sim_line(),
            self.scene_line(),
        ]
        .into_iter()
        .flatten()
        {
            out.push((line, StatsLineKind::Info));
        }
        out.push((self.hitches_line(), StatsLineKind::Info));
        out
    }

    fn cpu_line(&self) -> Option<String> {
        let s = &self.last_sample;
        let cpu = non_neg(s.cpu_ms);
        if cpu <= 0.0 {
            return None;
        }
        let enc = non_neg(s.encode_ms).min(cpu);
        let sub = non_neg(s.submit_ms).min(cpu - enc);
        let other = (cpu - enc - sub).max(0.0);
        let mut parts = Vec::new();
        if enc > 0.0 {
            parts.push(format!("enc {enc:.2}"));
        }
        if sub > 0.0 {
            parts.push(format!("sub {sub:.2}"));
        }
        parts.push(format!("other {other:.2}"));
        Some(format!("CPU {cpu:.2} ms ({})", parts.join(", ")))
    }

    fn process_line(&self) -> Option<String> {
        let s = &self.last_sample;
        let rss = non_neg(s.process_rss_mb);
        let private = non_neg(s.process_private_mb);
        let peak = non_neg(s.process_peak_mb);
        let heap = non_neg(s.heap_mb);
        let cpu = non_neg(s.process_cpu_pct);
        let mut parts = Vec::new();
        if rss > 0.0 {
            let mut extras = Vec::new();
            if private > 0.0 {
                extras.push(format!("priv {private:.0}"));
            }
            if peak > 0.0 {
                extras.push(format!("peak {peak:.0}"));
            }
            if extras.is_empty() {
                parts.push(format!("proc RAM {rss:.0} MB"));
            } else {
                parts.push(format!("proc RAM {rss:.0} MB ({})", extras.join(", ")));
            }
        } else {
            if private > 0.0 {
                parts.push(format!("proc priv {private:.0} MB"));
            }
            if peak > 0.0 {
                parts.push(format!("proc peak {peak:.0} MB"));
            }
        }
        if heap > 0.0 {
            parts.push(format!("heap {heap:.0} MB"));
        }
        if cpu > 0.0 || s.threads > 0 {
            let mut cpu_part = format!("proc CPU {cpu:.0}%");
            if s.threads > 0 {
                cpu_part.push_str(&format!(" / {} thr", s.threads));
            }
            parts.push(cpu_part);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" | "))
        }
    }

    fn vram_line(&self) -> Option<String> {
        let s = &self.last_sample;
        let alloc = non_neg(s.gpu_alloc_mb);
        if alloc <= 0.0 {
            return None;
        }
        let budget = non_neg(s.gpu_budget_mb);
        let mut out = if budget > 0.0 {
            format!("VRAM {alloc:.0} / {budget:.0} MB")
        } else {
            format!("VRAM {alloc:.0} MB")
        };
        let tex = non_neg(s.textures_mb);
        let geom = non_neg(s.geometry_mb);
        let mut extras = Vec::new();
        if tex > 0.0 {
            extras.push(format!("tex {tex:.0}"));
        }
        if geom > 0.0 {
            extras.push(format!("geom {geom:.0}"));
        }
        // plan 63 M1: reserved blocks and live allocations are separate
        // counters; a missing budget reports `budget n/a` instead of 0.
        if s.gpu_block_count > 0 {
            extras.push(format!("blocks {}", s.gpu_block_count));
            let allocs = if s.gpu_allocations > 0 {
                s.gpu_allocations
            } else {
                s.gpu_alloc_blocks
            };
            if allocs > 0 {
                extras.push(format!("allocs {allocs}"));
            }
        } else if s.gpu_alloc_blocks > 0 {
            // Legacy field: callers that only fill `gpu_alloc_blocks`.
            extras.push(format!("blocks {}", s.gpu_alloc_blocks));
            if s.gpu_allocations > 0 && s.gpu_allocations != s.gpu_alloc_blocks {
                extras.push(format!("allocs {}", s.gpu_allocations));
            }
        } else if s.gpu_allocations > 0 {
            extras.push(format!("allocs {}", s.gpu_allocations));
        }
        let reserved = non_neg(s.gpu_reserved_mb);
        if reserved > 0.0 {
            extras.push(format!("reserved {reserved:.0}"));
        }
        if s.gpu_report_available && !s.gpu_budget_known && budget <= 0.0 {
            extras.push("budget n/a".to_owned());
        }
        if s.gpu_report_available && s.gpu_report_age_secs >= 0.0 {
            extras.push(format!("age {:.1}s", s.gpu_report_age_secs));
        }
        if !extras.is_empty() {
            out.push_str(&format!(" ({})", extras.join(", ")));
        }
        Some(out)
    }

    fn sim_line(&self) -> Option<String> {
        let s = &self.last_sample;
        let tick = non_neg(s.sim_tick_ms);
        let hz = non_neg(s.sim_ticks_per_s);
        let ratio = non_neg(s.sim_ratio);
        let mut parts = Vec::new();
        if tick > 0.0 {
            parts.push(format!("tick {tick:.2} ms"));
        }
        if hz > 0.0 {
            parts.push(format!("{hz:.0} Hz"));
        }
        if ratio > 0.0 {
            parts.push(format!("sim/real {ratio:.2}"));
        }
        if s.sim_agents > 0 {
            parts.push(format!("agents {}", s.sim_agents));
        }
        if s.npcs_rendered > 0 {
            parts.push(format!("npcs {}", s.npcs_rendered));
        }
        if parts.is_empty() {
            None
        } else {
            Some(format!("sim {}", parts.join(", ")))
        }
    }

    fn scene_line(&self) -> Option<String> {
        let s = &self.last_sample;
        let mut parts = Vec::new();
        if s.visible_visuals > 0 || s.total_visuals > 0 {
            if s.total_visuals > 0 {
                parts.push(format!("vis {}/{}", s.visible_visuals, s.total_visuals));
            } else {
                parts.push(format!("vis {}", s.visible_visuals));
            }
        }
        if s.batches > 0 {
            parts.push(format!("batches {}", s.batches));
        }
        if s.draw_calls > 0 || s.ui_draw_calls > 0 {
            let mut draws = format!("draws {}", s.draw_calls);
            if s.ui_draw_calls > 0 {
                draws.push_str(&format!(" (ui {})", s.ui_draw_calls));
            }
            parts.push(draws);
        }
        if s.triangles > 0 {
            parts.push(format!("tris {}", format_tris(s.triangles)));
        }
        if s.details_instances > 0 {
            parts.push(format!("details {}", s.details_instances));
        }
        if s.views > 0 {
            parts.push(format!("views {}", s.views));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(", "))
        }
    }

    fn hitches_line(&self) -> String {
        format!(
            "hitches 16.7ms: {} | 33ms: {}",
            self.hitches_16, self.hitches_33
        )
    }

    fn push_gpu_pass_lines(&self, out: &mut Vec<(String, StatsLineKind)>) {
        let mut passes: Vec<(&'static str, f32)> = self.last_sample.passes_iter().collect();
        if passes.is_empty() {
            out.push(("gpu passes n/a".to_owned(), StatsLineKind::Muted));
            return;
        }
        passes.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.push((
            format!("gpu passes ({})", passes.len()),
            StatsLineKind::Info,
        ));
        for (name, ms) in passes {
            out.push((format!("  {name} {ms:.2} ms"), StatsLineKind::Muted));
        }
    }
}

/// Node ids created by [`build_stats_overlay`].
#[derive(Clone, Debug, PartialEq)]
pub struct StatsOverlayNodes {
    /// Top-left translucent panel.
    pub panel: NodeId,
    /// One text node per line, in [`StatsOverlay::lines`] order.
    pub lines: Vec<NodeId>,
}

/// Builds the statistics overlay panel into `parent` (normally `tree.root()`).
///
/// Returns `None` when the overlay is [`OverlayMode::Off`] — zero nodes, zero
/// cost. `viewport` is the physical viewport size in pixels; the panel is
/// capped to the viewport width so long lines are ellipsised instead of
/// spilling off-screen.
pub fn build_stats_overlay(
    tree: &mut UiTree,
    parent: NodeId,
    viewport: (u32, u32),
    model: &StatsOverlay,
) -> Option<StatsOverlayNodes> {
    if !model.is_on() {
        return None;
    }
    let lines = model.lines();
    if lines.is_empty() {
        return None;
    }

    let vw = viewport.0.max(1) as f32;
    let vh = viewport.1.max(1) as f32;
    let scale = UiScale::from_viewport([vw, vh], 1.0);
    let max_width_dp = ((vw / scale.scale) - 2.0 * STATS_OVERLAY_MARGIN).max(64.0);

    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(STATS_OVERLAY_MARGIN, STATS_OVERLAY_MARGIN))
            .column()
            .gap(STATS_OVERLAY_GAP)
            .padding(STATS_OVERLAY_PADDING)
            .max_width(Dimension::dp(max_width_dp))
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .clip_children(true)
            .pointer_events(false),
    );

    let header_color = fps_color(model.fps());
    let mut ids = Vec::with_capacity(lines.len());
    for (index, text) in lines.iter().enumerate() {
        let color = match model.line_kind(index) {
            StatsLineKind::Header => header_color,
            StatsLineKind::Info => TEXT_INFO,
            StatsLineKind::Muted => TEXT_MUTED,
            StatsLineKind::Accent => TEXT_ACCENT,
        };
        let id = tree.text(
            panel,
            text.clone(),
            NodeProps::new()
                .height(Dimension::dp(STATS_OVERLAY_ROW_HEIGHT))
                .shrink(0.0)
                .font_size(STATS_OVERLAY_FONT_SIZE)
                .text_color(color)
                .text_wrap(TextWrap::NoWrap)
                .ellipsis(true)
                .max_lines(1)
                .pointer_events(false),
        );
        ids.push(id);
    }

    Some(StatsOverlayNodes { panel, lines: ids })
}
