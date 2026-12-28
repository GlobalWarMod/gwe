//! Dedicated thread pool and parallel iteration helpers.

use std::ops::Range;

use rayon::prelude::*;

/// Dedicated job pool.
///
/// All work submitted through a `Jobs` instance runs on its own rayon thread pool, separate from
/// the global rayon pool. Cloning is not supported on purpose: the pool is a single owner-level
/// resource shared by reference.
#[derive(Debug)]
pub struct Jobs {
    pool: rayon::ThreadPool,
}

impl Jobs {
    /// Default worker count: physical cores minus one, at least one.
    pub fn default_threads() -> usize {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        num_cpus::get_physical()
            .min(available)
            .saturating_sub(1)
            .max(1)
    }

    /// Creates a pool with `num_threads` worker threads.
    ///
    /// Passing `0` selects [`Jobs::default_threads`] (physical cores - 1, minimum 1).
    pub fn new(num_threads: usize) -> Self {
        Self::try_new(num_threads).expect("failed to build gwe job pool")
    }

    /// Fallible startup so callers can fall back to TaskGraph::run_serial.
    pub fn try_new(num_threads: usize) -> Result<Self, rayon::ThreadPoolBuildError> {
        let threads = if num_threads == 0 {
            Self::default_threads()
        } else {
            num_threads
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("gwe-job-{index}"))
            .build()?;
        Ok(Self { pool })
    }

    /// Number of worker threads in this pool.
    pub fn current_threads(&self) -> usize {
        self.pool.current_num_threads()
    }

