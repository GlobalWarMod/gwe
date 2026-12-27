//! Owner-relative wall times of complete parallel contact batches. Never
//! subtract from unrelated clocks or interpret dispatch time as CPU-idle time.
use std::time::Instant;

#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    start: u64,
    end: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Dispatch(Option<Instant>);

impl Dispatch {
    pub(super) fn begin() -> Self {
        Self(gwe_profiler::enabled().then(Instant::now))
    }

    #[inline]
    pub(super) fn now(self) -> u64 {
        self.0.map_or(0, |t| t.elapsed().as_nanos() as u64)
    }

    #[inline]
    pub(super) fn end(self, start: u64) -> Sample {
        Sample {
            start,
            end: self.now(),
        }
    }

    pub(super) fn finish(self, samples: impl Iterator<Item = Sample>, names: [&'static str; 5]) {
        if self.0.is_none() {
            return;
        }
        let joined = self.now();
        let Some(values) = summarize(samples, joined) else {
            return;
        };
        for (name, value) in names.into_iter().zip(values) {
            gwe_profiler::record_ns(name, value);
            gwe_profiler::plot(name, value as f64 * 1e-6);
        }
    }
}

fn summarize(samples: impl Iterator<Item = Sample>, joined: u64) -> Option<[u64; 5]> {
    let (mut first, mut last, mut done, mut longest) = (u64::MAX, 0, 0, 0);
    for s in samples {
        first = first.min(s.start);
        last = last.max(s.start);
        done = done.max(s.end);
        longest = longest.max(s.end.saturating_sub(s.start));
    }
    (first != u64::MAX).then(|| [first, last, done, longest, joined.saturating_sub(done)])
}

macro_rules! batch_names {
    ($phase:literal) => {
        [
            concat!($phase, "/first_start_ms"),
            concat!($phase, "/last_start_ms"),
            concat!($phase, "/last_end_ms"),
            concat!($phase, "/longest_ms"),
            concat!($phase, "/join_tail_ms"),
        ]
    };
}
pub(super) use batch_names;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slowest_block_can_start_first_and_end_last() {
        let blocks = [
            Sample { start: 17, end: 22 },
            Sample { start: 2, end: 33 },
            Sample { start: 26, end: 31 },
        ];
        assert_eq!(summarize(blocks.into_iter(), 40), Some([2, 26, 33, 31, 7]));
        assert_eq!(summarize(std::iter::empty(), 40), None);
        let off = Dispatch(None);
        assert_eq!(off.now(), 0);
        off.finish(
            std::iter::once_with(|| panic!("disabled batch read a sample")),
            ["unused"; 5],
        );
    }
}
