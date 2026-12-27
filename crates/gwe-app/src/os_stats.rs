//! OS process statistics for the statistics overlay (`FrameSample` process
//! fields): RSS / private commit / peak working set, process CPU % and the OS
//! thread count.
//!
//! Sampling is throttled ([`SAMPLE_INTERVAL_SECS`]). Windows thread counts
//! are fetched asynchronously on demand and have their own timestamp.
//!
//! * Windows: `GetProcessMemoryInfo` (working set, page file = private commit,
//!   peak working set), `GetProcessTimes` (kernel + user CPU time),
//!   `PROCESSENTRY32W.cntThreads` from a worker's process snapshot.
//! * Linux: `/proc/self/status` (`VmRSS`, `VmHWM`, `VmData`, `Threads`),
//!   `/proc/self/stat` (utime + stime) and the clock-tick rate from
//!   `/proc/self/auxv` (`AT_CLKTCK`, 100 Hz when the file is unavailable).
//! * Other platforms: no counters; every field is flagged unavailable.
//!
//! Availability is reported per field and never inferred from a counter
//! value: a real zero counter is still available, a missing one is flagged
//! unavailable (and its value is reported as `0` only next to the flag).
//!
//! `cpu_pct` is the delta of the process CPU time over the wall time between
//! two samples in percent of ONE core: a busy multi-threaded process can
//! exceed 100 % (e.g. 400 % on four busy threads) — documented in
//! `docs/console.md`. The upper bound is one full core per logical CPU.

// Part of the sampler API is exercised by tests only.
#![allow(dead_code)]

#[cfg(any(windows, test))]
mod thread_count;

/// Minimum interval between two OS samples in seconds.
pub const SAMPLE_INTERVAL_SECS: f64 = 0.25;

/// Process-level counters shown in the statistics overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessStats {
    /// Resident set size (working set) in MB.
    pub rss_mb: f32,
    /// Private commit (Windows page file usage) / `VmData` (Linux) in MB.
    pub private_mb: f32,
    /// Peak working set in MB.
    pub peak_mb: f32,
    /// Process CPU usage in percent of one core (can exceed 100, up to one
    /// full core per logical CPU).
    pub cpu_pct: f32,
    /// OS thread count of the process.
    pub threads: u32,
    /// `true` when the OS memory counters were actually read; `false` means
    /// the fields above are not measurements (never reported as zero).
    pub available: bool,
    /// `true` when [`ProcessStats::rss_mb`] is a real counter.
    pub rss_available: bool,
    /// `true` when [`ProcessStats::private_mb`] is a real counter.
    pub private_available: bool,
    /// `true` when [`ProcessStats::peak_mb`] is a real counter.
    pub peak_available: bool,
    /// `true` when [`ProcessStats::cpu_pct`] is a real counter.
    pub cpu_available: bool,
    /// `true` when [`ProcessStats::threads`] is a real counter.
    pub threads_available: bool,
    /// Time of the thread query, independent of CPU/memory on Windows.
    pub threads_sampled_secs: Option<f64>,
    /// Monotonic clock (`now_secs`) of the read.
    pub sampled_secs: f64,
    /// Counter source (`"unavailable"` on unsupported platforms).
    pub source: &'static str,
}

/// Source label of the OS counters on the running platform (plan 63 M2:
/// every reported value names where it comes from).
pub const OS_SOURCE: &str = if cfg!(windows) {
    "Win32 GetProcessMemoryInfo/GetProcessTimes/Toolhelp32"
} else if cfg!(target_os = "linux") {
    "/proc/self/status (VmRSS, VmHWM, VmData) + /proc/self/stat"
} else {
    "unavailable"
};

/// Raw sample of the OS counters: every counter is `Option` so a counter the
/// source did not provide stays distinguishable from a real zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Raw {
    rss_bytes: Option<u64>,
    private_bytes: Option<u64>,
    peak_bytes: Option<u64>,
    cpu_secs: Option<f64>,
    threads: Option<u32>,
}

const MB_BYTES: f64 = 1024.0 * 1024.0;

