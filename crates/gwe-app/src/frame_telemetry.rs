//! Frame-interval telemetry (plan 53 §2 M2 items 1–2): the CPU time split of
//! one presented frame between presents and the grouping of frames by the
//! number of simulation ticks they executed (0 / 1 / 2+).
//!
//! The windowed loop records one `FrameAttempt` (attempt number, present
//! outcome, tick range, snapshot, input timestamp — `frame_pace`) plus a
//! `FramePhases` per presented frame. `FrameStats` (in `frame_pace`) owns a
//! [`FrameTelemetry`] since start: distribution windows reset separately,
//! the phase averages are reported once at exit by `telemetry_line()`.
//!
//! `encode_ms`, `submit_ms` and `present_ms` come from `FrameReport`;
//! `pre_acquire_ms` is all work before `acquire_frame` (simulation, cull,
//! animation, Lua, save, net — the fine split is in the profiler zones),
//! `autosave_ms` its in-frame autosave poll part and `limiter_ms` the
//! `r_fps_cap` wait after present. Skipped acquire attempts are counted but
//! never enter the phase sums or the frame-time distribution.

/// CPU time split of one presented frame between presents (ms).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FramePhases {
    pub pre_acquire_ms: f64,
    pub acquire_ms: f64,
    pub encode_ms: f64,
    pub submit_ms: f64,
    pub present_ms: f64,
    pub limiter_ms: f64,
    pub autosave_ms: f64,
}

