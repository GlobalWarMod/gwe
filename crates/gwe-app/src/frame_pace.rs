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

use std::time::{Duration, Instant};

use crate::frame_telemetry::{fmt_phases, FrameTelemetry};
pub use crate::frame_telemetry::{FramePhases, FrameTelemetrySummary};

/// Maximum accepted `r_fps_cap` value (FPS).
pub const MAX_FPS_CAP: u32 = 1000;
/// Frames between two distribution log lines.
pub const FRAME_STATS_EVERY: u32 = 300;
/// Samples kept for the distribution (bounded ring per series).
pub const FRAME_RING: usize = 4096;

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

/// Fixed-rate frame pacer: one call after each presented frame waits until
/// the next slot of a schedule spaced by `1 / r_fps_cap` seconds and advances
/// the schedule by one budget. Because the deadlines (not the frame starts)
/// are spaced by the budget and the event-loop dispatch overhead after the
/// wait is absorbed by the slack of the next budget, the average frame rate
/// lands on the cap. A frame that ran longer than its budget restarts the
/// schedule instead of spiralling (no burst of catch-up frames).
#[derive(Clone, Debug, Default)]
pub struct FramePacer {
    next_deadline: Option<Instant>,
    timer: SleepTimer,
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
    pub fn wait(&mut self, cap_fps: u32) {
        let Some(budget) = frame_budget(cap_fps) else {
            self.next_deadline = None;
            self.timer.disable();
            return;
        };
        self.timer.enable();
        let now = Instant::now();
        let deadline = match self.next_deadline {
            // Keep the cadence while the schedule is at most one budget late;
            // a larger gap (first frame, long stall, cap change) restarts it.
            Some(d) if d >= now || now.duration_since(d) <= budget => d,
            _ => now + budget,
        };
        wait_until(deadline);
        let scheduled = deadline + budget;
        let after = Instant::now();
        // If the wait overshot by more than the next slot (heavily loaded
        // machine), re-anchor so the following frame is not a catch-up burst.
        self.next_deadline = Some(if scheduled < after { after + budget } else { scheduled });
    }
}

/// Why a frame attempt did not present (plan 53 §2 M2 item 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// `acquire_frame` returned `SurfaceUnavailable` (window hidden /
    /// minimized / occluded): nothing was rendered or presented.
    AcquireUnavailable,
    /// `acquire_frame` returned `SurfaceOutdated`: the surface was
    /// reconfigured and the attempt presented nothing.
    SurfaceOutdated,
}

impl SkipReason {
    /// Short name used by the frame telemetry report.
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::AcquireUnavailable => "acquire-unavailable",
            SkipReason::SurfaceOutdated => "surface-outdated",
        }
    }
}

/// Association of one frame attempt (plan 53 §2 M2 item 1): attempt number,
/// present outcome, simulation tick range, renderer snapshot used and the
/// input timestamp of the frame.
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
    /// Renderer frame index / world snapshot used by the frame (`None` when
    /// nothing was rendered).
    pub snapshot: Option<u64>,
    /// Timestamp of the input applied in this frame (ms since app start).
    pub input_ms: f64,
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
/// [`FRAME_RING`] frame wall times and renderer frame CPU times (ms) plus the
/// window counters that produce one [`FrameStatsReport`] every
/// [`FRAME_STATS_EVERY`] frames.
#[derive(Clone, Debug)]
pub struct FrameStats {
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
        }
    }

    /// Associates one frame attempt with the window counters (plan 53 §2 M2):
    /// every attempt is counted, presented attempts are counted separately
    /// and skipped attempts (missed acquire / outdated surface) are counted
    /// as `skipped`. The distribution rings are fed by [`Self::push`] only,
    /// so a skipped attempt does not add a frame-time sample.
    pub fn record_attempt(&mut self, attempt: &FrameAttempt) {
        self.attempts += 1;
        if attempt.presented {
            self.presented += 1;
        } else if attempt.skip.is_some() {
            self.skipped += 1;
        }
    }

    /// Records a frame attempt together with its phase split (plan 53 §2 M2).
    /// Presented frames feed the phase sums and the 0 / 1 / 2+ tick buckets;
    /// a skipped attempt only increments `skipped`.
    pub fn record_attempt_with_phases(&mut self, attempt: &FrameAttempt, phases: &FramePhases) {
        self.record_attempt(attempt);
        self.telemetry
            .record(attempt.presented, attempt.paused, attempt.ticks, phases);
    }

    /// Phase summary of the frame telemetry since start.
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

    /// Records one frame: `frame_ms` is the wall time since the previous
    /// frame, `cpu_ms` the renderer's frame CPU time (`FrameReport::cpu_ms`).
    pub fn push(&mut self, frame_ms: f32, cpu_ms: f32) {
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

    /// Returns the distribution snapshot when the window is full
    /// (`FRAME_STATS_EVERY` frames) and starts a new window; `None` otherwise.
    pub fn report(&mut self, now: Instant) -> Option<FrameStatsReport> {
        // The window starts at the first `report` call (when the sampler is
        // empty) and is moved to `now` whenever a full window is emitted.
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
        // 100 FPS = 10 ms per frame; 8 frames must take ~70 ms (the first
        // wait pads one budget up front, the remaining 7 slots add 7 budgets).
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
        // Over-budget work: the pacer re-anchors and waits one fresh budget
        // (~5 ms), never bursts catch-up frames (which would be ~0 ms).
        let mut pacer = FramePacer::new();
        pacer.wait(200); // 5 ms budget
        std::thread::sleep(Duration::from_millis(12)); // over budget
        let t = Instant::now();
        pacer.wait(200);
        let waited = t.elapsed();
        assert!(
            waited >= Duration::from_micros(4500) && waited < Duration::from_millis(15),
            "late frame waited {waited:?} (expected one fresh 5 ms budget)"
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
                input_ms: 12.5,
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
    }
}