/// Upper bound of the process CPU percentage: one full core per logical CPU
/// (the old fixed 6 400 % cap was wrong on hosts with more than 64 CPUs).
fn cpu_ceiling_pct(logical_cpus: usize) -> f64 {
    logical_cpus.max(1) as f64 * 100.0
}

/// Logical processor count of the host (at least one).
fn logical_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

/// CPU percentage from one counter delta, clamped to the host ceiling.
fn cpu_pct_since(
    prev: Option<(f64, f64)>,
    cpu_secs: f64,
    now_secs: f64,
    logical_cpus: usize,
) -> f32 {
    match prev {
        Some((prev_cpu, prev_wall)) if now_secs > prev_wall => {
            let d_cpu = (cpu_secs - prev_cpu).max(0.0);
            let d_wall = now_secs - prev_wall;
            (d_cpu / d_wall * 100.0).clamp(0.0, cpu_ceiling_pct(logical_cpus)) as f32
        }
        _ => 0.0,
    }
}

fn megabytes(bytes: Option<u64>) -> f32 {
    bytes
        .map(|bytes| (bytes as f64 / MB_BYTES) as f32)
        .unwrap_or(0.0)
}

/// Builds the reported counters from a raw sample; availability comes from
/// the presence of each counter, never from its value.
fn stats_from_raw(raw: Raw, now_secs: f64, cpu_pct: f32) -> ProcessStats {
    ProcessStats {
        rss_mb: megabytes(raw.rss_bytes),
        private_mb: megabytes(raw.private_bytes),
        peak_mb: megabytes(raw.peak_bytes),
        cpu_pct,
        threads: raw.threads.unwrap_or(0),
        available: raw.rss_bytes.is_some(),
        rss_available: raw.rss_bytes.is_some(),
        private_available: raw.private_bytes.is_some(),
        peak_available: raw.peak_bytes.is_some(),
        cpu_available: raw.cpu_secs.is_some(),
        threads_available: raw.threads.is_some(),
        threads_sampled_secs: raw.threads.map(|_| now_secs),
        sampled_secs: now_secs,
        source: OS_SOURCE,
    }
}

/// Throttled OS process sampler (one per application).
#[derive(Debug, Default)]
pub struct OsStats {
    #[cfg(windows)]
    threads: thread_count::ThreadCount,
    last: ProcessStats,
    last_secs: f64,
    have_sample: bool,
    prev_cpu: Option<(f64, f64)>,
}