fn clean_ms(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PhaseSums {
    frames: u32,
    pre_acquire: f64,
    acquire: f64,
    encode: f64,
    submit: f64,
    present: f64,
    limiter: f64,
    autosave: f64,
}

impl PhaseSums {
    fn add(&mut self, p: &FramePhases) {
        self.frames += 1;
        self.pre_acquire += clean_ms(p.pre_acquire_ms);
        self.acquire += clean_ms(p.acquire_ms);
        self.encode += clean_ms(p.encode_ms);
        self.submit += clean_ms(p.submit_ms);
        self.present += clean_ms(p.present_ms);
        self.limiter += clean_ms(p.limiter_ms);
        self.autosave += clean_ms(p.autosave_ms);
    }

    fn avg(&self) -> FramePhases {
        let n = self.frames.max(1) as f64;
        FramePhases {
            pre_acquire_ms: self.pre_acquire / n,
            acquire_ms: self.acquire / n,
            encode_ms: self.encode / n,
            submit_ms: self.submit / n,
            present_ms: self.present / n,
            limiter_ms: self.limiter / n,
            autosave_ms: self.autosave / n,
        }
    }
}

/// Phase summary of the frame telemetry window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameTelemetrySummary {
    pub presented: u32,
    pub skipped: u32,
    pub paused: u32,
    /// Presented frames in the 0 / 1 / 2+ simulation-tick groups.
    pub ticks: [u32; 3],
    pub all: FramePhases,
    pub by_ticks: [FramePhases; 3],
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FrameTelemetry {
    presented: u32,
    skipped: u32,
    paused: u32,
    ticks: [u32; 3],
    groups: [PhaseSums; 3],
    all: PhaseSums,
}

impl FrameTelemetry {
    /// Records one presented frame with its phase split (plan 62 M1): every
    /// attempt goes through the same completion path, skipped ones only
    /// increment [`FrameTelemetrySummary::skipped`].
    pub(crate) fn record_presented(&mut self, paused: bool, ticks: u32, phases: &FramePhases) {
        self.presented += 1;
        if paused {
            self.paused += 1;
        }
        let group = (ticks as usize).min(2);
        self.ticks[group] += 1;
        self.groups[group].add(phases);
        self.all.add(phases);
    }

    /// Records one attempt that did not present (missed acquire / outdated
    /// surface / interrupted present, plan 62 M1). Skipped attempts are part
    /// of the same series as presented ones.
    pub(crate) fn record_skipped(&mut self) {
        self.skipped += 1;
    }

    #[cfg(test)]
    pub(crate) fn record(&mut self, presented: bool, paused: bool, ticks: u32, phases: &FramePhases) {
        if !presented {
            self.record_skipped();
            return;
        }
        self.record_presented(paused, ticks, phases);
    }

    pub(crate) fn summary(&self) -> FrameTelemetrySummary {
        FrameTelemetrySummary {
            presented: self.presented,
            skipped: self.skipped,
            paused: self.paused,
            ticks: self.ticks,
            all: self.all.avg(),
            by_ticks: [
                self.groups[0].avg(),
                self.groups[1].avg(),
                self.groups[2].avg(),
            ],
        }
    }
}

/// Compact one-line form of one phase average (`pre 1.000 acq ...`).
pub(crate) fn fmt_phases(p: &FramePhases) -> String {
    format!(
        "pre {:.3} acq {:.3} enc {:.3} sub {:.3} pres {:.3} lim {:.3} auto {:.3}",
        p.pre_acquire_ms,
        p.acquire_ms,
        p.encode_ms,
        p.submit_ms,
        p.present_ms,
        p.limiter_ms,
        p.autosave_ms
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_pace::{FrameAttempt, FrameStats, GpuTimingSource, SkipReason};
    use std::time::{Duration, Instant};

    fn phases(pre: f64, acq: f64, enc: f64, sub: f64, pres: f64, lim: f64, auto: f64) -> FramePhases {
        FramePhases {
            pre_acquire_ms: pre,
            acquire_ms: acq,
            encode_ms: enc,
            submit_ms: sub,
            present_ms: pres,
            limiter_ms: lim,
            autosave_ms: auto,
        }
    }

    fn attempt_of(ticks: u32, presented: bool, skip: Option<SkipReason>) -> FrameAttempt {
        FrameAttempt {
            attempt: 1,
            presented,
            rendered: presented,
            skip,
            paused: false,
            ticks,
            tick_start: 0,
            tick_end: u64::from(ticks),
            snapshot: None,
            gpu_source: GpuTimingSource::None,
            input_arrived_ms: None,
            input_consumed_ms: None,
        }
    }

    #[test]
    fn telemetry_groups_frames_by_ticks_and_splits_phases() {
        let mut stats = FrameStats::new();
        // 0 ticks (paused), 1 tick, 2 ticks and 5 ticks (2+ group), plus one
        // skipped acquire attempt (not a sample).
        let mut zero = attempt_of(0, true, None);
        zero.paused = true;
        let one = attempt_of(1, true, None);
        let two = attempt_of(2, true, None);
        let five = attempt_of(5, true, None);
        let skipped = attempt_of(0, false, Some(SkipReason::AcquireUnavailable));
        stats.record_attempt_with_phases(&zero, &phases(1.0, 2.0, 0.5, 0.25, 0.1, 3.0, 0.4));
        stats.record_attempt_with_phases(&one, &phases(2.0, 2.0, 0.5, 0.25, 0.1, 0.0, 0.0));
        stats.record_attempt_with_phases(&two, &phases(4.0, 2.0, 1.0, 0.5, 0.2, 0.0, 0.0));
        stats.record_attempt_with_phases(&five, &phases(6.0, 2.0, 1.0, 0.5, 0.2, 0.0, 0.0));
        stats.record_attempt_with_phases(&skipped, &FramePhases::default());
        let s = stats.telemetry_summary();
        assert_eq!(s.presented, 4);
        assert_eq!(s.skipped, 1);
        assert_eq!(s.paused, 1);
        assert_eq!(s.ticks, [1, 1, 2], "0, 1 and 2+ tick groups");
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(s.all.pre_acquire_ms, 13.0 / 4.0));
        assert!(close(s.all.acquire_ms, 2.0));
        assert!(close(s.all.encode_ms, 3.0 / 4.0));
        assert!(close(s.all.submit_ms, 1.5 / 4.0));
        assert!(close(s.all.present_ms, 0.6 / 4.0));
        assert!(close(s.all.limiter_ms, 3.0 / 4.0));
        assert!(close(s.all.autosave_ms, 0.4 / 4.0));
        // Group 0: one frame (paused); group 1: one frame; group 2+: two
        // frames (2 and 5 ticks) averaged.
        assert!(close(s.by_ticks[0].pre_acquire_ms, 1.0));
        assert!(close(s.by_ticks[0].limiter_ms, 3.0));
        assert!(close(s.by_ticks[1].pre_acquire_ms, 2.0));
        assert!(close(s.by_ticks[2].pre_acquire_ms, 5.0));
        assert!(close(s.by_ticks[2].encode_ms, 1.0));
        assert!(close(s.by_ticks[2].submit_ms, 0.5));
        assert!(close(s.by_ticks[2].present_ms, 0.2));
        let line = stats.telemetry_line().expect("line");
        assert!(line.contains("presented 4 skipped 1 paused 1"), "{line}");
        assert!(line.contains("ticks 0/1/2+ 1/1/2"), "{line}");
        assert!(line.contains("all:"), "{line}");
        assert!(line.contains("0t:"), "{line}");
        assert!(line.contains("2+t:"), "{line}");
        // Telemetry itself never feeds the frame-time distribution.
        let after = stats.telemetry_summary();
        assert_eq!(after.presented, 4);
        assert_eq!(after.skipped, 1);
        // Distribution windows reset independently of the phase telemetry:
        // top up to the 300-frame window and report once.
        for _ in 0..crate::frame_pace::FRAME_STATS_EVERY {
            stats.record_attempt_with_phases(&attempt_of(0, true, None), &FramePhases::default());
            stats.push(10.0, 1.0);
        }
        let _ = stats.report(Instant::now() + Duration::from_secs(1)).expect("window");
        // Since-start averages survive the distribution reset: 4 + 300 frames.
        let since_start = stats.telemetry_summary();
        assert_eq!(since_start.presented, 4 + crate::frame_pace::FRAME_STATS_EVERY);
        assert_eq!(since_start.skipped, 1);
        assert!(stats.telemetry_line().is_some());
    }
}
