//! Frame pacing (`r_fps_cap`) and the periodic frame-time distribution log.
//!
//! * [`FramePacer::wait`] holds the windowed frame loop to `r_fps_cap` FPS
//!   when the presentation does not pace the frames itself (uncapped /
//!   `--no-vsync` present). `0` disables the cap. The pacer keeps a fixed
//!   schedule of frame deadlines so the per-frame event-loop overhead does
//!   not stretch the average frame time below the cap.
//! * [`FrameStats`] keeps bounded rings of the frame wall / CPU times and,
//!   every [`FRAME_STATS_EVERY`] frames, produces one distribution snapshot
//!   (avg / p95 / p99 / max, windowed FPS) for the INFO log line.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::frame_telemetry::{fmt_phases, FrameTelemetry};
pub use crate::frame_telemetry::{FramePhases, FrameTelemetrySummary};

/// Maximum accepted `r_fps_cap` value (FPS).
pub const MAX_FPS_CAP: u32 = 1000;

/// FIFO is the sole pacing source while VSync is active.
pub fn effective_cap(requested: u32, vsync: bool) -> u32 {
    if vsync { 0 } else { requested.min(MAX_FPS_CAP) }
}
/// Frames between two distribution log lines.
pub const FRAME_STATS_EVERY: u32 = 300;
/// Samples kept for the distribution (bounded ring per series).
pub const FRAME_RING: usize = 4096;
/// Completed attempts kept in the bounded attempt history (plan 62 M1).
pub const FRAME_HISTORY: usize = 256;

/// Clamps a registry value into the supported FPS cap domain
/// (`0` = uncapped, `1..=MAX_FPS_CAP` = frame rate limit).
pub fn sanitize_cap(cap: i32) -> u32 {
    if cap < 0 {
        0
    } else {
        (cap as u32).min(MAX_FPS_CAP)
    }
}

/// Frame budget of a cap (`None` when uncapped).
pub fn frame_budget(cap_fps: u32) -> Option<Duration> {
    if cap_fps == 0 {
        None
    } else {
        Some(Duration::from_secs_f64(
            1.0 / cap_fps.min(MAX_FPS_CAP) as f64,
        ))
    }
}

/// How long to wait after a frame that already took `elapsed` so the frame
/// rate stays at or below `cap_fps` (`Duration::ZERO` when uncapped or over
/// budget already).
#[allow(dead_code)]
pub fn remaining_wait(elapsed: Duration, cap_fps: u32) -> Duration {
    match frame_budget(cap_fps) {
        Some(budget) => budget.saturating_sub(elapsed),
        None => Duration::ZERO,
    }
}

/// Sleeps until `deadline`: `std::thread::sleep` for all but the last
/// millisecond, then a short spin so the wake-up lands on the deadline.
fn wait_until(deadline: Instant) {
    let _z = gwe_profiler::zone!("frame/wait_cap");
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        if remaining > Duration::from_millis(1) {
            std::thread::sleep(remaining - Duration::from_millis(1));
        } else {
            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
            return;
        }
    }
}

/// Sleeps out the remaining frame budget of `cap_fps` measured from
/// `frame_start`: `std::thread::sleep` for all but the last millisecond, then a
/// short spin so the effective frame rate lands on the cap (not a millisecond
/// short). No-op when `cap_fps == 0` or the frame already took longer than the
/// budget.
#[allow(dead_code)]
pub fn wait_for_cap(frame_start: Instant, cap_fps: u32) {
    let Some(budget) = frame_budget(cap_fps) else {
        return;
    };
    let remaining = budget.saturating_sub(frame_start.elapsed());
    if remaining.is_zero() {
        return;
    }
    wait_until(frame_start + budget);
}

/// Fixed-rate frame pacer: one call after each presented frame waits until
/// the next slot of a schedule spaced by `1 / r_fps_cap` seconds and advances
/// the schedule by one budget. Because the deadlines (not the frame starts)
/// are spaced by the budget and the event-loop dispatch overhead after the
/// wait is absorbed by the slack of the next budget, the average frame rate
/// lands on the cap. A frame that ran longer than its budget restarts the
/// schedule instead of spiralling (no burst of catch-up frames).
/// 1 ms timer resolution while an FPS cap is active on Windows: without it
/// `std::thread::sleep(13 ms)` wakes up at the default 15.6 ms tick, so a
/// 60 FPS cap landed on ~50 FPS. No-op on other platforms.
#[cfg(windows)]
struct SleepTimer {
    active: bool,
}

#[cfg(windows)]
impl SleepTimer {
    fn new() -> Self {
        Self { active: false }
    }

    fn enable(&mut self) {
        if !self.active {
            // SAFETY: plain Win32 multimedia timer call, balanced by
            // `timeEndPeriod(1)` in `disable`/`Drop`.
            unsafe {
                timeBeginPeriod(1);
            }
            self.active = true;
        }
    }

    fn disable(&mut self) {
        if self.active {
            unsafe {
                timeEndPeriod(1);
            }
            self.active = false;
        }
    }
}

#[cfg(windows)]
impl Drop for SleepTimer {
    fn drop(&mut self) {
        self.disable();
    }
}

#[cfg(windows)]
impl Clone for SleepTimer {
    fn clone(&self) -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl std::fmt::Debug for SleepTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SleepTimer")
    }
}

#[cfg(windows)]
impl Default for SleepTimer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

#[cfg(not(windows))]
#[derive(Clone, Debug, Default)]
struct SleepTimer;

#[cfg(not(windows))]
impl SleepTimer {
    fn new() -> Self {
        Self
    }

    fn enable(&mut self) {}

    fn disable(&mut self) {}
}

/// Decision of one frame-pacing step on a given `now`: when the current call
/// should wake up (`None` = return to the caller at once) and which deadline
/// the next call starts from (plan 88 F1, pure so it is testable on synthetic
/// instants without sleeping).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaceStep {
    /// Deadline to sleep until; `None` means no wait in this call.
    pub wait_until: Option<Instant>,
    /// Deadline remembered for the next frame (`None` only when uncapped).
    pub next_deadline: Option<Instant>,
}

/// Plans one frame-pacing step for a cap with the given `budget` (`1 / cap`).
///
/// * First frame / restarted schedule (`previous == None`): anchor the next
///   slot one budget after `now` (end of the current work) and return at once.
/// * Work finished before the slot (`now < D`): wait until `D`, the next slot
///   is `D + budget` (the fixed-rate cadence).
/// * Small overrun (`0 <= now - D <= budget`): the slot `D` has passed, return
///   at once; the next slot stays on the old phase `D + budget` while it is
///   still in the future, so the cadence recovers without an extra sleep.
/// * Big overrun (`now - D > budget`, a whole slot or more was missed): the
///   frame already paid for the missed slot, so no extra wait is added in
///   this call; the schedule restarts at `now + budget` for the next frame
///   only (no catch-up burst, no double interval; plan 88 F1).
pub fn plan_pace(previous: Option<Instant>, now: Instant, budget: Duration) -> PaceStep {
    let Some(prev) = previous else {
        return PaceStep {
            wait_until: None,
            next_deadline: Some(now + budget),
        };
    };
    if now < prev {
        return PaceStep {
            wait_until: Some(prev),
            next_deadline: Some(prev + budget),
        };
    }
    if now.duration_since(prev) <= budget {
        // Late by at most one slot: the slot `prev` is already past, so there
        // is nothing to wait for now; keep the phase for the next frame.
        return PaceStep {
            wait_until: None,
            next_deadline: Some(prev + budget),
        };
    }
    // A whole slot or more was missed: never wait another full interval after
    // an overrun, restart the schedule from `now` for the next frame.
    PaceStep {
        wait_until: None,
        next_deadline: Some(now + budget),
    }
}