impl OsStats {
    /// Fresh sampler (first [`OsStats::sample`] reads the OS immediately).
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the process counters for the frame at `now_secs` (monotonic
    /// seconds). Re-reads the OS at most every [`SAMPLE_INTERVAL_SECS`];
    /// between reads the cached numbers are returned.
    pub fn sample(&mut self, now_secs: f64, want_threads: bool) -> ProcessStats {
        self.sample_with(now_secs, || {
            let _zone = gwe_profiler::zone!("stats/os");
            raw_sample()
        });
        #[cfg(windows)]
        {
            let result = self.threads.sample(now_secs, want_threads, thread_count::read_threads);
            self.last.threads = result.map_or(0, |(count, _)| count);
            self.last.threads_available = result.is_some();
            self.last.threads_sampled_secs = result.map(|(_, stamp)| stamp);
        }
        #[cfg(not(windows))]
        let _ = want_threads; // Linux reads Threads together with RSS.
        self.last
    }

    /// [`OsStats::sample`] with an injected counter source: the throttle is
    /// independent of the host OS counters, so tests can drive it with
    /// synthetic samples and count the reads.
    fn sample_with<R: FnOnce() -> Raw>(&mut self, now_secs: f64, read: R) -> ProcessStats {
        let now = if now_secs.is_finite() {
            now_secs
        } else {
            self.last_secs
        };
        if self.have_sample && now >= self.last_secs && now - self.last_secs < SAMPLE_INTERVAL_SECS {
            return self.last;
        }
        let raw = read();
        let mut cpu_pct = self.last.cpu_pct;
        if let Some(cpu) = raw.cpu_secs {
            cpu_pct = cpu_pct_since(self.prev_cpu, cpu, now, logical_cpu_count());
            self.prev_cpu = Some((cpu, now));
        }
        let stats = stats_from_raw(raw, now, cpu_pct);
        self.last = stats;
        self.last_secs = now;
        self.have_sample = true;
        stats
    }

    /// Last sampled counters without touching the OS.
    pub fn last(&self) -> ProcessStats {
        self.last
    }
}

#[cfg(windows)]
fn raw_sample() -> Raw {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut raw = Raw::default();
    // SAFETY: the pseudo handle needs no closing; every out-pointer is a
    // properly sized stack value and every API is checked for success.
    unsafe {
        let process: HANDLE = GetCurrentProcess();
        let mut mem: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        mem.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(process, &mut mem, mem.cb) != 0 {
            // Availability comes from the successful call, not from a value:
            // a counter reported as zero is still a measurement.
            raw.rss_bytes = Some(mem.WorkingSetSize as u64);
            raw.private_bytes = Some(mem.PagefileUsage as u64);
            raw.peak_bytes = Some(mem.PeakWorkingSetSize as u64);
        }
        let (mut creation, mut exit, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
            (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed());
        if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
            let ft = |f: FILETIME| -> f64 {
                (((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64) as f64
            };
            // FILETIME is in 100 ns units.
            raw.cpu_secs = Some((ft(kernel) + ft(user)) / 1.0e7);
        }
    }
    raw
}

/// Linux `AT_CLKTCK` (the user-space clock-tick rate, `USER_HZ`) from the
/// auxiliary vector: pairs of native-endian words `(type, value)`.
#[cfg(target_os = "linux")]
fn parse_auxv_clock_tick(bytes: &[u8]) -> Option<u64> {
    const AT_CLKTCK: usize = 17;
    let word = std::mem::size_of::<usize>();
    let word_at = |chunk: &[u8]| -> Option<usize> {
        let mut buf = [0u8; std::mem::size_of::<usize>()];
        buf.copy_from_slice(chunk);
        Some(usize::from_ne_bytes(buf))
    };
    for pair in bytes.chunks_exact(word * 2) {
        let key = word_at(&pair[..word])?;
        if key == AT_CLKTCK {
            let value = word_at(&pair[word..])?;
            return (value > 0).then_some(value as u64);
        }
    }
    None
}

/// Clock-tick rate for `/proc/self/stat` CPU fields: from `/proc/self/auxv`
/// where available, the conventional 100 Hz otherwise.
#[cfg(target_os = "linux")]
fn clock_ticks_per_sec() -> u64 {
    std::fs::read("/proc/self/auxv")
        .ok()
        .and_then(|bytes| parse_auxv_clock_tick(&bytes))
        .unwrap_or(100)
}

#[cfg(target_os = "linux")]
fn raw_sample() -> Raw {
    let mut raw = Raw::default();
    const KB: u64 = 1024;
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            let mut parts = line.split_whitespace();
            let key = parts.next().unwrap_or("");
            let Some(value) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
                continue;
            };
            match key {
                "VmRSS:" => raw.rss_bytes = Some(value * KB),
                "VmHWM:" => raw.peak_bytes = Some(value * KB),
                "VmData:" => raw.private_bytes = Some(value * KB),
                "Threads:" => raw.threads = Some(value as u32),
                _ => {}
            }
        }
    }
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
        // utime / stime are fields 14 / 15 after the `(comm)` field.
        if let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            let utime = fields.get(11).and_then(|v| v.parse::<u64>().ok());
            let stime = fields.get(12).and_then(|v| v.parse::<u64>().ok());
            if let (Some(utime), Some(stime)) = (utime, stime) {
                let ticks = clock_ticks_per_sec();
                raw.cpu_secs = Some((utime + stime) as f64 / ticks as f64);
            }
        }
    }
    raw
}