    /// Runs `f` on the pool and blocks the caller until it finishes, returning its result.
    pub fn install<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        self.pool.install(f)
    }

    /// Runs `f` inside a rayon scope whose spawned tasks borrow from the caller's stack.
    pub fn scope<'scope, F, R>(&self, f: F) -> R
    where
        F: FnOnce(&rayon::Scope<'scope>) -> R + Send,
        R: Send,
    {
        self.pool.scope(f)
    }

    /// Calls `f` for every index in `range` in parallel.
    ///
    /// Iterations are independent and may run in any order on any worker.
    pub fn parallel_for<F>(&self, range: Range<usize>, f: F)
    where
        F: Fn(usize) + Sync + Send,
    {
        if range.is_empty() {
            return;
        }
        let _z = gwe_profiler::zone!("jobs/parallel_for");
        self.pool.install(|| {
            range.into_par_iter().for_each_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/jobs/range"),
                |_, i| f(i),
            )
        });
    }

    /// Splits `slice` into chunks of `chunk_size` (the last chunk may be shorter) and calls `f`
    /// on every chunk in parallel.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_size` is zero.
    pub fn for_each_chunk<T, F>(&self, slice: &[T], chunk_size: usize, f: F)
    where
        T: Sync,
        F: Fn(&[T]) + Sync + Send,
    {
        assert!(chunk_size > 0, "chunk_size must be non-zero");
        if slice.is_empty() {
            return;
        }
        let _z = gwe_profiler::zone!("jobs/chunks");
        self.pool.install(|| {
            slice.par_chunks(chunk_size).for_each(|chunk| {
                let _task = gwe_profiler::tracy_zone!(rayon, "worker/jobs/chunk");
                f(chunk);
            })
        });
    }

    /// Mutable variant of [`for_each_chunk`](Self::for_each_chunk): hands out disjoint `&mut`
    /// chunks of `slice` in parallel.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_size` is zero.
    pub fn for_each_chunk_mut<T, F>(&self, slice: &mut [T], chunk_size: usize, f: F)
    where
        T: Send,
        F: Fn(&mut [T]) + Sync + Send,
    {
        assert!(chunk_size > 0, "chunk_size must be non-zero");
        if slice.is_empty() {
            return;
        }
        let _z = gwe_profiler::zone!("jobs/chunks_mut");
        self.pool.install(|| {
            slice.par_chunks_mut(chunk_size).for_each(|chunk| {
                let _task = gwe_profiler::tracy_zone!(rayon, "worker/jobs/chunk_mut");
                f(chunk);
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn new_uses_requested_thread_count() {
        let jobs = Jobs::new(3);
        assert_eq!(jobs.current_threads(), 3);
    }

    #[test]
    fn zero_threads_selects_default_at_least_one() {
        let expected = Jobs::default_threads();
        assert!(expected >= 1);
        let jobs = Jobs::new(0);
        assert_eq!(jobs.current_threads(), expected);
    }

    #[test]
    fn install_runs_on_pool_thread() {
        let jobs = Jobs::new(2);
        let name = jobs.install(|| std::thread::current().name().map(str::to_owned));
        assert!(
            name.as_deref().is_some_and(|n| n.starts_with("gwe-job-")),
            "ran on {name:?}"
        );
        assert_eq!(jobs.install(|| 21 * 2), 42);
    }

    #[test]
    fn parallel_for_visits_every_index_once() {
        let jobs = Jobs::new(4);
        let hits: Vec<AtomicUsize> = (0..1000).map(|_| AtomicUsize::new(0)).collect();
        jobs.parallel_for(0..1000, |i| {
            hits[i].fetch_add(1, Ordering::Relaxed);
        });
        assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
    }

    #[test]
    fn parallel_for_empty_range_is_noop() {
        let jobs = Jobs::new(2);
        let counter = AtomicUsize::new(0);
        jobs.parallel_for(0..0, |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn parallel_for_runs_iterations_concurrently() {
        let jobs = Jobs::new(4);
        let start = Instant::now();
        let counter = AtomicUsize::new(0);
        jobs.parallel_for(0..4, |_| {
            std::thread::sleep(Duration::from_millis(120));
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let elapsed = start.elapsed();
        assert_eq!(counter.load(Ordering::Relaxed), 4);
        assert!(
            elapsed < Duration::from_millis(300),
            "4x120ms should overlap on 4 threads, took {elapsed:?}"
        );
    }

    #[test]
    fn for_each_chunk_covers_slice_exactly_once() {
        let jobs = Jobs::new(3);
        let len = 1037;
        let data: Vec<usize> = (0..len).collect();
        let chunk_sizes = Mutex::new(Vec::new());
        let sums = AtomicUsize::new(0);
        jobs.for_each_chunk(&data, 64, |chunk| {
            chunk_sizes.lock().unwrap().push(chunk.len());
            let sum: usize = chunk.iter().sum();
            sums.fetch_add(sum, Ordering::Relaxed);
        });
        let expected_sum: usize = (0..len).sum();
        assert_eq!(sums.load(Ordering::Relaxed), expected_sum);
        let mut sizes = chunk_sizes.into_inner().unwrap();
        sizes.sort_unstable();
        assert_eq!(sizes.last(), Some(&64));
        assert_eq!(sizes.len(), len.div_ceil(64));
    }

    #[test]
    fn for_each_chunk_mut_writes_disjoint_ranges() {
        let jobs = Jobs::new(4);
        let mut data = vec![0u32; 1000];
        jobs.for_each_chunk_mut(&mut data, 100, |chunk| {
            for (offset, value) in chunk.iter_mut().enumerate() {
                *value = offset as u32;
            }
        });
        for chunk in data.chunks(100) {
            assert_eq!(chunk[0], 0);
            assert_eq!(chunk[99], 99);
        }
    }

    #[test]
    fn empty_slice_chunk_helpers_do_nothing() {
        let jobs = Jobs::new(2);
        let called = AtomicUsize::new(0);
        jobs.for_each_chunk::<u8, _>(&[], 4, |_| {
            called.fetch_add(1, Ordering::Relaxed);
        });
        let mut empty: [u8; 0] = [];
        jobs.for_each_chunk_mut(&mut empty, 4, |_| {
            called.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(called.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[should_panic(expected = "chunk_size must be non-zero")]
    fn zero_chunk_size_panics() {
        let jobs = Jobs::new(1);
        jobs.for_each_chunk(&[1, 2, 3], 0, |_| {});
    }

    #[test]
    fn scope_spawns_borrowing_tasks() {
        let jobs = Jobs::new(4);
        let mut results = vec![0usize; 8];
        jobs.scope(|s| {
            for (i, slot) in results.iter_mut().enumerate() {
                s.spawn(move |_| {
                    *slot = i * i;
                });
            }
        });
        assert_eq!(results, vec![0, 1, 4, 9, 16, 25, 36, 49]);
    }
}