/// Fixed-rate frame pacer: one call after each presented frame waits until
/// the next slot of a schedule spaced by `1 / r_fps_cap` seconds and advances
/// the schedule by one budget. Because the deadlines (not the frame starts)
/// are spaced by the budget and the event-loop dispatch overhead after the
/// wait is absorbed by the slack of the next budget, the average frame rate
/// lands on the cap. A frame that ran longer than its budget restarts the
/// schedule instead of spiralling (no burst of catch-up frames) and does not
/// sleep another full interval after the overrun (plan 88 F1: the decision is
/// [`plan_pace`]). Changing the cap restarts the schedule from the current
/// frame so an old long deadline (e.g. 5 FPS -> 120 FPS) is not waited out.
#[derive(Clone, Debug, Default)]
pub struct FramePacer {
    next_deadline: Option<Instant>,
    /// Budget the stored deadline was planned with (`None` while uncapped or
    /// before the first frame); a different budget restarts the schedule.
    budget: Option<Duration>,
    timer: SleepTimer,
    acquire_slot: Option<Instant>,
}

impl FramePacer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Next scheduled frame deadline (`None` while uncapped).
    #[allow(dead_code)]
    pub fn deadline(&self) -> Option<Instant> {
        self.next_deadline
    }

    /// Holds the frame cadence at `cap_fps` (0 clears the schedule). Call once
    /// per frame after presenting. No-op for cap 0 / non-finite values.
    #[cfg(test)]
    pub fn wait(&mut self, cap_fps: u32) {
        self.wait_after_present(cap_fps, false);
    }

    // Give MT6 a bounded head start for CPU preparation. Any unused
    // part is spent before acquiring the surface, never holding an image.
    pub fn wait_before_acquire(&mut self, cap_fps: u32) -> Duration {
        let Some(slot) = self.acquire_slot.take() else { return Duration::ZERO };
        let now = Instant::now();
        if self.budget != frame_budget(cap_fps) || slot <= now {
            return Duration::ZERO;
        }
        wait_until(slot);
        now.elapsed()
    }

    pub fn wait_after_present(&mut self, cap_fps: u32, dense: bool) {
        self.acquire_slot = None;
        let Some(budget) = frame_budget(cap_fps) else {
            self.next_deadline = None;
            self.budget = None;
            self.timer.disable();
            return;
        };
        self.timer.enable();
        // A cap change invalidates the stored schedule: the old deadline was
        // computed for a different interval.
        let previous = if self.budget == Some(budget) {
            self.next_deadline
        } else {
            None
        };
        let now = Instant::now();
        let step = plan_pace(previous, now, budget);
        if let Some(deadline) = step.wait_until {
            let wake = if dense && budget >= Duration::from_millis(10) {
                self.acquire_slot = Some(deadline);
                // Dense Factory preparation reached 6.5 ms at p95 under
                // contention. Keep at least 60% of a slot for rendering.
                deadline - (budget * 2 / 5).min(Duration::from_millis(7))
            } else {
                deadline
            };
            wait_until(wake);
        }
        let scheduled = step.next_deadline.unwrap_or(now + budget);
        let after = Instant::now();
        // If the wait overshot by more than the next slot (heavily loaded
        // machine), re-anchor so the following frame is not a catch-up burst.
        self.next_deadline = Some(if scheduled < after { after + budget } else { scheduled });
        self.budget = Some(budget);
    }
}

/// Why a frame attempt did not present (plan 53 §2 M2 item 1, plan 62 M1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// `acquire_frame` returned `SurfaceUnavailable` (window hidden /
    /// minimized / occluded): nothing was rendered or presented.
    AcquireUnavailable,
    /// `acquire_frame` returned `SurfaceOutdated`: the surface was
    /// reconfigured and the attempt presented nothing.
    SurfaceOutdated,
    /// `acquire_frame` failed with another RHI error.
    AcquireFailed,
    /// `renderer.frame` failed before the frame was presented (interrupted
    /// send, plan 62 M1).
    PresentInterrupted,
    /// The session/frame loop exited before acquire (fatal error / exit).
    Aborted,
}

impl SkipReason {
    /// Short name used by the frame telemetry report.
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::AcquireUnavailable => "acquire-unavailable",
            SkipReason::SurfaceOutdated => "surface-outdated",
            SkipReason::AcquireFailed => "acquire-failed",
            SkipReason::PresentInterrupted => "present-interrupted",
            SkipReason::Aborted => "aborted",
        }
    }
}

/// Where the GPU frame time reported for a presented frame came from
/// (`FrameReport::gpu_frame_ms`). Timestamps are harvested from the deferred
/// GPU mark ring; `None` means GPU timers were off for this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuTimingSource {
    /// No GPU timing available for the frame.
    #[default]
    None,
    /// Deferred GPU timestamp marks (`Renderer::gpu_timers_enabled`).
    Timers,
    /// The renderer drew without a swapchain present (offscreen / headless).
    Offscreen,
}

impl GpuTimingSource {
    /// Stable short name for logs and tests.
    pub fn as_str(self) -> &'static str {
        match self {
            GpuTimingSource::None => "none",
            GpuTimingSource::Timers => "timers",
            GpuTimingSource::Offscreen => "offscreen",
        }
    }
}

/// Association of one frame attempt (plan 53 §2 M2 item 1, plan 62 M1):
/// attempt number, present outcome, simulation tick range, the renderer frame
/// index (`FrameReport::frame_index`) used by the frame, GPU timing source and
/// the separate input event arrival / world consumption timestamps.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameAttempt {
    /// Sequential attempt number (1-based; includes attempts that did not
    /// present, e.g. a missed acquire).
    pub attempt: u64,
    /// `true` when the frame was presented to the swapchain.
    pub presented: bool,
    /// `true` when `Renderer::frame` rendered the frame.
    pub rendered: bool,
    /// Why the attempt did not present (`None` when it presented or when the
    /// attempt failed for another reason).
    pub skip: Option<SkipReason>,
    /// Game paused during this frame (no simulation tick ran).
    pub paused: bool,
    /// Simulation ticks executed in this frame interval (`tick_end - tick_start`).
    pub ticks: u32,
    /// First simulation tick of the interval.
    pub tick_start: u64,
    /// Simulation tick after the interval (exclusive).
    pub tick_end: u64,
    /// Renderer snapshot / frame index used by the frame
    /// (`FrameReport::frame_index`; `None` when nothing was rendered). The
    /// pre-62 code read `Renderer::frame_index()` after `Renderer::frame` had
    /// already incremented it (the *next* frame index).
    pub snapshot: Option<u64>,
    /// GPU timing source of the frame's `FrameReport::gpu_frame_ms`.
    pub gpu_source: GpuTimingSource,
    /// Wall time (ms since app start) when the latest applied input event
    /// arrived at the window (plan 62 M1: stamped on arrival, not in
    /// `RedrawRequested`).
    pub input_arrived_ms: Option<f64>,
    /// Wall time (ms since app start) when the world consumed that input
    /// (player step / simulation step of the frame).
    pub input_consumed_ms: Option<f64>,
}

/// Wall-clock times of one completed attempt (plan 62 M1): attempt start,
/// present return (inside `Renderer::frame`; the physical pixel appearance on
/// screen is *not* this timestamp) and renderer CPU time.
#[derive(Clone, Copy, Debug)]
pub struct AttemptTiming {
    /// Time the attempt started (entry of `RedrawRequested`).
    pub attempt_start: Instant,
    /// Time `Renderer::frame` returned (`None` for a skipped/failed attempt).
    pub present_return: Option<Instant>,
    /// `FrameReport::cpu_ms` of the presented frame (`0` for skipped).
    pub cpu_ms: f32,
}

/// One completed attempt in the bounded history with its separate times.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameAttemptRecord {
    /// Attempt identity, outcome, snapshot and input timestamps.
    pub attempt: FrameAttempt,
    /// Attempt start in ms since the series origin (`0` when unknown).
    pub started_ms: f64,
    /// Present return in ms since the series origin (`None` when not presented).
    pub present_ms: Option<f64>,
    /// Interval since the previous successful present in ms (the distribution
    /// sample; skipped attempts in between are included).
    pub interval_ms: f64,
    /// Renderer frame CPU time (ms).
    pub cpu_ms: f32,
    /// Limiter wait after present (ms, from `FramePhases::limiter_ms`).
    pub limiter_ms: f64,
}