#[cfg(not(any(windows, target_os = "linux")))]
fn raw_sample() -> Raw {
    Raw::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_sane_and_throttled() {
        let mut os = OsStats::new();
        let first = os.sample(10.0, false);
        // Availability is per field: a real counter must be finite, a missing
        // one is flagged unavailable. Nothing here requires a host counter,
        // so the test also passes on the stub / without /proc.
        assert!(first.rss_mb.is_finite() && first.rss_mb >= 0.0, "{first:?}");
        assert!(first.private_mb.is_finite() && first.private_mb >= 0.0, "{first:?}");
        assert!(first.peak_mb.is_finite() && first.peak_mb >= 0.0, "{first:?}");
        assert_eq!(first.available, first.rss_available, "{first:?}");
        if first.rss_available {
            assert!(first.rss_mb > 0.0, "{first:?}");
        }
        if first.peak_available {
            assert!(first.peak_mb > 0.0, "{first:?}");
        }
        if first.cpu_available {
            assert!(first.cpu_pct.is_finite() && first.cpu_pct >= 0.0, "{first:?}");
        }
        if first.threads_available {
            assert!(first.threads >= 1, "at least the test thread: {first:?}");
        }
        // Throttled: a sample inside the interval returns the cached numbers.
        assert_eq!(os.sample(10.1, false), first);
        assert_eq!(os.last(), first);
        // After the interval the counters are refreshed.
        let second = os.sample(10.3, false);
        assert!(second.rss_mb.is_finite());
        assert!(second.cpu_pct.is_finite());
        assert_eq!(second.sampled_secs, 10.3);
    }

    #[test]
    fn throttle_interval_is_checked_with_injected_counters() {
        use std::cell::Cell;
        let reads = Cell::new(0u32);
        let mut os = OsStats::new();
        let full = || Raw {
            rss_bytes: Some(8 * 1024 * 1024),
            private_bytes: Some(16 * 1024 * 1024),
            peak_bytes: Some(32 * 1024 * 1024),
            cpu_secs: Some(5.0),
            threads: Some(4),
        };
        let first = os.sample_with(1.0, || {
            reads.set(reads.get() + 1);
            full()
        });
        assert_eq!(reads.get(), 1);
        assert_eq!(first.rss_mb, 8.0, "{first:?}");
        assert_eq!(first.private_mb, 16.0, "{first:?}");
        assert_eq!(first.peak_mb, 32.0, "{first:?}");
        assert_eq!(first.threads, 4);
        assert!(
            first.available
                && first.rss_available
                && first.private_available
                && first.peak_available
                && first.cpu_available
                && first.threads_available,
            "{first:?}"
        );
        // Inside the interval the counter source is not even called.
        let cached = os.sample_with(1.1, || {
            reads.set(reads.get() + 1);
            Raw::default()
        });
        assert_eq!(cached, first);
        assert_eq!(reads.get(), 1);
        assert_eq!(os.last(), first);
        // At the interval the source is read again; CPU % comes from the delta.
        let second = os.sample_with(1.25, || {
            reads.set(reads.get() + 1);
            Raw {
                cpu_secs: Some(5.5),
                ..full()
            }
        });
        assert_eq!(reads.get(), 2);
        assert!(second.cpu_pct > 0.0 && second.cpu_pct.is_finite(), "{second:?}");
        assert_eq!(second.sampled_secs, 1.25);
        // Non-finite clock reuses the cache without reading the source.
        let nan = os.sample_with(f64::NAN, || {
            reads.set(reads.get() + 1);
            Raw::default()
        });
        assert_eq!(nan, second);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn unavailable_counters_are_flagged_per_field() {
        let mut os = OsStats::new();
        // No source at all (stub platform or missing /proc): every flag false.
        let absent = os.sample_with(2.0, Raw::default);
        assert!(
            !absent.available
                && !absent.rss_available
                && !absent.private_available
                && !absent.peak_available
                && !absent.cpu_available
                && !absent.threads_available,
            "{absent:?}"
        );
        assert_eq!(
            (
                absent.rss_mb,
                absent.private_mb,
                absent.peak_mb,
                absent.cpu_pct,
                absent.threads
            ),
            (0.0, 0.0, 0.0, 0.0, 0)
        );
        // Partial source: only RSS and CPU are read.
        let partial = os.sample_with(2.5, || Raw {
            rss_bytes: Some(4 * 1024 * 1024),
            cpu_secs: Some(1.0),
            ..Raw::default()
        });
        assert!(
            partial.available && partial.rss_available && partial.cpu_available,
            "{partial:?}"
        );
        assert!(
            !partial.private_available && !partial.peak_available && !partial.threads_available,
            "{partial:?}"
        );
        // A real zero counter is still available: presence comes from the
        // read, not from the counter value.
        let zero = os.sample_with(3.0, || Raw {
            rss_bytes: Some(0),
            private_bytes: Some(0),
            peak_bytes: Some(0),
            cpu_secs: Some(1.0),
            threads: Some(0),
        });
        assert!(
            zero.rss_available
                && zero.private_available
                && zero.peak_available
                && zero.cpu_available
                && zero.threads_available,
            "{zero:?}"
        );
        assert_eq!(zero.rss_mb, 0.0);
        assert_eq!(zero.threads, 0);
    }

    #[test]
    fn cpu_ceiling_scales_with_logical_cpu_count() {
        assert_eq!(cpu_ceiling_pct(0), 100.0);
        assert_eq!(cpu_ceiling_pct(4), 400.0);
        assert_eq!(cpu_ceiling_pct(64), 6400.0);
        // More than 64 logical CPUs: the old fixed 6 400 % cap is gone.
        assert_eq!(cpu_ceiling_pct(96), 9600.0);
        // 200 CPU-seconds over 1 wall second on a 128-CPU host: 20 000 %
        // clamped to the per-CPU ceiling (12 800 %), not to 6 400 %.
        assert_eq!(cpu_pct_since(Some((10.0, 1.0)), 210.0, 2.0, 128), 12800.0);
        // On a 4-CPU host the same delta is clamped to 400 %.
        assert_eq!(cpu_pct_since(Some((10.0, 1.0)), 210.0, 2.0, 4), 400.0);
        // Normal delta, backwards wall clock and missing previous sample.
        assert_eq!(cpu_pct_since(Some((10.0, 1.0)), 10.5, 2.0, 8), 50.0);
        assert_eq!(cpu_pct_since(Some((10.0, 2.0)), 10.5, 2.0, 8), 0.0);
        assert_eq!(cpu_pct_since(None, 10.5, 2.0, 8), 0.0);
        // The host's own count always allows at least one core.
        assert!(cpu_ceiling_pct(logical_cpu_count()) >= 100.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_clock_tick_is_read_from_auxv() {
        let word = std::mem::size_of::<usize>();
        let mut bytes = vec![0u8; word * 4];
        let put = |bytes: &mut [u8], index: usize, value: usize| {
            bytes[index * word..(index + 1) * word].copy_from_slice(&value.to_ne_bytes());
        };
        put(&mut bytes, 0, 7);
        put(&mut bytes, 1, 1);
        put(&mut bytes, 2, 17); // AT_CLKTCK
        put(&mut bytes, 3, 250);
        assert_eq!(parse_auxv_clock_tick(&bytes), Some(250));
        assert_eq!(parse_auxv_clock_tick(&[]), None);
        // A truncated trailing pair is ignored, and zero is not a rate.
        let mut zero = vec![0u8; word * 2];
        put(&mut zero, 0, 17);
        assert_eq!(parse_auxv_clock_tick(&zero), None);
    }

    #[test]
    #[cfg(windows)]
    fn toolhelp_result_arrives_without_waiting_for_the_next_cpu_sample() {
        use std::time::{Duration, Instant};
        let mut os = OsStats::new();
        assert!(!os.sample(1.0, false).threads_available);
        let first = os.sample(1.1, true);
        assert!(!first.threads_available && first.threads_sampled_secs.is_none());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let poll = os.sample(1.2, false);
            assert_eq!(poll.sampled_secs, 1.0);
            if poll.threads_available {
                assert!(poll.threads > 0);
                assert!(poll.threads_sampled_secs.unwrap() >= 1.1);
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn non_finite_clock_falls_back_to_last() {
        let mut os = OsStats::new();
        let a = os.sample(1.0, false);
        let b = os.sample(f64::NAN, false);
        assert_eq!(a, b);
    }
}
