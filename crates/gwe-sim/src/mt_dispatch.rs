//! Context switches of the thread executing tick_inner. No system logger or
//! priority changes. ReadThreadProfilingData returns a *set* of reasons since
//! the last read, not individual event timestamps or time off CPU.

use std::collections::VecDeque;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::{
    Performance::HardwareCounterProfiling::{
        DisableThreadProfiling, EnableThreadProfiling, QueryThreadProfiling,
        ReadThreadProfilingData, PERFORMANCE_DATA,
    },
    SystemServices::{READ_THREAD_PROFILING_FLAG_DISPATCHING, THREAD_PROFILING_FLAG_DISPATCH},
    Threading::GetCurrentThread,
};

struct Profile(HANDLE);

impl Drop for Profile {
    fn drop(&mut self) {
        // SAFETY: this is our own successfully enabled profile, released once.
        unsafe { DisableThreadProfiling(self.0) };
    }
}

impl Profile {
    fn read(&self) -> Option<PERFORMANCE_DATA> {
        // SAFETY: integer-only SDK struct, initialized per PERFORMANCE_DATA v1.
        let mut data: PERFORMANCE_DATA = unsafe { std::mem::zeroed() };
        data.Size = std::mem::size_of::<PERFORMANCE_DATA>() as u16;
        data.Version = 1;
        // SAFETY: the profile outlives the read and data is writable.
        let rc = unsafe {
            ReadThreadProfilingData(self.0, READ_THREAD_PROFILING_FLAG_DISPATCHING, &mut data)
        };
        (rc == 0).then_some(data)
    }
}

pub(super) struct Scope(Profile, PERFORMANCE_DATA, u64);

impl Scope {
    // Reading the dispatch bitmap can consume reasons. Preserve them
    // for the original per-tick report even if a branch read fails.
    fn mark(&mut self) -> Option<PERFORMANCE_DATA> {
        let data = self.0.read()?;
        self.2 |= data.WaitReasonBitMap;
        Some(data)
    }

    pub(super) fn measure(&mut self, run: impl FnOnce()) -> Option<(u32, u64)> {
        let start = self.mark();
        run();
        let end = self.mark()?;
        Some((end.ContextSwitchCount.wrapping_sub(start?.ContextSwitchCount), end.WaitReasonBitMap))
    }

    pub(super) fn begin() -> Option<Self> {
        let mut active = 0;
        let mut handle = std::ptr::null_mut();
        // SAFETY: only the current thread is targeted, both outputs are valid.
        // Leave an existing profiler untouched, including in a nested tick.
        unsafe {
            let thread = GetCurrentThread();
            if QueryThreadProfiling(thread, &mut active) != 0
                || active != 0
                || EnableThreadProfiling(thread, THREAD_PROFILING_FLAG_DISPATCH, 0, &mut handle)
                    != 0
            {
                return None;
            }
        }
        let profile = Profile(handle);
        let start = profile.read()?;
        Some(Self(profile, start, 0))
    }
}

#[derive(Default)]
pub(super) struct History(VecDeque<Row>);

struct Row {
    tick: u64,
    ns: u64,
    switches: u32,
    reasons: u64,
    cycles: u64,
}

impl History {
    pub(super) fn finish(&mut self, scope: Scope, tick: u64, ns: u64) {
        let Some(end) = scope.0.read() else { return };
        let start = scope.1;
        if self.0.len() == 4096 {
            self.0.pop_front();
        }
        self.0.push_back(Row {
            tick,
            ns,
            switches: end
                .ContextSwitchCount
                .wrapping_sub(start.ContextSwitchCount),
            reasons: end.WaitReasonBitMap | scope.2,
            cycles: end.CycleTime.wrapping_sub(start.CycleTime),
        });
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

impl Drop for History {
    fn drop(&mut self) {
        use std::io::Write;
        if self.0.is_empty() || std::thread::panicking() {
            return;
        }
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        for r in &self.0 {
            let _ = writeln!(
                out,
                "sim dispatch: tick={} sim_ns={} switches={} reasons={:#x} cycles={}",
                r.tick, r.ns, r.switches, r.reasons, r.cycles
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_tick_does_not_read_or_release_an_existing_profile() {
        let Some(outer) = Scope::begin() else { return };
        assert!(Scope::begin().is_none());
        let mut history = History::default();
        history.finish(outer, 19, 456);
        assert_eq!(history.0.len(), 1);
        assert_eq!(history.0[0].tick, 19);
        history.clear();
        assert!(Scope::begin().is_some());
    }
}
