//! Owner-relative wall times of complete parallel simulation batches. Never
//! subtract from unrelated clocks or interpret dispatch time as CPU-idle time.
use std::time::Instant;

#[derive(Clone, Copy, Default)]
pub(crate) struct Sample {
    pub(super) start: u64,
    pub(super) end: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Dispatch(Option<Instant>);

const METRICS: usize = 8;
pub(crate) type Times = Option<[u64; METRICS]>;

/// Run disjoint, indexed lanes with one completion point. Recursive
/// parallel iterators normally join after every split. A descheduled
/// parent can then delay propagation even when its children have finished.
/// Keep normal iterator splitting for small batches to avoid scope costs.
pub(crate) fn for_each_lane<I, F>(lanes: I, process: F)
where
    I: rayon::iter::IndexedParallelIterator,
    F: Fn(I::Item) + Sync + Send,
{
    let len = lanes.len();
    let width = rayon::current_num_threads();
    if len < 16 || width < 8 {
        return lanes.for_each(process);
    }

    scoped_lanes(lanes, len.div_ceil(width * 3), process);
}

/// Record complete work units, including the last one if it is only a
/// partial block. Keep samples in caller-owned scratch, off the worker heap.
pub(crate) fn timed_lanes<I, F>(
    lanes: I,
    scratch: &mut Vec<Sample>,
    names: [&'static str; METRICS],
    process: F,
) where
    I: rayon::iter::IndexedParallelIterator,
    F: Fn(I::Item) + Sync + Send,
{
    use rayon::prelude::*;
    let clock = Dispatch::begin();
    if clock.0.is_none() {
        return for_each_lane(lanes, process);
    }
    let count = lanes.len();
    if scratch.len() < count {
        scratch.resize(count, Sample::default());
    }
    let samples = &mut scratch[..count];
    for_each_lane(lanes.zip(samples.par_iter_mut()), |(item, sample)| {
        let start = clock.now();
        process(item);
        *sample = clock.end(start);
    });
    clock.finish(samples.iter().copied(), names);
}

/// Keep the serial retry on any failed range. The scope publishes all
/// writes before the final load, so the cancellation hint can be relaxed.
pub(super) fn all_ranges<I, F>(ranges: I, large: bool, search: F) -> bool
where
    I: rayon::iter::IndexedParallelIterator,
    F: Fn(I::Item) -> bool + Sync + Send,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    if !large {
        return ranges.all(search);
    }
    let complete = AtomicBool::new(true);
    scoped_lanes(ranges, 1, |job| {
        if complete.load(Ordering::Relaxed) && !search(job) {
            complete.store(false, Ordering::Relaxed);
        }
    });
    complete.into_inner()
}

/// Large contact lanes are already balanced. Give them a grain of one
/// so every heavy lane stays stealable until a worker starts it.
pub(super) fn scoped_lanes<I, F>(lanes: I, grain: usize, process: F)
where
    I: rayon::iter::IndexedParallelIterator,
    F: Fn(I::Item) + Sync + Send,
{
    use rayon::iter::plumbing::{Producer, ProducerCallback};
    assert!(grain > 0);
    let len = lanes.len();
    struct Batch<F> {
        len: usize,
        grain: usize,
        process: F,
    }

    impl<T, F: Fn(T) + Sync> ProducerCallback<T> for Batch<F> {
        type Output = ();

        fn callback<P: Producer<Item = T>>(self, producer: P) {
            fn launch<'a, P: Producer + 'a>(
                scope: &rayon::Scope<'a>,
                mut part: P,
                mut len: usize,
                grain: usize,
                process: &'a (impl Fn(P::Item) + Sync),
            ) {
                // Split large producers in parallel. Publish the last few
                // grains directly so a preempted parent cannot strand an
                // entire small batch. Keep one grain on the calling thread.
                while len.div_ceil(grain) > 8 {
                    let mid = len / 2;
                    let (left, right) = part.split_at(mid);
                    scope.spawn(move |s| launch(s, right, len - mid, grain, process));
                    part = left;
                    len = mid;
                }
                while len > grain {
                    let (left, right) = part.split_at(grain);
                    scope.spawn(move |_| left.into_iter().for_each(process));
                    part = right;
                    len -= grain;
                }
                part.into_iter().for_each(process);
            }
            rayon::in_place_scope(|s| launch(s, producer, self.len, self.grain, &self.process));
        }
    }

    lanes.with_producer(Batch { len, grain, process });
}

/// One synchronous handoff per crowd, with nested joins local to the pool.
pub(crate) fn in_pool<T: Send>(op: impl FnOnce() -> T + Send) -> T {
    #[cfg(test)]
    if factory::active() {
        return factory::capture_in_pool(op);
    }
    rayon::scope(|_| op())
}

/// Keep the outer frame on its owner. Only record a queue delay when a
/// handoff actually took place, separately from any nested batch timings.
pub(crate) fn tick<T: Send>(op: impl FnOnce() -> T + Send) -> (T, [u64; 2]) {
    handoff(["mt/tick/first_start_ms", "mt/tick/join_tail_ms"], || {
        let _worker = gwe_profiler::tracy_zone!(rayon, "worker/sim/tick");
        op()
    })
}

/// Lua needs the tick on its owner. Its native motion can still use one
/// pool entry for steering, capsule proposals and contacts.
pub(crate) fn motion<T: Send>(op: impl FnOnce() -> T + Send) -> T {
    handoff(["mt/motion/first_start_ms", "mt/motion/join_tail_ms"], || {
        let _worker = gwe_profiler::tracy_zone!(rayon, "worker/sim/motion");
        op()
    }).0
}

fn handoff<T: Send>(names: [&'static str; 2], op: impl FnOnce() -> T + Send) -> (T, [u64; 2]) {
    let clock = Dispatch::begin();
    let (result, start, end) = in_pool(|| {
        let start = clock.now();
        let result = op();
        (result, start, clock.now())
    });
    let joined = clock.now();
    let times = [start, joined.saturating_sub(end)];
    if gwe_profiler::enabled() {
        for (name, value) in names.into_iter().zip(times) {
            gwe_profiler::record_ns(name, value);
            gwe_profiler::plot(name, value as f64 * 1e-6);
        }
    }
    (result, times)
}

impl Dispatch {
    pub(crate) fn begin() -> Self {
        let enabled = gwe_profiler::enabled();
        #[cfg(test)]
        let enabled = enabled || factory::active();
        Self(enabled.then(Instant::now))
    }

    #[inline]
    pub(crate) fn now(self) -> u64 {
        self.0.map_or(0, |t| t.elapsed().as_nanos() as u64)
    }

    #[inline]
    pub(crate) fn end(self, start: u64) -> Sample {
        Sample {
            start,
            end: self.now(),
        }
    }

    pub(crate) fn finish(
        self,
        samples: impl Iterator<Item = Sample>,
        names: [&'static str; METRICS],
    ) -> Times {
        self.0?;
        let joined = self.now();
        let values = summarize(samples, joined)?;
        #[cfg(test)]
        factory::record(names[0], values);
        for (name, value) in names.into_iter().zip(values) {
            gwe_profiler::record_ns(name, value);
            gwe_profiler::plot(name, value as f64 * 1e-6);
        }
        Some(values)
    }
}

fn summarize(samples: impl Iterator<Item = Sample>, joined: u64) -> Option<[u64; METRICS]> {
    let (mut first, mut last, mut done, mut longest) = (u64::MAX, 0, 0, 0);
    let (mut runner_up, mut finisher_start) = (0, 0);
    for s in samples {
        first = first.min(s.start);
        last = last.max(s.start);
        longest = longest.max(s.end.saturating_sub(s.start));
        if s.end > done {
            runner_up = done;
            done = s.end;
            finisher_start = s.start;
        } else {
            runner_up = runner_up.max(s.end);
            if s.end == done {
                // Pick the earliest start on a clock tie, independent of lane order.
                finisher_start = finisher_start.min(s.start);
            }
        }
    }
    (first != u64::MAX).then(|| {
        [
            first,
            last,
            done,
            longest,
            joined.saturating_sub(done),
            finisher_start,
            done.saturating_sub(finisher_start),
            // Only count the last task while it is actually in its span.
            // A late start after a scheduling gap is not time spent working.
            done.saturating_sub(runner_up.max(finisher_start)),
        ]
    })
}

macro_rules! batch_names {
    ($phase:literal) => {
        [
            concat!($phase, "/first_start_ms"),
            concat!($phase, "/last_start_ms"),
            concat!($phase, "/last_end_ms"),
            concat!($phase, "/longest_ms"),
            concat!($phase, "/join_tail_ms"),
            concat!($phase, "/finisher_start_ms"),
            concat!($phase, "/finisher_duration_ms"),
            concat!($phase, "/solo_tail_ms"),
        ]
    };
}
pub(crate) use batch_names;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_lanes_cover_uneven_zipped_output_once() {
        use rayon::prelude::*;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
        pool.install(|| {
            for n in [0, 1, 15, 16, 20, 63, 64, 65, 98, 196, 521] {
                let mut a = vec![0; n];
                let mut b = vec![0; n * 3 + 1];
                for_each_lane(
                    a.par_iter_mut().zip(b.par_chunks_mut(3)).enumerate(),
                    |(i, (x, y))| {
                        *x += i + 1;
                        y.fill(i + 1);
                    },
                );
                assert!(a.iter().copied().eq(1..=n));
                assert_eq!(b.pop(), Some(0));
                assert!(b.iter().enumerate().all(|(i, &v)| v == i / 3 + 1));
            }
        });
    }

    #[test]
    fn scoped_grains_include_both_sides_of_every_split() {
        use rayon::prelude::*;
        for width in [1, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            pool.install(|| {
                for n in [0, 7, 23, 24, 25, 197] {
                    let mut data = vec![0; n];
                    scoped_lanes(data.par_iter_mut().enumerate(), 3, |(i, v)| *v += i + 1);
                    assert!(data.iter().copied().eq(1..=n));
                }
            });
        }
    }

    #[test]
    fn failed_range_requires_retry_in_both_paths() {
        use rayon::prelude::*;
        for large in [true, false] {
            for fail in [0, 15, 31, 32] {
                assert_eq!(
                    all_ranges((0..32).into_par_iter(), large, |i| i != fail),
                    fail == 32
                );
            }
        }
    }

    #[test]
    fn last_finisher_is_not_always_the_longest_task() {
        let early = Sample { start: 1, end: 24 };
        let late = Sample { start: 29, end: 32 };
        let tied = Sample { start: 20, end: 32 };
        for blocks in [[early, late], [late, early]] {
            assert_eq!(
                summarize(blocks.into_iter(), 40),
                Some([1, 29, 32, 23, 8, 29, 3, 3])
            );
        }
        for blocks in [[early, late, tied], [tied, late, early]] {
            assert_eq!(
                summarize(blocks.into_iter(), 40),
                Some([1, 29, 32, 23, 8, 20, 12, 0])
            );
        }
        assert_eq!(
            summarize([late].into_iter(), 32),
            Some([29, 29, 32, 3, 0, 29, 3, 3])
        );
    }

    #[test]
    fn slowest_block_can_start_first_and_end_last() {
        let blocks = [
            Sample { start: 17, end: 22 },
            Sample { start: 2, end: 33 },
            Sample { start: 26, end: 31 },
        ];
        assert_eq!(
            summarize(blocks.into_iter(), 40),
            Some([2, 26, 33, 31, 7, 2, 31, 2])
        );
        assert_eq!(summarize(std::iter::empty(), 40), None);
        let off = Dispatch(None);
        assert_eq!(off.now(), 0);
        let _ = off.finish(
            std::iter::once_with(|| panic!("disabled batch read a sample")),
            ["unused"; METRICS],
        );
    }
}

// Run as a single ignored release test. Only this test's owner thread
// enables capture. No global profiler reset or per-tick I/O in the hot loop.
#[cfg(test)]
mod factory {
    use super::*;
    use crate::sim::{SimConfig, WorldSim};
    use std::cell::Cell;

    type Batches = [[u64; METRICS]; 2];
    thread_local! {
        static CAPTURE: Cell<Option<Batches>> = const { Cell::new(None) };
    }

    // The test enables capture on the owner. Move only that tick's samples
    // across the join and restore the worker's previous thread-local state.
    pub(super) fn capture_in_pool<T: Send>(op: impl FnOnce() -> T + Send) -> T {
        let samples = CAPTURE.take();
        let (result, samples) = rayon::scope(|_| {
            let previous = CAPTURE.replace(samples);
            let result = op();
            (result, CAPTURE.replace(previous))
        });
        CAPTURE.set(samples);
        result
    }

    pub(super) fn active() -> bool {
        CAPTURE.get().is_some()
    }

    pub(super) fn record(name: &str, values: [u64; METRICS]) {
        if let Some(mut batches) = CAPTURE.get() {
            let lane = match name {
                "mt/grid/first_start_ms" => 0,
                "mt/solve_groups/first_start_ms" => 1,
                _ => return,
            };
            batches[lane] = values;
            CAPTURE.set(Some(batches));
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory, per-tick contact dispatch timings"]
    fn real_factory_worker_tails() {
        let root = std::env::var("GWE_ROOT").expect("GWE_ROOT is required");
        assert!(rayon::current_num_threads() > 1);
        for (agents, ticks) in [(10_000, 480), (50_000, 1200)] {
            let mut world = WorldSim::new(&SimConfig {
                root: root.clone(),
                level: "factory".into(),
                agents,
                combat: true,
                hz: 60,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..Default::default()
            })
            .unwrap();
            let mut rows = Vec::with_capacity(ticks);
            let mut previous = [0.; 7];
            for _ in 0..ticks {
                CAPTURE.set(Some(Batches::default()));
                let before = world.times;
                world.tick();
                let batches = CAPTURE.take().unwrap();
                let t = world.times;
                let d = world.avg_phase_detail();
                let c = world.last_contact_report();
                let totals = [
                    d.tick_ms,
                    d.contacts_ms,
                    d.contacts_collect_ms,
                    d.contacts_apply_ms,
                    d.combat_sensors_ms + d.combat_fire_ms,
                    d.workload_ms,
                    d.shots_ms,
                ]
                .map(|ms| ms * world.measured_ticks as f64);
                let phases: [f64; 7] = std::array::from_fn(|i| totals[i] - previous[i]);
                rows.push((
                    world.tick,
                    phases,
                    t.nav_paths_ms - before.nav_paths_ms,
                    t.move_batch_ms - before.move_batch_ms,
                    t.world_step_ms - before.world_step_ms,
                    c.candidates,
                    c.wall_checks,
                    batches,
                ));
                previous = totals;
            }
            assert!(rows
                .iter()
                .any(|(.., [grid, solve])| grid[2] > 0 && solve[2] > 0));
            for (tick, phases, nav, moves, step, pairs, probes, [grid, solve]) in rows {
                let [total, contact_ms, collect, apply, combat, workload, shots] = phases;
                println!(
                    "MT24 n={agents} tick={tick} ms={total:.6} contacts={contact_ms:.6} \
                     collect={collect:.6} apply={apply:.6} combat={combat:.6} \
                     workload={workload:.6} shots={shots:.6} nav={nav:.6} \
                     moves={moves:.6} step={step:.6} pairs={pairs} probes={probes} \
                     grid_ns={grid:?} solve_ns={solve:?}"
                );
            }
        }
    }
}
