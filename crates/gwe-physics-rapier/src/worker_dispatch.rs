//! Optional Windows measurements inside dense capsule tasks. Never read a
//! profile owned by the coordinator, another profiler or a nested call.
//! A switched interval includes work as well as time off CPU.

use std::{collections::VecDeque, io::Write, time::Instant};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        Performance::HardwareCounterProfiling::{
            DisableThreadProfiling, EnableThreadProfiling, PERFORMANCE_DATA, QueryThreadProfiling,
            ReadThreadProfilingData,
        },
        SystemServices::{READ_THREAD_PROFILING_FLAG_DISPATCHING, THREAD_PROFILING_FLAG_DISPATCH},
        Threading::{GetCurrentThread, GetCurrentThreadId},
    },
};

struct Profile(HANDLE);

impl Drop for Profile {
    fn drop(&mut self) {
        // SAFETY: this task owns a successfully enabled profile.
        unsafe { DisableThreadProfiling(self.0) };
    }
}

impl Profile {
    fn open() -> Option<Self> {
        let mut active = 0;
        let mut handle = std::ptr::null_mut();
        // SAFETY: only the current thread is accessed, with live outputs.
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
        Some(Self(handle))
    }

    fn read(&self) -> Option<PERFORMANCE_DATA> {
        // SAFETY: PERFORMANCE_DATA has only integer fields. Set size and
        // version as required by the SDK before passing the writable record.
        let mut data: PERFORMANCE_DATA = unsafe { std::mem::zeroed() };
        data.Size = std::mem::size_of::<PERFORMANCE_DATA>() as u16;
        data.Version = 1;
        let status = unsafe {
            ReadThreadProfilingData(self.0, READ_THREAD_PROFILING_FLAG_DISPATCHING, &mut data)
        };
        (status == 0).then_some(data)
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Sample {
    tid: u32,
    worker: Option<usize>,
    switches: u32,
    reasons: u64,
    preempted: u32,
    quantum: u32,
    interrupted: u32,
    flagged: u32,
    max_ns: u64,
    clean_ns: u64,
}

impl Sample {
    fn observe(&mut self, switches: u32, reasons: u64, span: u64) {
        // Count intervals, not events. A reason may repeat, several
        // reasons can share a read and a switch need not have a reason.
        self.reasons |= reasons;
        self.quantum += ((reasons >> 30) & 1) as u32;
        self.interrupted += ((reasons >> 31) & 1) as u32;
        self.preempted += ((reasons >> 32) & 1) as u32;
        if switches != 0 {
            self.flagged += 1;
            self.max_ns = self.max_ns.max(span);
        } else if reasons == 0 {
            self.clean_ns = self.clean_ns.max(span);
        }
    }

    pub(super) fn measure(&mut self, len: usize, mut run: impl FnMut(std::ops::Range<usize>)) {
        *self = Self::default();
        let Some(profile) = Profile::open() else {
            return run(0..len);
        };
        let mut prev = Instant::now();
        let Some(first) = profile.read() else {
            return run(0..len);
        };
        let mut data = Self::default();
        let mut count = first.ContextSwitchCount;
        for start in (0..len).step_by(8) {
            let end = (start + 8).min(len);
            run(start..end);
            let before = Instant::now();
            let Some(current) = profile.read() else {
                // Invalidate the whole sample, but complete every row once.
                return run(end..len);
            };
            let span = prev.elapsed().as_nanos() as u64;
            data.observe(
                current.ContextSwitchCount.wrapping_sub(count),
                current.WaitReasonBitMap,
                span,
            );
            count = current.ContextSwitchCount;
            prev = before;
            data.switches = current
                .ContextSwitchCount
                .wrapping_sub(first.ContextSwitchCount);
        }
        // SAFETY: no parameters or resource ownership.
        data.tid = unsafe { GetCurrentThreadId() };
        data.worker = rayon::current_thread_index();
        *self = data;
    }
}

#[derive(Default)]
struct Batch {
    step: u64,
    blocks: usize,
    covered: usize,
    switches: u64,
    reasons: u64,
    preempted: u64,
    quantum: u64,
    interrupted: u64,
    flagged: u64,
    affected: usize,
    worst: Sample,
    clean_ns: u64,
    last: Sample,
    last_ns: u64,
}

pub(super) struct History {
    enabled: bool,
    samples: Vec<Sample>,
    rows: VecDeque<Batch>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            enabled: std::env::var("GWE_MT_WORKER_DISPATCH").as_deref() == Ok("1"),
            samples: Vec::new(),
            rows: VecDeque::new(),
        }
    }
}

