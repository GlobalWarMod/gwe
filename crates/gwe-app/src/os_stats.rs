//! OS process statistics for the statistics overlay (`FrameSample` process
//! fields): RSS / private commit / peak working set, process CPU % and the OS
//! thread count.
//!
//! Sampling is throttled ([`SAMPLE_INTERVAL_SECS`]): the counters cost a few
//! syscalls, so the overlay asks at most 4 times a second and reuses the last
//! numbers in between (zero work on the frames in between).
//!
//! * Windows: `GetProcessMemoryInfo` (working set, page file = private commit,
//!   peak working set), `GetProcessTimes` (kernel + user CPU time),
//!   `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD)` (thread count).
//! * Linux: `/proc/self/status` (`VmRSS`, `VmHWM`, `Threads`) and
//!   `/proc/self/stat` (utime + stime at the 100 Hz userspace clock tick).
//! * Other platforms: zeros.
//!
//! `cpu_pct` is the delta of the process CPU time over the wall time between
//! two samples in percent of ONE core: a busy multi-threaded process can
//! exceed 100 % (e.g. 400 % on four busy threads) — documented in
//! `docs/console.md`.

// Part of the sampler API is exercised by tests only.
#![allow(dead_code)]

/// Minimum interval between two OS samples in seconds.
pub const SAMPLE_INTERVAL_SECS: f64 = 0.25;

/// Process-level counters shown in the statistics overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessStats {
    /// Resident set size (working set) in MB.
    pub rss_mb: f32,
    /// Private commit (page file usage) in MB.
    pub private_mb: f32,
    /// Peak working set in MB.
    pub peak_mb: f32,
    /// Process CPU usage in percent of one core (can exceed 100).
    pub cpu_pct: f32,
    /// OS thread count of the process.
    pub threads: u32,
    /// `true` when the OS memory counters were actually read; `false` means
    /// the fields above are not measurements (never reported as zero).
    pub available: bool,
    /// `true` when [`ProcessStats::peak_mb`] is a real counter.
    pub peak_available: bool,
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

/// Raw sample of the OS counters (`bytes`, CPU seconds, threads).
#[derive(Clone, Copy, Debug, Default)]
struct Raw {
    rss_bytes: u64,
    private_bytes: u64,
    peak_bytes: u64,
    cpu_secs: Option<f64>,
    threads: u32,
    available: bool,
    peak_available: bool,
}

/// Throttled OS process sampler (one per application).
#[derive(Clone, Debug, Default)]
pub struct OsStats {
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
    pub fn sample(&mut self, now_secs: f64) -> ProcessStats {
        let now = if now_secs.is_finite() {
            now_secs
        } else {
            self.last_secs
        };
        if self.have_sample && now >= self.last_secs && now - self.last_secs < SAMPLE_INTERVAL_SECS {
            return self.last;
        }
        let raw = raw_sample();
        const MB: f64 = 1024.0 * 1024.0;
        let mut cpu_pct = self.last.cpu_pct;
        if let Some(cpu) = raw.cpu_secs {
            match self.prev_cpu {
                Some((prev_cpu, prev_wall)) if now > prev_wall => {
                    let d_cpu = (cpu - prev_cpu).max(0.0);
                    let d_wall = now - prev_wall;
                    cpu_pct = (d_cpu / d_wall * 100.0).clamp(0.0, 6400.0) as f32;
                }
                Some(_) => cpu_pct = 0.0,
                None => cpu_pct = 0.0,
            }
            self.prev_cpu = Some((cpu, now));
        }
        let stats = ProcessStats {
            rss_mb: (raw.rss_bytes as f64 / MB) as f32,
            private_mb: (raw.private_bytes as f64 / MB) as f32,
            peak_mb: (raw.peak_bytes as f64 / MB) as f32,
            cpu_pct,
            threads: raw.threads,
            available: raw.available,
            peak_available: raw.peak_available,
            sampled_secs: now,
            source: OS_SOURCE,
        };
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
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, THREADENTRY32, TH32CS_SNAPTHREAD,
    };
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes};

    let mut raw = Raw::default();
    // SAFETY: the pseudo handle needs no closing; every out-pointer is a
    // properly sized stack value and every API is checked for success.
    unsafe {
        let process: HANDLE = GetCurrentProcess();
        let mut mem: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        mem.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(process, &mut mem, mem.cb) != 0 {
            raw.rss_bytes = mem.WorkingSetSize as u64;
            raw.private_bytes = mem.PagefileUsage as u64;
            raw.peak_bytes = mem.PeakWorkingSetSize as u64;
            raw.available = true;
            raw.peak_available = mem.PeakWorkingSetSize > 0;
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
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if !snapshot.is_null() && snapshot as isize != -1 {
            let pid = GetCurrentProcessId();
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut count = 0u32;
            if Thread32First(snapshot, &mut entry) != 0 {
                loop {
                    if entry.th32OwnerProcessID == pid {
                        count += 1;
                    }
                    if Thread32Next(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            raw.threads = count;
            CloseHandle(snapshot);
        }
    }
    raw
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
                "VmRSS:" => {
                    raw.rss_bytes = value * KB;
                    raw.available = true;
                }
                "VmHWM:" => {
                    raw.peak_bytes = value * KB;
                    raw.peak_available = true;
                }
                "VmData:" => raw.private_bytes = value * KB,
                "Threads:" => raw.threads = value as u32,
                _ => {}
            }
        }
    }
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
        // utime / stime are fields 14 / 15 after the `(comm)` field.
        if let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
            let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
            // Userspace clock tick: 100 Hz (CONFIG_100HZ_USER / CLK_TCK).
            raw.cpu_secs = Some((utime + stime) as f64 / 100.0);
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
        let first = os.sample(10.0);
        assert!(first.rss_mb.is_finite() && first.rss_mb > 0.0, "{first:?}");
        assert!(first.private_mb.is_finite() && first.private_mb >= 0.0, "{first:?}");
        assert!(first.peak_mb >= first.rss_mb - 1.0 || first.peak_mb > 0.0, "{first:?}");
        assert!(first.cpu_pct.is_finite() && first.cpu_pct >= 0.0, "{first:?}");
        assert!(first.threads >= 1, "at least the test thread: {first:?}");
        // Throttled: a sample inside the interval returns the cached numbers.
        assert_eq!(os.sample(10.1), first);
        assert_eq!(os.last(), first);
        // After the interval the counters are refreshed.
        let second = os.sample(10.3);
        assert!(second.rss_mb > 0.0);
        assert!(second.cpu_pct.is_finite());
    }

    #[test]
    fn non_finite_clock_falls_back_to_last() {
        let mut os = OsStats::new();
        let a = os.sample(1.0);
        let b = os.sample(f64::NAN);
        assert_eq!(a, b);
    }
}