/// Series totals since the stats object was created (never reset by the
/// distribution windows; plan 62 M1: the sum of the emitted report windows
/// equals these counters).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStatsTotals {
    pub attempts: u64,
    pub presented: u64,
    pub skipped: u64,
    pub frames: u64,
}


/// Snapshot of one distribution window (`FRAME_STATS_EVERY` frames).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStatsReport {
    /// Frames in the window.
    pub frames: u32,
    /// Frame attempts in the window (including skipped acquire attempts).
    pub attempts: u32,
    /// Attempts that presented a swapchain frame.
    pub presented: u32,
    /// Attempts skipped before present (missed acquire / outdated surface).
    pub skipped: u32,
    /// Window wall time (seconds).
    pub window_secs: f64,
    /// Frames per second over the window (`frames / window_secs`).
    pub fps: f32,
    /// Average frame wall time over the ring samples (ms).
    pub avg_ms: f32,
    /// 95th percentile frame wall time (ms).
    pub p95_ms: f32,
    /// 99th percentile frame wall time (ms).
    pub p99_ms: f32,
    /// Largest frame wall time in the ring (ms).
    pub max_ms: f32,
    /// Average renderer frame CPU time (`FrameReport::cpu_ms`, ms).
    pub avg_cpu_ms: f32,
    /// 95th percentile renderer frame CPU time (ms).
    pub cpu_p95_ms: f32,
    /// 99th percentile renderer frame CPU time (ms).
    pub cpu_p99_ms: f32,
    /// Largest renderer frame CPU time in the ring (ms).
    pub cpu_max_ms: f32,
}

impl FrameStatsReport {
    /// One INFO log line of the format used by the frame loop.
    pub fn line(&self, gpu_ms: f32, draw_calls: u32, sim_ratio: f32) -> String {
        format!(
            "frame dist (last {} frames, {:.2} s): {:.1} FPS | wall avg {:.2} ms p95 {:.2} ms p99 {:.2} ms max {:.2} ms | frame CPU avg {:.2} ms p95 {:.2} ms p99 {:.2} ms max {:.2} ms | gpu {:.2} ms | draws {} | sim/real {:.2} | attempts {} presented {} skipped {}",
            self.frames,
            self.window_secs,
            self.fps,
            self.avg_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
            self.avg_cpu_ms,
            self.cpu_p95_ms,
            self.cpu_p99_ms,
            self.cpu_max_ms,
            gpu_ms,
            draw_calls,
            sim_ratio,
            self.attempts,
            self.presented,
            self.skipped
        )
    }
}

/// Bounded frame-time distribution of the windowed loop: rings of the last
/// [`FRAME_RING`] frame wall times and renderer frame CPU times (ms), the
/// window counters that produce one [`FrameStatsReport`] every
/// [`FRAME_STATS_EVERY`] frames, the series totals and a bounded history of
/// the last [`FRAME_HISTORY`] completed attempts with their separate times
/// (plan 62 M1).
#[derive(Clone, Debug)]
pub struct FrameStats {
    pub(crate) timeline: crate::mt_timeline::Timeline,
    ring: Vec<f32>,
    cpu_ring: Vec<f32>,
    /// Reused sort scratch of the report (no allocation per report).
    sorted: Vec<f32>,
    next: usize,
    len: usize,
    frames: u32,
    attempts: u32,
    presented: u32,
    skipped: u32,
    /// Frame-interval telemetry since start (not reset with the distribution
    /// window; reported once at exit by `telemetry_line`).
    telemetry: FrameTelemetry,
    window_start: Option<Instant>,
    /// Series origin (creation time of the measure; `None` for [`Self::new`]).
    origin: Option<Instant>,
    /// Wall time `Renderer::frame` returned for the last presented attempt:
    /// the anchor of the next frame-time sample (skipped attempts never move
    /// it, so the next presented sample includes the whole gap).
    last_present: Option<Instant>,
    /// Wall time the last attempt started.
    last_attempt_start: Option<Instant>,
    attempts_total: u64,
    presented_total: u64,
    skipped_total: u64,
    frames_total: u64,
    /// Bounded attempt history (allocated lazily on the first completed
    /// attempt: zero allocation while metrics are off).
    history: VecDeque<FrameAttemptRecord>,
}

impl Default for FrameStats {
    fn default() -> Self {
        Self::new()
    }
}

/// Nearest-rank percentile of an ascending-sorted slice.
fn pct(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f32) * p).ceil() as usize;
    sorted[idx.clamp(1, sorted.len()) - 1]
}

/// Fills `sorted` from the last `take` samples of the ring ending before
/// `next` (chronological order, wrapping), returns their average; keeps
/// `sorted` ascending. Used by the distribution report so it describes the
/// last reporting window (`FRAME_STATS_EVERY` frames), not the whole ring.
fn sort_last(ring: &[f32], next: usize, take: usize, sorted: &mut Vec<f32>) -> f32 {
    sorted.clear();
    let cap = ring.len();
    if cap == 0 || take == 0 {
        return 0.0;
    }
    let take = take.min(cap);
    let start = (next + cap - take) % cap;
    let mut sum = 0.0f64;
    for k in 0..take {
        let v = ring[(start + k) % cap];
        sorted.push(v);
        sum += v as f64;
    }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (sum / take as f64) as f32
}

impl FrameStats {
    pub fn new() -> Self {
        Self {
            ring: vec![0.0; FRAME_RING],
            cpu_ring: vec![0.0; FRAME_RING],
            sorted: Vec::with_capacity(FRAME_RING),
            next: 0,
            len: 0,
            frames: 0,
            attempts: 0,
            presented: 0,
            skipped: 0,
            telemetry: FrameTelemetry::default(),
            window_start: None,
            origin: None,
            last_present: None,
            last_attempt_start: None,
            attempts_total: 0,
            presented_total: 0,
            skipped_total: 0,
            frames_total: 0,
            history: VecDeque::new(),
            timeline: Default::default(),
        }
    }

    /// Frame stats anchored at `origin` (the window state creation time): the
    /// first presented attempt's frame-time sample is measured from `origin`
    /// and the first report window starts at `origin` (plan 62 M1 controlled
    /// clock tests).
    pub fn new_at(origin: Instant) -> Self {
        let mut stats = Self::new();
        stats.origin = Some(origin);
        stats.window_start = Some(origin);
        stats
    }

    /// Associates one frame attempt with the window counters (plan 53 §2 M2):
    /// every attempt is counted, presented attempts are counted separately
    /// and skipped attempts (missed acquire / outdated surface) are counted
    /// as `skipped` and in the phase telemetry as well (plan 62 M1: the old
    /// code let them bypass `FrameTelemetry::record`, so the phase summary
    /// could show zero skips). The distribution rings are fed by
    /// [`Self::push`] / [`Self::complete_attempt`] only.
    pub fn record_attempt(&mut self, attempt: &FrameAttempt) {
        self.attempts += 1;
        self.attempts_total += 1;
        if attempt.presented {
            self.presented += 1;
            self.presented_total += 1;
            self.telemetry
                .record_presented(attempt.paused, attempt.ticks, &FramePhases::default());
        } else {
            self.skipped += 1;
            self.skipped_total += 1;
            self.telemetry.record_skipped();
        }
    }

    /// Records a frame attempt together with its phase split (plan 53 §2 M2).
    /// Presented frames feed the phase sums and the 0 / 1 / 2+ tick buckets;
    /// a skipped attempt only increments `skipped` (in both the window
    /// counters and the since-start telemetry).
    pub fn record_attempt_with_phases(&mut self, attempt: &FrameAttempt, phases: &FramePhases) {
        self.attempts += 1;
        self.attempts_total += 1;
        if attempt.presented {
            self.presented += 1;
            self.presented_total += 1;
            self.telemetry
                .record_presented(attempt.paused, attempt.ticks, phases);
        } else {
            self.skipped += 1;
            self.skipped_total += 1;
            self.telemetry.record_skipped();
        }
    }

