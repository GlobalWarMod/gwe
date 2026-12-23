//! Measures `parallel_for` and `for_each_chunk` throughput against a serial baseline.
//!
//! Run with: `cargo run --release -p gwe-jobs --example parallel_bench`

use std::hint::black_box;
use std::time::{Duration, Instant};

use gwe_jobs::Jobs;

const ITEMS: usize = 8;
const WORK_PER_ITEM: Duration = Duration::from_millis(25); // 8 x 25 ms = 200 ms CPU work

fn burn(duration: Duration) -> u64 {
    let start = Instant::now();
    let mut acc = 0u64;
    while start.elapsed() < duration {
        acc = acc.wrapping_add(black_box(acc ^ 0x9E37_79B9));
    }
    black_box(acc)
}

fn run_serial() -> Duration {
    let start = Instant::now();
    for i in 0..ITEMS {
        black_box(burn(WORK_PER_ITEM + Duration::from_micros(i as u64)));
    }
    start.elapsed()
}

fn main() {
    let threads = Jobs::default_threads();
    let jobs = Jobs::new(0);
    println!("workers: {threads} (physical cores - 1)");

    let serial = run_serial();
    let start = Instant::now();
    jobs.parallel_for(0..ITEMS, |i| {
        black_box(burn(WORK_PER_ITEM + Duration::from_micros(i as u64)));
    });
    let parallel = start.elapsed();

    println!("serial   : {:>8.2} ms", serial.as_secs_f64() * 1e3);
    println!(
        "parallel : {:>8.2} ms  ({} threads, speedup {:.2}x)",
        parallel.as_secs_f64() * 1e3,
        jobs.current_threads(),
        serial.as_secs_f64() / parallel.as_secs_f64()
    );

    // Chunked variant over a value slice: same total work, chunk size 1 = one item per task.
    let data: Vec<usize> = (0..ITEMS).collect();
    let start = Instant::now();
    jobs.for_each_chunk(&data, 1, |chunk| {
        for &i in chunk {
            black_box(burn(WORK_PER_ITEM + Duration::from_micros(i as u64)));
        }
    });
    let chunked = start.elapsed();
    println!(
        "chunks   : {:>8.2} ms  (chunk_size 1, speedup {:.2}x)",
        chunked.as_secs_f64() * 1e3,
        serial.as_secs_f64() / chunked.as_secs_f64()
    );
}