impl History {
    pub(super) fn prepare(&mut self, n: usize) -> impl Iterator<Item = Option<&mut Sample>> {
        let count = if self.enabled && gwe_profiler::mode().collects_metrics() {
            n
        } else {
            0
        };
        self.samples.resize(count, Sample::default());
        self.samples
            .iter_mut()
            .map(Some)
            .chain(std::iter::repeat_with(|| None))
    }

    pub(super) fn record(&mut self, step: u64, times: &[(u64, u64)]) {
        if self.samples.is_empty() {
            return;
        }
        debug_assert_eq!(times.len(), self.samples.len());
        let mut row = Batch {
            step,
            blocks: times.len(),
            ..Batch::default()
        };
        let mut finish = 0;
        for (&s, &(begin, end)) in self.samples.iter().zip(times) {
            row.covered += usize::from(s.tid != 0);
            row.switches += u64::from(s.switches);
            row.reasons |= s.reasons;
            row.preempted += u64::from(s.preempted);
            row.quantum += u64::from(s.quantum);
            row.interrupted += u64::from(s.interrupted);
            row.flagged += u64::from(s.flagged);
            row.affected += usize::from(s.flagged != 0);
            row.clean_ns = row.clean_ns.max(s.clean_ns);
            if s.max_ns > row.worst.max_ns {
                row.worst = s;
            }
            if end > finish || (end == finish && end - begin > row.last_ns) {
                finish = end;
                row.last = s;
                row.last_ns = end - begin;
            }
        }
        if self.rows.len() == 4096 {
            self.rows.pop_front();
        }
        self.rows.push_back(row);
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if self.rows.is_empty() || std::thread::panicking() {
            return;
        }
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        for r in &self.rows {
            let _ = writeln!(
                out,
                "capsule dispatch: step={} blocks={} covered={} switches={} flagged={} affected={} max_ns={} tid={} worker={:?} clean_ns={} last_ns={} last_tid={} last_flagged={} last_max_ns={} reasons={} preempted={} quantum={} interrupted={} last_reasons={}",
                r.step,
                r.blocks,
                r.covered,
                r.switches,
                r.flagged,
                r.affected,
                r.worst.max_ns,
                r.worst.tid,
                r.worst.worker,
                r.clean_ns,
                r.last_ns,
                r.last.tid,
                r.last.flagged,
                r.last.max_ns,
                r.reasons,
                r.preempted,
                r.quantum,
                r.interrupted,
                r.last.reasons
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preemption_windows_are_not_switch_counts_or_full_task_durations() {
        let mut h = History::default();
        let mut s = Sample {
            tid: 5,
            switches: 7,
            ..Sample::default()
        };
        s.observe(1, 1 << 32, 87);
        s.observe(1, 1 << 32 | 1 << 30, 42);
        s.observe(0, 1 << 31, 98);
        s.observe(0, 0, 13);
        h.samples = vec![
            s,
            Sample::default(),
            Sample {
                tid: 9,
                ..Sample::default()
            },
        ];
        h.record(14, &[(10, 290), (0, 81), (30, 300)]);
        let r = h.rows.back().unwrap();
        assert_eq!((r.covered, r.affected, r.flagged, r.switches), (2, 1, 2, 7));
        assert_eq!((r.worst.tid, r.worst.max_ns, r.clean_ns), (5, 87, 13));
        assert_eq!((r.last.tid, r.last.flagged, r.last_ns), (9, 0, 270));
        assert_eq!((r.preempted, r.quantum, r.interrupted), (2, 1, 1));
        h.rows.clear();
    }

    #[test]
    fn measures_partial_ranges_and_leaves_existing_profile_alone() {
        let mut sample = Sample::default();
        let mut visits = Vec::new();
        sample.measure(17, |range| visits.extend(range));
        assert_eq!(visits, (0..17).collect::<Vec<_>>());
        let Some(outer) = Profile::open() else { return };
        visits.clear();
        sample.measure(13, |range| visits.extend(range));
        assert_eq!(visits, (0..13).collect::<Vec<_>>());
        assert_eq!(sample.tid, 0);
        assert!(outer.read().is_some());
    }
}
