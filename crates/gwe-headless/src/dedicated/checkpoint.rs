//! Plan 100A/S2a: periodic world checkpoint scheduling for the dedicated server.
//!
//! A periodic checkpoint rewrites the `--save` slot while the server runs, so an abrupt
//! process loss only rolls the world back by at most one interval (default 60 s). The
//! scheduler enforces the frequency limit: at most one checkpoint attempt per
//! `[server] save_interval_s`, measured from the end of the previous attempt, so a slow or
//! failing write never queues a burst of extra saves. The server runs one checkpoint at a
//! time (synchronous on the tick thread), and a checkpoint never starts once the server has
//! left [`ServerState::Running`](super::lifecycle::ServerState::Running).

use std::time::{Duration, Instant};

/// Counters of periodic checkpoints (diagnostics and the final summary).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CheckpointStats {
    /// Configured interval in seconds (`0` = disabled).
    pub interval_s: u32,
    /// `true` when periodic checkpoints are active (`--save` slot present and interval > 0).
    pub enabled: bool,
    /// Checkpoint attempts started.
    pub attempts: u64,
    /// Checkpoints written successfully.
    pub written: u64,
    /// Failed checkpoint attempts (the previous slot file stays intact).
    pub failures: u64,
    /// Tick of the last successfully written checkpoint.
    pub last_tick: Option<u64>,
    /// Duration of the last attempt, milliseconds.
    pub last_duration_ms: f64,
    /// Longest attempt, milliseconds.
    pub max_duration_ms: f64,
    /// Error of the last failed attempt.
    pub last_error: Option<String>,
}

/// Frequency/timing state of periodic checkpoints (owned by the dedicated server).
pub(super) struct CheckpointScheduler {
    interval: Option<Duration>,
    next_due: Option<Instant>,
    stats: CheckpointStats,
}

impl CheckpointScheduler {
    /// Creates a scheduler due first `interval_s` after `now`; `enabled == false` (no `--save`
    /// slot) or `interval_s == 0` disables periodic checkpoints.
    pub(super) fn new(interval_s: u32, enabled: bool, now: Instant) -> Self {
        let active = enabled && interval_s > 0;
        let interval = active.then(|| Duration::from_secs(u64::from(interval_s)));
        Self {
            interval,
            next_due: interval.map(|interval| now + interval),
            stats: CheckpointStats {
                interval_s,
                enabled: active,
                ..CheckpointStats::default()
            },
        }
    }

    /// `true` when a checkpoint is due at `now` (frequency limit reached).
    pub(super) fn due(&self, now: Instant) -> bool {
        self.next_due.is_some_and(|next| now >= next)
    }

    /// Records a completed checkpoint and schedules the next attempt one full interval after
    /// its completion (a slow write does not immediately trigger another checkpoint).
    pub(super) fn record_success(&mut self, completed: Instant, tick: u64, duration_ms: f64) {
        self.stats.attempts += 1;
        self.stats.written += 1;
        self.stats.last_tick = Some(tick);
        self.record_duration(duration_ms);
        self.stats.last_error = None;
        self.next_due = self.interval.map(|interval| completed + interval);
    }

    /// Records a failed attempt with the same backoff as a successful write (no retry burst).
    pub(super) fn record_failure(&mut self, completed: Instant, duration_ms: f64, error: String) {
        self.stats.attempts += 1;
        self.stats.failures += 1;
        self.record_duration(duration_ms);
        self.stats.last_error = Some(error);
        self.next_due = self.interval.map(|interval| completed + interval);
    }

    fn record_duration(&mut self, duration_ms: f64) {
        self.stats.last_duration_ms = duration_ms;
        if duration_ms > self.stats.max_duration_ms {
            self.stats.max_duration_ms = duration_ms;
        }
    }

    pub(super) fn stats(&self) -> CheckpointStats {
        self.stats.clone()
    }
}
