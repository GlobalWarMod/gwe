//! Lightweight thread-safe profiler accumulating timings per named scope.
//!
//! **Legacy:** this mutex-per-sample profiler is superseded by the `gwe-profiler` crate
//! (zero-cost zones, per-thread buffers, p50/p95, GPU pass timings, Tracy backend). Keep using
//! `gwe_profiler::zone!`/`frame_mark!` for new instrumentation; this module stays for existing
//! callers and unit tests.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Accumulated timing statistics for one profiled name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// Number of recorded samples.
    pub count: u64,
    /// Sum of all samples in nanoseconds.
    pub total_ns: u128,
    /// Shortest sample in nanoseconds.
    pub min_ns: u64,
    /// Longest sample in nanoseconds.
    pub max_ns: u64,
    /// Most recent sample in nanoseconds.
    pub last_ns: u64,
}

impl Stat {
    /// Mean sample duration in nanoseconds (`0` when no samples).
    pub fn avg_ns(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total_ns as f64 / self.count as f64
        }
    }

    /// Mean sample duration as a [`Duration`].
    pub fn avg(&self) -> Duration {
        Duration::from_nanos(self.avg_ns() as u64)
    }

    /// Most recent sample as a [`Duration`].
    pub fn last(&self) -> Duration {
        Duration::from_nanos(self.last_ns)
    }

    /// Longest sample as a [`Duration`].
    pub fn max(&self) -> Duration {
        Duration::from_nanos(self.max_ns)
    }

    /// Shortest sample as a [`Duration`].
    pub fn min(&self) -> Duration {
        Duration::from_nanos(self.min_ns)
    }

    fn record(&mut self, nanos: u64) {
        if self.count == 0 {
            self.min_ns = nanos;
            self.max_ns = nanos;
        } else {
            self.min_ns = self.min_ns.min(nanos);
            self.max_ns = self.max_ns.max(nanos);
        }
        self.count += 1;
        self.total_ns += nanos as u128;
        self.last_ns = nanos;
    }
}

/// Thread-safe profiler collecting `last`/`avg`/`min`/`max` timings per name.
///
/// The profiler only tracks aggregate counters; it does not trace or emit events. For tracing
/// use the platform/GPU profiler (Tracy) instead.
#[derive(Debug, Default)]
pub struct Profiler {
    stats: Mutex<BTreeMap<&'static str, Stat>>,
}

impl Profiler {
    /// Creates an empty profiler.
    pub fn new() -> Self {
        Self {
            stats: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<&'static str, Stat>> {
        self.stats.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records a duration under `name`.
    pub fn record(&self, name: &'static str, duration: Duration) {
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        self.lock().entry(name).or_default().record(nanos);
    }

    /// Starts a scoped timer that records into this profiler on drop.
    pub fn start(&self, name: &'static str) -> ScopeTimer<'_> {
        ScopeTimer {
            profiler: self,
            name,
            start: Instant::now(),
        }
    }

    /// Returns the statistics for `name`, if it was ever recorded.
    pub fn get(&self, name: &str) -> Option<Stat> {
        self.lock().get(name).copied()
    }

    /// Returns an ordered snapshot of all recorded statistics.
    pub fn snapshot(&self) -> BTreeMap<&'static str, Stat> {
        self.lock().clone()
    }

    /// Clears all statistics.
    pub fn clear(&self) {
        self.lock().clear();
    }
}

/// RAII timer recording its lifetime into a [`Profiler`] on drop.
#[derive(Debug)]
pub struct ScopeTimer<'a> {
    profiler: &'a Profiler,
    name: &'static str,
    start: Instant,
}

impl ScopeTimer<'_> {
    /// Time elapsed since the timer was started.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

impl Drop for ScopeTimer<'_> {
    fn drop(&mut self) {
        self.profiler.record(self.name, self.start.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn records_last_avg_min_max() {
        let profiler = Profiler::new();
        profiler.record("sys", Duration::from_micros(100));
        profiler.record("sys", Duration::from_micros(300));
        profiler.record("sys", Duration::from_micros(200));
        let stat = profiler.get("sys").unwrap();
        assert_eq!(stat.count, 3);
        assert_eq!(stat.last(), Duration::from_micros(200));
        assert_eq!(stat.min(), Duration::from_micros(100));
        assert_eq!(stat.max(), Duration::from_micros(300));
        assert!((stat.avg() - Duration::from_micros(200)).as_nanos() < 2);
        assert_eq!(stat.total_ns, 600_000);
        assert!(profiler.get("missing").is_none());
    }

    #[test]
    fn scope_timer_records_on_drop() {
        let profiler = Profiler::new();
        {
            let timer = profiler.start("scope");
            thread::sleep(Duration::from_millis(2));
            assert!(timer.elapsed() >= Duration::from_millis(2));
            assert!(profiler.get("scope").is_none(), "must record only on drop");
        }
        let stat = profiler.get("scope").unwrap();
        assert_eq!(stat.count, 1);
        assert!(stat.last() >= Duration::from_millis(2));
        assert_eq!(stat.min(), stat.max());
    }

    #[test]
    fn nested_scopes_are_independent() {
        let profiler = Profiler::new();
        {
            let _outer = profiler.start("outer");
            {
                let _inner = profiler.start("inner");
            }
        }
        let snapshot = profiler.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot["inner"].count, 1);
        assert_eq!(snapshot["outer"].count, 1);
        assert!(snapshot["outer"].last_ns >= snapshot["inner"].last_ns);
    }

    #[test]
    fn concurrent_recording_is_lossless() {
        const THREADS: usize = 4;
        const PER_THREAD: usize = 250;
        let profiler = Arc::new(Profiler::new());
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let profiler = Arc::clone(&profiler);
            handles.push(thread::spawn(move || {
                for i in 0..PER_THREAD {
                    let _timer = profiler.start("work");
                    profiler.record("counted", Duration::from_nanos(i as u64 + 1));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(profiler.get("counted").unwrap().count, (THREADS * PER_THREAD) as u64);
        assert_eq!(profiler.get("work").unwrap().count, (THREADS * PER_THREAD) as u64);
    }

    #[test]
    fn clear_removes_all_stats() {
        let profiler = Profiler::new();
        profiler.record("a", Duration::from_nanos(5));
        assert_eq!(profiler.snapshot().len(), 1);
        profiler.clear();
        assert!(profiler.snapshot().is_empty());
        assert!(profiler.get("a").is_none());
    }
}
