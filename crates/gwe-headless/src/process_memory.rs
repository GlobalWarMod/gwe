/// Current process resident set size in KiB (Windows `GetProcessMemoryInfo`, Linux
/// `/proc/self/status`, `None` elsewhere).
#[cfg(windows)]
fn memory_kb(peak: bool) -> Option<u64> {
    use std::ffi::c_void;
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
    }
    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    // SAFETY: stack-allocated counter struct with its `cb` size filled in; the pseudo
    // handle needs no closing and the call only writes into the provided buffer.
    unsafe {
        let mut counters = std::mem::zeroed::<ProcessMemoryCounters>();
        counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb);
        if ok != 0 {
            Some(
                ((if peak {
                    counters.peak_working_set_size
                } else {
                    counters.working_set_size
                }) / 1024) as u64,
            )
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn memory_kb(peak: bool) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(if peak { "VmHWM:" } else { "VmRSS:" }) {
            return rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse::<u64>().ok());
        }
    }
    None
}

#[cfg(not(any(windows, target_os = "linux")))]
fn memory_kb(_peak: bool) -> Option<u64> {
    None
}

pub fn process_rss_kb() -> Option<u64> {
    memory_kb(false)
}

/// High water mark since process start. Run each comparison in a fresh process.
#[allow(dead_code)]
pub fn peak_rss_kb() -> Option<u64> {
    memory_kb(true)
}
