//! Opt-in accounting of requested bytes. Includes all Rust threads but
//! excludes driver/native allocations and allocator overhead.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
struct Counters {
    live: AtomicU64,
    peak: AtomicU64,
    allocated: AtomicU64,
    freed: AtomicU64,
    allocs: AtomicU64,
    zeroed: AtomicU64,
    frees: AtomicU64,
    reallocs: AtomicU64,
}

impl Counters {
    fn resize(&self, old: u64, new: u64) {
        self.allocated.fetch_add(new, Relaxed);
        self.freed.fetch_add(old, Relaxed);
        if new > old {
            let delta = new - old;
            let live = self.live.fetch_add(delta, Relaxed) + delta;
            self.peak.fetch_max(live, Relaxed);
        } else {
            self.live.fetch_sub(old - new, Relaxed);
        }
    }
}

static COUNTS: std::sync::LazyLock<Counters> = std::sync::LazyLock::new(Counters::default);
#[global_allocator]
static HEAP: Counting = Counting;
struct Counting;

// SAFETY: every request is forwarded unchanged to System. Counters only
// touch static atomics and never invoke allocation or formatting.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            COUNTS.allocs.fetch_add(1, Relaxed);
            COUNTS.resize(0, layout.size() as u64);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            COUNTS.zeroed.fetch_add(1, Relaxed);
            COUNTS.resize(0, layout.size() as u64);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        COUNTS.frees.fetch_add(1, Relaxed);
        COUNTS.resize(layout.size() as u64, 0);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, layout, new) };
        if !next.is_null() {
            COUNTS.reallocs.fetch_add(1, Relaxed);
            COUNTS.resize(layout.size() as u64, new as u64);
        }
        next
    }
}

pub fn snapshot() -> String {
    let c = &COUNTS;
    format!("live={} peak={} allocated={} freed={} allocs={} zeroed={} frees={} reallocs={}",
        c.live.load(Relaxed), c.peak.load(Relaxed), c.allocated.load(Relaxed), c.freed.load(Relaxed),
        c.allocs.load(Relaxed), c.zeroed.load(Relaxed), c.frees.load(Relaxed), c.reallocs.load(Relaxed))
}

pub fn print(phase: &str) {
    println!("memory: rust phase={phase} {}", snapshot());
}

#[test]
fn successful_resize_accounts_both_sides_without_double_counting_peak() {
    let c = Counters::default();
    for (old, new) in [(0, 40), (40, 100), (100, 4), (4, 0)] {
        c.resize(old, new);
    }
    assert_eq!(c.live.load(Relaxed), 0);
    assert_eq!(c.peak.load(Relaxed), 100);
    assert_eq!(c.allocated.load(Relaxed), 144);
    assert_eq!(c.freed.load(Relaxed), 144);
}