    /// Completes one frame attempt on every exit (plan 62 M1): accounts the
    /// attempt and its phases, appends it to the bounded history, feeds the
    /// frame-time distribution for presented frames (the sample is the
    /// interval since the previous successful present, so skipped attempts in
    /// between are included) and only then slices the report window, so the
    /// just-completed attempt and its limiter wait belong to the report it
    /// closes. Returns the window report when it filled up.
    pub fn complete_attempt(
        &mut self,
        attempt: &FrameAttempt,
        phases: &FramePhases,
        timing: &AttemptTiming,
        now: Instant,
    ) -> Option<FrameStatsReport> {
        self.last_attempt_start = Some(timing.attempt_start);
        self.attempts += 1;
        self.attempts_total += 1;
        let started_ms = self.rel_ms(timing.attempt_start);
        let mut record = FrameAttemptRecord {
            attempt: *attempt,
            started_ms,
            present_ms: None,
            interval_ms: 0.0,
            cpu_ms: timing.cpu_ms,
            limiter_ms: phases.limiter_ms,
        };
        if attempt.presented {
            self.presented += 1;
            self.presented_total += 1;
            self.telemetry
                .record_presented(attempt.paused, attempt.ticks, phases);
            let present_at = timing.present_return.unwrap_or(now);
            let baseline = self.last_present.or(self.origin);
            let interval_ms = baseline
                .map(|b| present_at.saturating_duration_since(b).as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            record.present_ms = Some(self.rel_ms(present_at));
            record.interval_ms = interval_ms;
            self.last_present = Some(present_at);
            self.push_sample(interval_ms as f32, timing.cpu_ms);
        } else {
            self.skipped += 1;
            self.skipped_total += 1;
            self.telemetry.record_skipped();
        }
        self.timeline.phases(phases, self.rel_ms(now));
        self.timeline.complete(&record);
        if self.history.len() >= FRAME_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(record);
        self.report(now)
    }

    fn rel_ms(&self, t: Instant) -> f64 {
        self.origin
            .map(|o| t.saturating_duration_since(o).as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    }

    /// Phase summary of the frame telemetry since start.
    #[allow(dead_code)]
    pub fn telemetry_summary(&self) -> FrameTelemetrySummary {
        self.telemetry.summary()
    }

    /// One-line phase report of the telemetry since start (`None` until a
    /// frame was presented).
    pub fn telemetry_line(&self) -> Option<String> {
        if self.telemetry.summary().presented == 0 {
            return None;
        }
        let s = self.telemetry.summary();
        Some(format!(
            "frame phases: presented {} skipped {} paused {} | ticks 0/1/2+ {}/{}/{} | avg ms all: {} | 0t: {} | 1t: {} | 2+t: {}",
            s.presented,
            s.skipped,
            s.paused,
            s.ticks[0],
            s.ticks[1],
            s.ticks[2],
            fmt_phases(&s.all),
            fmt_phases(&s.by_ticks[0]),
            fmt_phases(&s.by_ticks[1]),
            fmt_phases(&s.by_ticks[2])
        ))
    }

    /// Records one frame sample directly: `frame_ms` is the wall time since
    /// the previous presented frame, `cpu_ms` the renderer's frame CPU time
    /// (`FrameReport::cpu_ms`).
    #[allow(dead_code)]
    pub fn push(&mut self, frame_ms: f32, cpu_ms: f32) {
        self.push_sample(frame_ms, cpu_ms);
    }

    fn push_sample(&mut self, frame_ms: f32, cpu_ms: f32) {
        let v = if frame_ms.is_finite() {
            frame_ms.max(0.0)
        } else {
            0.0
        };
        let c = if cpu_ms.is_finite() {
            cpu_ms.max(0.0)
        } else {
            0.0
        };
        if self.len < self.ring.len() {
            self.len += 1;
        }
        self.ring[self.next] = v;
        self.cpu_ring[self.next] = c;
        self.next = (self.next + 1) % self.ring.len();
        self.frames += 1;
        self.frames_total += 1;
    }

    /// Number of samples held in the ring (`<= FRAME_RING`).
    #[allow(dead_code)]
    pub fn sample_count(&self) -> usize {
        self.len
    }

    /// Frames recorded in the current (not yet reported) window.
    #[allow(dead_code)]
    pub fn window_frames(&self) -> u32 {
        self.frames
    }

    /// Series totals since creation (the sum of every emitted report window
    /// plus the not yet reported window; plan 62 M1).
    #[allow(dead_code)]
    pub fn totals(&self) -> FrameStatsTotals {
        FrameStatsTotals {
            attempts: self.attempts_total,
            presented: self.presented_total,
            skipped: self.skipped_total,
            frames: self.frames_total,
        }
    }

    /// Last [`FRAME_HISTORY`] completed attempts with their separate times
    /// (oldest first).
    #[allow(dead_code)]
    pub fn attempt_history(&self) -> &VecDeque<FrameAttemptRecord> {
        &self.history
    }

    /// Present return time of the last presented attempt.
    #[allow(dead_code)]
    pub fn last_present_at(&self) -> Option<Instant> {
        self.last_present
    }

    /// Start time of the last completed attempt.
    #[allow(dead_code)]
    pub fn last_attempt_start(&self) -> Option<Instant> {
        self.last_attempt_start
    }

    /// Returns the distribution snapshot when the window is full
    /// (`FRAME_STATS_EVERY` frames) and starts a new window; `None` otherwise.
    pub fn report(&mut self, now: Instant) -> Option<FrameStatsReport> {
        // The window starts at the series origin (or the first `report` call
        // when the sampler was created without one) and is moved to `now`
        // whenever a full window is emitted.
        let start = *self.window_start.get_or_insert(now);
        if self.frames < FRAME_STATS_EVERY {
            return None;
        }
        let frames = self.frames;
        let window_secs = now.saturating_duration_since(start).as_secs_f64();
        let fps = if window_secs > 0.0 {
            frames as f32 / window_secs as f32
        } else {
            0.0
        };
        let take = (frames as usize).min(self.len);
        let avg = sort_last(&self.ring, self.next, take, &mut self.sorted);
        let p95 = pct(&self.sorted, 0.95);
        let p99 = pct(&self.sorted, 0.99);
        let max = self.sorted.last().copied().unwrap_or(0.0);
        let avg_cpu = sort_last(&self.cpu_ring, self.next, take, &mut self.sorted);
        let cpu_p95 = pct(&self.sorted, 0.95);
        let cpu_p99 = pct(&self.sorted, 0.99);
        let cpu_max = self.sorted.last().copied().unwrap_or(0.0);
        let report = FrameStatsReport {
            frames,
            attempts: self.attempts,
            presented: self.presented,
            skipped: self.skipped,
            window_secs,
            fps,
            avg_ms: avg,
            p95_ms: p95,
            p99_ms: p99,
            max_ms: max,
            avg_cpu_ms: avg_cpu,
            cpu_p95_ms: cpu_p95,
            cpu_p99_ms: cpu_p99,
            cpu_max_ms: cpu_max,
        };
        self.frames = 0;
        self.attempts = 0;
        self.presented = 0;
        self.skipped = 0;
        self.window_start = Some(now);
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_slot_is_consumed_once_and_cancelled_on_cap_change() {
        let mut pacer = FramePacer::new();
        pacer.budget = frame_budget(60);
        pacer.acquire_slot = Some(Instant::now() + Duration::from_secs(1));
        assert_eq!(pacer.wait_before_acquire(0), Duration::ZERO);
        assert!(pacer.acquire_slot.is_none());
        pacer.acquire_slot = Some(Instant::now());
        assert_eq!(pacer.wait_before_acquire(60), Duration::ZERO);
        assert!(pacer.acquire_slot.is_none());
        pacer.wait_after_present(60, true);
        pacer.wait_after_present(60, true);
        pacer.wait_before_acquire(60);
        assert_eq!(pacer.wait_before_acquire(60), Duration::ZERO);
    }

    #[test]
    fn vsync_owns_pacing_until_disabled() {
        for requested in [0, 10, 30, 60, 120, 144, 1000] {
            assert_eq!(effective_cap(requested, true), 0);
            assert_eq!(effective_cap(requested, false), requested);
        }
    }

    #[test]
    fn cap_budget_and_remaining_wait() {
        assert_eq!(sanitize_cap(-5), 0);
        assert_eq!(sanitize_cap(0), 0);
        assert_eq!(sanitize_cap(60), 60);
        assert_eq!(sanitize_cap(5000), MAX_FPS_CAP);
        // Uncapped: never waits.
        assert_eq!(frame_budget(0), None);
        assert_eq!(remaining_wait(Duration::ZERO, 0), Duration::ZERO);
        assert_eq!(remaining_wait(Duration::from_millis(50), 0), Duration::ZERO);
        // 60 FPS = 16.667 ms budget.
        let b60 = frame_budget(60).unwrap();
        assert!((b60.as_secs_f64() - 1.0 / 60.0).abs() < 1e-9);
        let w = remaining_wait(Duration::from_millis(10), 60);
        assert!((w.as_secs_f64() - (1.0 / 60.0 - 0.010)).abs() < 1e-6);
        // Over budget: nothing left to wait.
        assert_eq!(remaining_wait(Duration::from_millis(20), 60), Duration::ZERO);
        // 30 FPS = 33.33 ms budget.
        let w30 = remaining_wait(Duration::ZERO, 30);
        assert!((w30.as_secs_f64() - 1.0 / 30.0).abs() < 1e-9);
        // A cap above the maximum is clamped to 1000 FPS.
        assert_eq!(frame_budget(2000), frame_budget(MAX_FPS_CAP));
    }

    #[test]
    fn wait_for_cap_holds_the_frame_rate() {
        // Uncapped: returns immediately.
        let t = Instant::now();
        wait_for_cap(t, 0);
        assert!(t.elapsed() < Duration::from_millis(5));
        // Already over budget: returns immediately.
        let t = Instant::now();
        std::thread::sleep(Duration::from_millis(8));
        wait_for_cap(t, 200); // budget 5 ms
        assert!(t.elapsed() < Duration::from_millis(15));
        // 200 FPS (5 ms budget): the call pads the frame to ~5 ms.
        let t = Instant::now();
        wait_for_cap(t, 200);
        let elapsed = t.elapsed();
        assert!(
            elapsed >= Duration::from_micros(4900) && elapsed < Duration::from_millis(40),
            "waited {elapsed:?} for a 5 ms budget"
        );
        // 100 FPS (10 ms budget) measured from a start 6 ms in the past: the
        // remaining ~4 ms is waited.
        let past = Instant::now() - Duration::from_millis(6);
        wait_for_cap(past, 100);
        let total = past.elapsed();
        assert!(
            total >= Duration::from_micros(9900) && total < Duration::from_millis(45),
            "total {total:?} for a 10 ms budget"
        );
    }

    #[test]
    fn frame_pacer_keeps_the_average_at_the_cap() {
        // 100 FPS = 10 ms per frame; 8 frames must take ~70 ms (the first call
        // only anchors the schedule, the remaining 7 slots add 7 budgets).
        let mut pacer = FramePacer::new();
        let t = Instant::now();
        for _ in 0..8 {
            // Simulate ~0.5 ms of frame work outside the wait.
            std::thread::sleep(Duration::from_micros(500));
            pacer.wait(100);
        }
        let elapsed = t.elapsed().as_secs_f64();
        // 8 frames * 10 ms = 80 ms; allow the first-slot alignment and jitter.
        // The upper bound is deliberately wide: sleep overshoot under a loaded
        // machine (parallel test runs/builds) must not make this flaky — the
        // pacer's job is not to run *faster* than the cap (the lower bound) and
        // never to burst catch-up frames (checked below and in `wait_for_cap`).
        assert!(
            elapsed >= 0.070 && elapsed < 0.60,
            "8 frames at 100 FPS took {elapsed:.4} s"
        );
        assert!(pacer.deadline().is_some());
        // Cap 0: clears the schedule and returns at once.
        let t = Instant::now();
        pacer.wait(0);
        assert!(t.elapsed() < Duration::from_millis(2));
        assert!(pacer.deadline().is_none());
        // Over-budget work (plan 88 F1): a frame that already overran its
        // budget returns at once — no second full interval is slept — and the
        // following frame waits toward the slot one budget after the overrun.
        let mut pacer = FramePacer::new();
        pacer.wait(200); // 5 ms budget: anchors the schedule, returns at once
        std::thread::sleep(Duration::from_millis(12)); // over budget by > 2 slots
        let t = Instant::now();
        pacer.wait(200);
        let waited = t.elapsed();
        assert!(
            waited < Duration::from_millis(2),
            "late frame waited {waited:?} (must not sleep another full budget)"
        );
        let deadline = pacer.deadline().expect("next slot scheduled");
        assert!(
            deadline >= t + Duration::from_millis(4) && deadline <= t + Duration::from_millis(50),
            "next slot {deadline:?} is not ~one 5 ms budget after the overrun"
        );
        let t = Instant::now();
        pacer.wait(200);
        let waited = t.elapsed();
        assert!(
            waited >= Duration::from_micros(1000) && waited < Duration::from_millis(20),
            "frame after the overrun waited {waited:?} (expected the rest of one budget)"
        );
    }

    /// Plan 88 F1 on synthetic instants (no real sleep): an on-time frame keeps
    /// the cadence, an overrun pays no extra interval, a cap change does not
    /// wait out the old schedule.
    #[test]
    fn plan_pace_keeps_phase_and_never_double_waits_after_overrun() {
        let b = Duration::from_micros(16_667); // 60 FPS
        let t0 = Instant::now();
        // First frame: nothing to wait for now, the next slot is `now + B`.
        let s = plan_pace(None, t0, b);
        assert_eq!(s.wait_until, None);
        assert_eq!(s.next_deadline, Some(t0 + b));
        // On time (work finished 4 ms before the slot): wait for the slot and
        // advance the schedule by exactly one budget.
        let d = t0 + b;
        let s = plan_pace(Some(d), d - Duration::from_millis(4), b);
        assert_eq!(s.wait_until, Some(d));
        assert_eq!(s.next_deadline, Some(d + b));
        // Exactly on the slot / slightly late (<= one budget): the slot has
        // passed, so no wait now; the next deadline keeps the old phase.
        for late in [Duration::ZERO, Duration::from_millis(1), b] {
            let s = plan_pace(Some(d), d + late, b);
            assert_eq!(s.wait_until, None, "late {late:?}");
            assert_eq!(s.next_deadline, Some(d + b), "late {late:?}");
        }
        // A whole slot or more missed (plan 88 F1): zero wait in the late call
        // (no double interval), schedule restarts one budget after `now`.
        for late in [
            b + Duration::from_micros(1),
            b + Duration::from_millis(8),
            b * 2,
            Duration::from_millis(40),
            Duration::from_millis(200),
        ] {
            let now = d + late;
            let s = plan_pace(Some(d), now, b);
            assert_eq!(s.wait_until, None, "overrun {late:?} must not wait");
            assert_eq!(
                s.next_deadline,
                Some(now + b),
                "overrun {late:?} must schedule one budget from now"
            );
        }
        // Series of 10 on-time frames: every call waits to its slot and the
        // intervals stay exactly one budget apart (the cadence holds).
        let mut slot = t0 + b;
        let mut waits = 0usize;
        for _ in 0..10 {
            let work_end = slot - Duration::from_micros(500);
            let s = plan_pace(Some(slot), work_end, b);
            assert_eq!(s.wait_until, Some(slot));
            let next = s.next_deadline.expect("deadline");
            assert_eq!(next, slot + b);
            slot = next;
            waits += 1;
        }
        assert_eq!(waits, 10);
    }

    /// Plan 88 F1: an overrun on the pacer restarts from `now` (measured on
    /// the real clock) and a cap change drops the old schedule instead of
    /// waiting out a long deadline (the 5 -> 120 FPS case).
    #[test]
    fn frame_pacer_restarts_after_overrun_and_cap_change() {
        let mut pacer = FramePacer::new();
        pacer.wait(5); // 200 ms slot
        let anchor = Instant::now();
        assert!(pacer.deadline().is_some());
        // Change the cap: the old 200 ms deadline must not be waited out.
        pacer.wait(120); // 8.33 ms budget
        let after_change = Instant::now();
        assert!(
            after_change.duration_since(anchor) < Duration::from_millis(30),
            "cap change waited the old schedule ({:?})",
            after_change.duration_since(anchor)
        );
        let deadline = pacer.deadline().expect("new schedule");
        assert!(
            deadline <= after_change + Duration::from_millis(9),
            "new slot {deadline:?} must be ~one 120 FPS budget after the change"
        );
        // The next frame waits the remainder of that budget, not 200 ms.
        let t = Instant::now();
        pacer.wait(120);
        let waited = t.elapsed();
        assert!(
            waited < Duration::from_millis(30),
            "frame after cap change waited {waited:?}"
        );
    }

    #[test]
    fn frame_stats_reports_every_window_with_distribution() {
        let mut stats = FrameStats::new();
        let t0 = Instant::now();
        // 299 frames: not yet.
        for _ in 0..(FRAME_STATS_EVERY - 1) {
            stats.push(10.0, 1.0);
        }
        assert_eq!(stats.window_frames(), FRAME_STATS_EVERY - 1);
        assert!(stats.report(t0).is_none());
        // One more frame: the window closes at 300 frames / 3 s = 100 FPS.
        stats.push(10.0, 1.5);
        let r = stats
            .report(t0 + Duration::from_secs(3))
            .expect("report after 300 frames");
        assert_eq!(r.frames, FRAME_STATS_EVERY);
        assert!((r.window_secs - 3.0).abs() < 1e-6);
        assert!((r.fps - 100.0).abs() < 1e-3, "fps {}", r.fps);
        assert!((r.avg_ms - 10.0).abs() < 1e-4);
        assert!((r.p95_ms - 10.0).abs() < 1e-4);
        assert!((r.p99_ms - 10.0).abs() < 1e-4);
        assert!((r.max_ms - 10.0).abs() < 1e-4);
        assert!((r.cpu_p99_ms - 1.0).abs() < 1e-4, "cpu p99 {}", r.cpu_p99_ms);
        assert!((r.cpu_max_ms - 1.5).abs() < 1e-4);
        // Window reset: the next report window starts fresh.
        assert_eq!(stats.window_frames(), 0);
        assert!(stats.report(t0 + Duration::from_secs(4)).is_none());
        // A separate window with five slow frames (40 ms wall, 6 ms CPU) among
        // 295 normal ones (8 ms wall, 0.5 ms CPU): p99 / max catch them, p95
        // stays at the normal frame for both series.
        let mut stats2 = FrameStats::new();
        stats2.push(40.0, 6.0);
        assert!(stats2.report(t0).is_none());
        for i in 1..FRAME_STATS_EVERY {
            let slow = i < 5;
            stats2.push(if slow { 40.0 } else { 8.0 }, if slow { 6.0 } else { 0.5 });
        }
        let r2 = stats2
            .report(t0 + Duration::from_secs(3))
            .expect("second window");
        assert_eq!(r2.frames, FRAME_STATS_EVERY);
        assert!((r2.window_secs - 3.0).abs() < 1e-6);
        assert!((r2.fps - 100.0).abs() < 1e-2, "fps {}", r2.fps);
        assert!((r2.max_ms - 40.0).abs() < 1e-4);
        assert!((r2.p99_ms - 40.0).abs() < 1e-4);
        assert!((r2.p95_ms - 8.0).abs() < 1e-4);
        assert!((r2.cpu_max_ms - 6.0).abs() < 1e-4);
        assert!((r2.cpu_p99_ms - 6.0).abs() < 1e-4, "cpu p99 {}", r2.cpu_p99_ms);
        assert!((r2.cpu_p95_ms - 0.5).abs() < 1e-4);
        let expected_avg = (295.0 * 8.0 + 5.0 * 40.0) / 300.0;
        assert!((r2.avg_ms - expected_avg).abs() < 1e-3, "avg {}", r2.avg_ms);
        let expected_cpu = (295.0 * 0.5 + 5.0 * 6.0) / 300.0;
        assert!((r2.avg_cpu_ms - expected_cpu).abs() < 1e-3);
        let line = r2.line(2.5, 420, 0.98);
        assert!(line.contains("frame dist (last 300 frames"), "{line}");
        assert!(line.contains("frame CPU avg"), "{line}");
        assert!(line.contains("gpu 2.50 ms"), "{line}");
        assert!(line.contains("draws 420"), "{line}");
        assert!(line.contains("sim/real 0.98"), "{line}");
    }

    #[test]
    fn frame_stats_ring_is_bounded_and_percentiles_use_the_window() {
        let mut stats = FrameStats::new();
        let t0 = Instant::now();
        // 5000 pushes: the ring keeps only the last 4096.
        for i in 1..=5000u32 {
            stats.push(i as f32, 0.0);
            stats.frames = 0; // keep collecting in one window for the stats
        }
        assert_eq!(stats.sample_count(), FRAME_RING);
        stats.frames = FRAME_STATS_EVERY;
        let r = stats.report(t0 + Duration::from_secs(5)).expect("report");
        // The report describes the last window (last 300 samples of the ring,
        // 4701..=5000), not the whole 4096-sample ring.
        let first = 5000.0 - FRAME_STATS_EVERY as f32 + 1.0;
        let expected_avg = (first + 5000.0) / 2.0;
        assert!((r.avg_ms - expected_avg).abs() < 0.05, "avg {}", r.avg_ms);
        assert!((r.max_ms - 5000.0).abs() < 1e-3);
        let idx99 = ((FRAME_STATS_EVERY as f32) * 0.99).ceil() as usize;
        let p99_expected = first + idx99 as f32 - 1.0;
        assert!((r.p99_ms - p99_expected).abs() < 1e-3, "p99 {}", r.p99_ms);
        // A second report sees only the newest window even though the ring
        // still holds samples of the previous window.
        for _ in 0..FRAME_STATS_EVERY {
            stats.push(20.0, 2.0);
        }
        let r2 = stats
            .report(t0 + Duration::from_secs(10))
            .expect("second window");
        assert!((r2.avg_ms - 20.0).abs() < 1e-4, "second avg {}", r2.avg_ms);
        assert!((r2.max_ms - 20.0).abs() < 1e-4, "second max {}", r2.max_ms);
        assert!((r2.avg_cpu_ms - 2.0).abs() < 1e-4, "second cpu {}", r2.avg_cpu_ms);
        // Non-finite frame times are ignored (recorded as 0, no NaN poison).
        let mut nan_stats = FrameStats::new();
        nan_stats.push(f32::NAN, f32::NAN);
        nan_stats.push(f32::INFINITY, f32::NAN);
        nan_stats.push(-3.0, 1.0);
        assert_eq!(nan_stats.sample_count(), 3);
    }

    #[test]
    fn frame_pacer_holds_60_fps_precisely() {
        let mut pacer = FramePacer::new();
        pacer.wait(60); // warm the schedule
        let t = Instant::now();
        for _ in 0..60 {
            pacer.wait(60);
        }
        let avg_ms = t.elapsed().as_secs_f64() * 1000.0 / 60.0;
        eprintln!("frame_pacer 60 fps avg frame {avg_ms:.2} ms");
        assert!(
            (15.8..=20.5).contains(&avg_ms),
            "60 FPS cap averaged {avg_ms:.2} ms per frame"
        );
    }

    #[test]
    fn frame_attempts_are_counted_separately_from_distribution_samples() {
        let mut stats = FrameStats::new();
        let t0 = Instant::now();
        // 298 presented frames + 2 skipped acquire attempts (window hidden):
        // the distribution window needs 300 presented frames, so it does not
        // close yet even though 300 attempts were recorded.
        for i in 0..298u32 {
            let attempt = FrameAttempt {
                attempt: u64::from(i) + 1,
                presented: true,
                rendered: true,
                skip: None,
                paused: false,
                ticks: 1,
                tick_start: u64::from(i),
                tick_end: u64::from(i) + 1,
                snapshot: Some(u64::from(i)),
                gpu_source: GpuTimingSource::None,
                input_arrived_ms: Some(12.5),
                input_consumed_ms: Some(12.5),
            };
            stats.record_attempt(&attempt);
            stats.push(10.0, 1.0);
        }
        for _ in 0..2 {
            stats.record_attempt(&FrameAttempt {
                attempt: 0,
                presented: false,
                rendered: false,
                skip: Some(SkipReason::AcquireUnavailable),
                ..FrameAttempt::default()
            });
        }
        assert_eq!(stats.window_frames(), 298);
        assert!(stats.report(t0 + Duration::from_secs(3)).is_none());
        for _ in 0..2 {
            stats.record_attempt(&FrameAttempt {
                attempt: 0,
                presented: true,
                rendered: true,
                ..FrameAttempt::default()
            });
            stats.push(10.0, 1.0);
        }
        let r = stats.report(t0 + Duration::from_secs(3)).expect("window");
        assert_eq!(r.frames, FRAME_STATS_EVERY);
        // The 2 skipped attempts happened inside this 300-frame window: 298
        // presented frames + 2 skipped + the 2 frames closing the window.
        assert_eq!(r.attempts, FRAME_STATS_EVERY + 2);
        assert_eq!(r.presented, FRAME_STATS_EVERY);
        assert_eq!(r.skipped, 2);
        let line = r.line(1.0, 100, 1.0);
        assert!(
            line.contains("attempts 302 presented 300 skipped 2"),
            "{line}"
        );
        // Skipped attempts alone do not close a distribution window (the
        // window is 300 presented frames); they stay counted in the attempts
        // of the window that closes next.
        for _ in 0..FRAME_STATS_EVERY {
            stats.record_attempt(&FrameAttempt {
                attempt: 0,
                presented: false,
                rendered: false,
                skip: Some(SkipReason::SurfaceOutdated),
                ..FrameAttempt::default()
            });
        }
        assert_eq!(stats.window_frames(), 0);
        assert!(stats.report(t0 + Duration::from_secs(4)).is_none());
        for _ in 0..FRAME_STATS_EVERY {
            stats.record_attempt(&FrameAttempt {
                attempt: 0,
                presented: true,
                rendered: true,
                ..FrameAttempt::default()
            });
            stats.push(10.0, 1.0);
        }
        let r2 = stats.report(t0 + Duration::from_secs(4)).expect("window 2");
        assert_eq!(r2.frames, FRAME_STATS_EVERY);
        assert_eq!(r2.attempts, 2 * FRAME_STATS_EVERY);
        assert_eq!(r2.presented, FRAME_STATS_EVERY);
        assert_eq!(r2.skipped, FRAME_STATS_EVERY);
        // Skip reason names are stable for the telemetry report.
        assert_eq!(SkipReason::AcquireUnavailable.as_str(), "acquire-unavailable");
        assert_eq!(SkipReason::SurfaceOutdated.as_str(), "surface-outdated");
        assert_eq!(SkipReason::PresentInterrupted.as_str(), "present-interrupted");
        assert_eq!(SkipReason::AcquireFailed.as_str(), "acquire-failed");
        assert_eq!(SkipReason::Aborted.as_str(), "aborted");
    }

    // ---- Plan 62 M1: controlled-clock attempt completion tests --------------

    fn attempt_presented(no: u64, ticks: u32, paused: bool, snapshot: u64) -> FrameAttempt {
        FrameAttempt {
            attempt: no,
            presented: true,
            rendered: true,
            skip: None,
            paused,
            ticks,
            tick_start: 0,
            tick_end: u64::from(ticks),
            snapshot: Some(snapshot),
            gpu_source: GpuTimingSource::Timers,
            input_arrived_ms: Some(1.0),
            input_consumed_ms: Some(2.0),
        }
    }

    fn attempt_skipped(no: u64, reason: SkipReason) -> FrameAttempt {
        FrameAttempt {
            attempt: no,
            presented: false,
            rendered: false,
            skip: Some(reason),
            ..FrameAttempt::default()
        }
    }

    fn complete_at(
        stats: &mut FrameStats,
        t0: Instant,
        attempt: FrameAttempt,
        at_ms: u64,
        limiter_ms: f64,
        cpu_ms: f32,
    ) -> Option<FrameStatsReport> {
        let at = t0 + Duration::from_millis(at_ms);
        let timing = AttemptTiming {
            attempt_start: at,
            present_return: attempt.presented.then_some(at),
            cpu_ms,
        };
        let phases = FramePhases {
            limiter_ms,
            ..FramePhases::default()
        };
        stats.complete_attempt(&attempt, &phases, &timing, at)
    }

    #[test]
    fn m1_300_successes_close_one_exact_report_before_slicing() {
        let t0 = Instant::now();
        let mut stats = FrameStats::new_at(t0);
        let mut reports = Vec::new();
        for k in 1..=300u64 {
            // Presented attempts every 10 ms, limiter wait recorded.
            if let Some(r) = complete_at(
                &mut stats,
                t0,
                attempt_presented(k, 1, false, k),
                k * 10,
                1.5,
                1.0,
            ) {
                reports.push(r);
            }
        }
        // The 300th attempt and its limiter wait belong to the report it
        // closes (the pre-62 code reported 299 attempts / let the 300th slip
        // into the next window).
        assert_eq!(reports.len(), 1, "exactly one window report");
        let r = reports[0];
        assert_eq!(r.frames, 300);
        assert_eq!(r.attempts, 300);
        assert_eq!(r.presented, 300);
        assert_eq!(r.skipped, 0);
        assert!((r.window_secs - 3.0).abs() < 1e-9, "window {}", r.window_secs);
        assert!((r.fps - 100.0).abs() < 1e-3, "fps {}", r.fps);
        assert!((r.avg_ms - 10.0).abs() < 1e-3, "avg {}", r.avg_ms);
        assert_eq!(
            stats.totals(),
            FrameStatsTotals {
                attempts: 300,
                presented: 300,
                skipped: 0,
                frames: 300,
            }
        );
        // Telemetry saw every presented frame and no skips.
        let s = stats.telemetry_summary();
        assert_eq!(s.presented, 300);
        assert_eq!(s.skipped, 0);
        assert_eq!(s.ticks, [0, 300, 0]);
        // History is bounded: keeps the newest FRAME_HISTORY attempts with
        // the separate times and the rendered frame index.
        let h = stats.attempt_history();
        assert_eq!(h.len(), FRAME_HISTORY);
        let last = h.back().expect("history");
        assert_eq!(last.attempt.snapshot, Some(300), "report.frame_index");
        assert_eq!(last.attempt.gpu_source, GpuTimingSource::Timers);
        assert!((last.started_ms - 3000.0).abs() < 1e-9);
        assert!((last.present_ms.unwrap() - 3000.0).abs() < 1e-9);
        assert!((last.interval_ms - 10.0).abs() < 1e-9);
        assert!((last.limiter_ms - 1.5).abs() < 1e-9);
    }

    #[test]
    fn m1_skip_on_the_window_boundary_stays_in_the_window_and_widens_the_gap() {
        let t0 = Instant::now();
        let mut stats = FrameStats::new_at(t0);
        for k in 1..=299u64 {
            assert!(complete_at(
                &mut stats,
                t0,
                attempt_presented(k, 1, false, k),
                k * 10,
                0.0,
                1.0
            )
            .is_none());
        }
        // Attempt 300 is skipped (missed acquire) exactly at the boundary; it
        // neither feeds the distribution nor starts the next window.
        assert!(complete_at(
            &mut stats,
            t0,
            attempt_skipped(300, SkipReason::AcquireUnavailable),
            3000,
            0.0,
            0.0
        )
        .is_none());
        assert_eq!(stats.window_frames(), 299);
        let r = complete_at(
            &mut stats,
            t0,
            attempt_presented(301, 1, false, 301),
            3010,
            0.0,
            1.0,
        )
        .expect("the 300th presented frame closes the window");
        assert_eq!(r.frames, 300);
        assert_eq!(r.attempts, 301, "the boundary skip belongs to this window");
        assert_eq!(r.presented, 300);
        assert_eq!(r.skipped, 1);
        assert!((r.window_secs - 3.010).abs() < 1e-9, "window {}", r.window_secs);
        // The skipped attempt widened the interval sample to 20 ms.
        assert!((r.max_ms - 20.0).abs() < 1e-4, "max {}", r.max_ms);
        let expected_avg = (299.0 * 10.0 + 20.0) / 300.0;
        assert!((r.avg_ms - expected_avg).abs() < 1e-3, "avg {}", r.avg_ms);
        assert_eq!(stats.telemetry_summary().skipped, 1);
    }

    #[test]
    fn m1_100_consecutive_refusals_gap_and_recovery_sum_to_totals() {
        let t0 = Instant::now();
        let mut stats = FrameStats::new_at(t0);
        let mut reports = Vec::new();
        // 100 refused acquires in a row: no frame sample, no report, counted.
        for k in 1..=100u64 {
            assert!(complete_at(
                &mut stats,
                t0,
                attempt_skipped(k, SkipReason::AcquireUnavailable),
                k * 10,
                0.0,
                0.0
            )
            .is_none());
        }
        assert_eq!(
            stats.totals(),
            FrameStatsTotals {
                attempts: 100,
                presented: 0,
                skipped: 100,
                frames: 0,
            }
        );
        assert_eq!(stats.telemetry_summary().skipped, 100);
        assert_eq!(stats.telemetry_summary().presented, 0);
        assert!(stats.telemetry_line().is_none(), "nothing presented yet");
        // Recovery: the next presented frame sample includes the whole gap
        // since the last success (origin here): present at 1010 ms.
        for k in 1..=300u64 {
            let at = 1000 + k * 10;
            if let Some(r) = complete_at(
                &mut stats,
                t0,
                attempt_presented(100 + k, 1, false, 100 + k),
                at,
                0.0,
                1.0,
            ) {
                reports.push(r);
            }
        }
        assert_eq!(reports.len(), 1);
        let r = reports[0];
        assert_eq!(r.attempts, 400);
        assert_eq!(r.presented, 300);
        assert_eq!(r.skipped, 100);
        assert_eq!(r.frames, 300);
        assert!((r.window_secs - 4.0).abs() < 1e-9, "window {}", r.window_secs);
        // Interval samples: 1010 ms (after the 100 refusals) + 299 x 10 ms.
        assert!((r.max_ms - 1010.0).abs() < 1e-3, "max {}", r.max_ms);
        assert!((r.avg_ms - 4000.0 / 300.0).abs() < 1e-2, "avg {}", r.avg_ms);
        // Bounded history: at most FRAME_HISTORY entries.
        assert_eq!(stats.attempt_history().len(), FRAME_HISTORY);
        // Second window after recovery: clean 300-frame window.
        for k in 1..=300u64 {
            let at = 4000 + k * 10;
            if let Some(r) = complete_at(
                &mut stats,
                t0,
                attempt_presented(400 + k, 1, false, 400 + k),
                at,
                0.0,
                1.0,
            ) {
                reports.push(r);
            }
        }
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[1].attempts, 300);
        assert_eq!(reports[1].skipped, 0);
        // Sum of the emitted report windows equals the series totals (the
        // last window leaves no pending counters here).
        let sum_attempts: u32 = reports.iter().map(|r| r.attempts).sum();
        let sum_presented: u32 = reports.iter().map(|r| r.presented).sum();
        let sum_skipped: u32 = reports.iter().map(|r| r.skipped).sum();
        let sum_frames: u32 = reports.iter().map(|r| r.frames).sum();
        let totals = stats.totals();
        assert_eq!(u64::from(sum_attempts), totals.attempts);
        assert_eq!(u64::from(sum_presented), totals.presented);
        assert_eq!(u64::from(sum_skipped), totals.skipped);
        assert_eq!(u64::from(sum_frames), totals.frames);
        assert_eq!(stats.telemetry_summary().presented, 600);
        assert_eq!(stats.telemetry_summary().skipped, 100);
    }

    #[test]
    fn m1_pause_interrupted_present_and_exit_after_present() {
        let t0 = Instant::now();
        let mut stats = FrameStats::new_at(t0);
        // Paused window (ticks == 0): 300 paused presented frames.
        let mut paused_report = None;
        for k in 1..=300u64 {
            paused_report = complete_at(
                &mut stats,
                t0,
                attempt_presented(k, 0, true, k),
                k * 10,
                0.0,
                1.0,
            )
            .or(paused_report);
        }
        let r = paused_report.expect("paused window report");
        assert_eq!(r.presented, 300);
        let s = stats.telemetry_summary();
        assert_eq!(s.paused, 300);
        assert_eq!(s.ticks, [300, 0, 0]);

        // Interrupted present: `renderer.frame` failed before present; the
        // attempt is counted as skipped, never as a sample.
        let t1 = Instant::now();
        let mut stats = FrameStats::new_at(t1);
        assert!(complete_at(
            &mut stats,
            t1,
            attempt_skipped(1, SkipReason::PresentInterrupted),
            10,
            0.0,
            0.0
        )
        .is_none());
        assert_eq!(stats.totals().attempts, 1);
        assert_eq!(stats.totals().skipped, 1);
        assert_eq!(stats.totals().frames, 0);
        assert_eq!(stats.telemetry_summary().skipped, 1);
        // Recovery success: sample includes the interrupted gap from origin.
        let r = complete_at(
            &mut stats,
            t1,
            attempt_presented(2, 1, false, 7),
            25,
            0.0,
            1.0,
        );
        assert!(r.is_none());
        let last = stats.attempt_history().back().copied().expect("history");
        assert_eq!(last.attempt.snapshot, Some(7));
        assert!((last.interval_ms - 25.0).abs() < 1e-9);
        // Exit immediately after present: the attempt completes with limiter
        // 0 and is recorded before the exit (no lost last frame).
        let t2 = Instant::now();
        let mut stats = FrameStats::new_at(t2);
        assert!(complete_at(
            &mut stats,
            t2,
            attempt_presented(1, 1, false, 42),
            16,
            0.0,
            2.0
        )
        .is_none());
        assert_eq!(stats.totals().attempts, 1);
        assert_eq!(stats.totals().presented, 1);
        assert_eq!(stats.totals().frames, 1);
        let last = stats.attempt_history().back().copied().expect("history");
        assert_eq!(last.limiter_ms, 0.0);
        assert!((last.interval_ms - 16.0).abs() < 1e-9);
    }

    #[test]
    fn m1_series_totals_equal_the_sum_of_reports_for_mixed_attempts() {
        // 1000 mixed attempts (presented, paused, skipped) span three full
        // 300-frame distribution windows plus a pending tail.
        let t0 = Instant::now();
        let mut stats = FrameStats::new_at(t0);
        let mut reports = Vec::new();
        let mut t_ms = 0u64;
        for k in 1..=1000u64 {
            t_ms += 10;
            let (attempt, lim) = match k % 17 {
                0 => (attempt_skipped(k, SkipReason::SurfaceOutdated), 0.0),
                1 => (attempt_presented(k, 0, true, k), 0.0),
                _ => (attempt_presented(k, 1, false, k), 0.5),
            };
            if let Some(r) = complete_at(&mut stats, t0, attempt, t_ms, lim, 1.0) {
                reports.push(r);
            }
        }
        assert_eq!(reports.len(), 3, "900 presented frames close three windows");
        let totals = stats.totals();
        let sum = |f: fn(&FrameStatsReport) -> u32| -> u32 { reports.iter().map(f).sum() };
        assert_eq!(sum(|r| r.presented), 900);
        assert_eq!(sum(|r| r.frames), 900);
        assert_eq!(
            sum(|r| r.attempts),
            sum(|r| r.presented) + sum(|r| r.skipped),
            "every reported attempt is presented or skipped"
        );
        assert!(sum(|r| r.skipped) > 0, "mixed series must contain skips");
        // The tail after the last report is only in the totals, not a report.
        assert!(totals.attempts > u64::from(sum(|r| r.attempts)));
        assert!(totals.frames > u64::from(sum(|r| r.frames)));
        assert_eq!(totals.frames, totals.presented);
        // Telemetry since start matches the series totals exactly.
        let tele = stats.telemetry_summary();
        assert_eq!(u64::from(tele.skipped), totals.skipped);
        assert_eq!(u64::from(tele.presented), totals.presented);
    }
}
