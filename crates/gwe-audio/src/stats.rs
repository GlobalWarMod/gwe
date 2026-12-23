//! Lock-free audio callback timing counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Counters filled from the audio callback (relaxed atomics only, no locks).
#[derive(Debug, Default)]
pub struct CallbackStats {
    callbacks: AtomicU64,
    frames: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
    overruns: AtomicU64,
}

impl CallbackStats {
    /// Creates zeroed counters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one audio callback: `frames` output frames rendered in `elapsed`,
    /// where `buffer_duration` is the real-time duration those frames represent.
    ///
    /// A callback that takes longer than `buffer_duration` is counted as an overrun
    /// (the audio thread cannot keep up with the device).
    pub fn record(&self, frames: usize, elapsed: Duration, buffer_duration: Duration) {
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.frames.fetch_add(frames as u64, Ordering::Relaxed);
        let ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        self.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        if elapsed > buffer_duration {
            self.overruns.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Consistent-enough point-in-time copy of the counters.
    pub fn snapshot(&self) -> CallbackStatsSnapshot {
        CallbackStatsSnapshot {
            callbacks: self.callbacks.load(Ordering::Relaxed),
            frames: self.frames.load(Ordering::Relaxed),
            total_ns: self.total_ns.load(Ordering::Relaxed),
            max_ns: self.max_ns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
        }
    }
}

/// Point-in-time copy of [`CallbackStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallbackStatsSnapshot {
    /// Number of recorded callbacks.
    pub callbacks: u64,
    /// Total number of output frames rendered.
    pub frames: u64,
    /// Total time spent inside callbacks, in nanoseconds.
    pub total_ns: u64,
    /// Longest single callback, in nanoseconds.
    pub max_ns: u64,
    /// Number of callbacks that took longer than their real-time budget.
    pub overruns: u64,
}

impl CallbackStatsSnapshot {
    /// Average callback time in nanoseconds (`0` without callbacks).
    pub fn avg_ns(&self) -> u64 {
        if self.callbacks == 0 {
            0
        } else {
            self.total_ns / self.callbacks
        }
    }

    /// Average callback time in microseconds.
    pub fn avg_us(&self) -> f64 {
        self.avg_ns() as f64 / 1_000.0
    }

    /// Longest callback in microseconds.
    pub fn max_us(&self) -> f64 {
        self.max_ns as f64 / 1_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_callbacks_and_overruns() {
        let stats = CallbackStats::new();
        let buffer = Duration::from_micros(500);
        stats.record(256, Duration::from_micros(100), buffer);
        stats.record(256, Duration::from_micros(300), buffer);
        stats.record(256, Duration::from_micros(900), buffer);

        let snap = stats.snapshot();
        assert_eq!(snap.callbacks, 3);
        assert_eq!(snap.frames, 768);
        assert_eq!(snap.overruns, 1);
        assert_eq!(snap.max_ns, 900_000);
        assert_eq!(snap.avg_ns(), (100_000 + 300_000 + 900_000) / 3);
        assert!((snap.avg_us() - 433.333).abs() < 1.0);
        assert!((snap.max_us() - 900.0).abs() < 1e-9);
    }

    #[test]
    fn empty_snapshot_is_zeroed() {
        let snap = CallbackStats::new().snapshot();
        assert_eq!(snap, CallbackStatsSnapshot::default());
        assert_eq!(snap.avg_ns(), 0);
        assert_eq!(snap.avg_us(), 0.0);
        assert_eq!(snap.max_us(), 0.0);
    }
}
