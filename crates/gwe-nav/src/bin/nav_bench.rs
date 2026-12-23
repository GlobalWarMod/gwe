//! Navigation benchmark over a real X-Ray `level.ai` graph.
//!
//! Usage:
//!   nav_bench [--root DIR] [--level NAME] [--paths N] [--threads N]
//!             [--max-expansions E] [--heuristic-weight W] [--seed S]
//!             [--warmup W] [--runs R] [--nearest N]
//!
//! Prints the parse/grid timings, the graph statistics, nearest-node latency,
//! A* latency percentiles/expansions/lengths over random node pairs, and the
//! parallel batch throughput: 1 thread vs all cores (or `--threads N`).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gwe_nav::{NavGraph, NodeId, PathResult, PathLimits};

struct Args {
    root: String,
    level: String,
    paths: usize,
    threads: Option<usize>,
    max_expansions: u32,
    heuristic_weight: f32,
    seed: u64,
    warmup: usize,
    runs: usize,
    nearest: usize,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            root: "D:\\Games\\GlobalWarRust".to_string(),
            level: "factory".to_string(),
            paths: 1000,
            threads: None,
            max_expansions: 100_000,
            heuristic_weight: 1.0,
            seed: 0x9E37_79B9_7F4A_7C15,
            warmup: 1,
            runs: 3,
            nearest: 1000,
        }
    }
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .unwrap_or_else(|| panic!("missing value for {flag}"))
        };
        match flag.as_str() {
            "--root" => args.root = value(),
            "--level" => args.level = value(),
            "--paths" => args.paths = value().parse().expect("--paths expects a number"),
            "--threads" => args.threads = Some(value().parse().expect("--threads expects a number")),
            "--max-expansions" => {
                args.max_expansions = value().parse().expect("--max-expansions expects a number")
            }
            "--heuristic-weight" => {
                args.heuristic_weight = value().parse().expect("--heuristic-weight expects a float")
            }
            "--seed" => args.seed = value().parse().expect("--seed expects a number"),
            "--warmup" => args.warmup = value().parse().expect("--warmup expects a number"),
            "--runs" => args.runs = value().parse().expect("--runs expects a number"),
            "--nearest" => args.nearest = value().parse().expect("--nearest expects a number"),
            "--help" | "-h" => {
                println!(
                    "nav_bench [--root DIR] [--level NAME] [--paths N] [--threads N] \
                     [--max-expansions E] [--heuristic-weight W] [--seed S] [--warmup W] \
                     [--runs R] [--nearest N]"
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument {other}"),
        }
    }
    args
}

/// xorshift64: deterministic query generation, independent of the std hasher.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

fn main() {
    let args = parse_args();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let file = PathBuf::from(&args.root)
        .join("gamedata")
        .join("levels")
        .join(&args.level)
        .join("level.ai");

    println!("== GWE nav benchmark ==   (cpu parallelism available: {cpus})");
    println!("file: {}", file.display());
    let read_started = Instant::now();
    let bytes = std::fs::read(&file).unwrap_or_else(|e| panic!("cannot read {}: {e}", file.display()));
    let read_ms = ms(read_started.elapsed());
    println!(
        "read: {} bytes in {:.2} ms",
        bytes.len(),
        read_ms
    );

    // Phase 1: header + vertices. Phase 2: spatial grid for nearest_node.
    let parsed_started = Instant::now();
    let graph = NavGraph::parse_level_ai_lazy(&bytes).expect("level.ai parse failed");
    let parse_nodes_ms = ms(parsed_started.elapsed());
    let grid_started = Instant::now();
    graph.ensure_grid();
    let grid_ms = ms(grid_started.elapsed());
    let grid = graph.grid_info();
    let header = *graph.header();
    let stats = graph.stats();
    println!(
        "parse: {:.2} ms (header + {} nodes, version {}, node size {} B) | grid build: {:.2} ms | total: {:.2} ms",
        parse_nodes_ms,
        graph.node_count(),
        header.version,
        header.node_size().unwrap_or(0),
        grid_ms,
        parse_nodes_ms + grid_ms
    );
    println!(
        "graph: nodes={} links valid={} empty={} isolated_nodes={} max_degree={} | row_length={} column_length={} | cell={} size_y={}",
        stats.nodes,
        stats.links_valid,
        stats.links_empty,
        stats.isolated_nodes,
        stats.max_degree,
        graph.row_length(),
        graph.column_length(),
        header.cell_size,
        header.cell_size_y
    );
    println!(
        "aabb: min ({:.2}, {:.2}, {:.2}) max ({:.2}, {:.2}, {:.2})",
        header.aabb_min[0],
        header.aabb_min[1],
        header.aabb_min[2],
        header.aabb_max[0],
        header.aabb_max[1],
        header.aabb_max[2]
    );
    println!(
        "grid: cell {:.3} m, {}x{} = {} cells, origin ({:.2}, {:.2})",
        grid.cell_size,
        grid.cells_x,
        grid.cells_z,
        grid.cell_count(),
        grid.origin[0],
        grid.origin[1]
    );

    let n = graph.node_count() as u64;
    let mut rng = Rng(args.seed | 1);
    let limits = PathLimits::default()
        .max_expansions(args.max_expansions)
        .heuristic_weight(args.heuristic_weight);

    // --- nearest_node -------------------------------------------------------
    if args.nearest > 0 {
        let mut points = Vec::with_capacity(args.nearest);
        for _ in 0..args.nearest {
            let p = [
                header.aabb_min[0] + (header.aabb_max[0] - header.aabb_min[0]) * rng.next_f32(),
                header.aabb_min[1] + (header.aabb_max[1] - header.aabb_min[1]) * rng.next_f32(),
                header.aabb_min[2] + (header.aabb_max[2] - header.aabb_min[2]) * rng.next_f32(),
            ];
            points.push(p);
        }
        // Warm up the thread-local code paths and the grid.
        for &p in points.iter().take(64) {
            let _ = graph.nearest_node(p, limits.snap_distance);
        }
        let mut samples = Vec::with_capacity(points.len());
        let mut hits = 0usize;
        for &p in &points {
            let started = Instant::now();
            let found = graph.nearest_node(p, limits.snap_distance);
            samples.push(us(started.elapsed()));
            if found.is_some() {
                hits += 1;
            }
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let avg = samples.iter().sum::<f64>() / samples.len() as f64;
        println!(
            "nearest: {} random points in the AABB, snap {} m: found {} ({:.1}%), avg {:.3} us, p50 {:.3} us, p95 {:.3} us, max {:.3} us",
            points.len(),
            limits.snap_distance,
            hits,
            100.0 * hits as f64 / points.len() as f64,
            avg,
            percentile(&samples, 0.5),
            percentile(&samples, 0.95),
            percentile(&samples, 1.0),
        );
    }

    // --- single-threaded A* over random node pairs --------------------------
    let path_count = args.paths;
    let mut pairs: Vec<(NodeId, NodeId)> = Vec::with_capacity(path_count);
    for _ in 0..path_count {
        let a = (rng.next_u64() % n) as NodeId;
        let b = (rng.next_u64() % n) as NodeId;
        pairs.push((a, b));
    }
    for _ in 0..args.warmup {
        let _ = graph.find_paths_nodes_batch(&pairs, limits);
    }

    let mut solved = 0usize;
    let mut unreachable = 0usize;
    let mut limited = 0usize;
    let mut invalid = 0usize;
    let mut samples: Vec<f64> = Vec::with_capacity(path_count);
    let mut all_samples: Vec<f64> = Vec::with_capacity(path_count);
    let mut lengths: Vec<f64> = Vec::new();
    let mut path_nodes: Vec<f64> = Vec::new();
    let mut expansions: Vec<f64> = Vec::new();
    let mut single_total = Duration::ZERO;
    for &(from, to) in &pairs {
        let started = Instant::now();
        let result = graph.find_path(from, to, limits);
        let elapsed = started.elapsed();
        single_total += elapsed;
        let sample = us(elapsed);
        all_samples.push(sample);
        match result {
            PathResult::Found(path) => {
                solved += 1;
                samples.push(sample);
                lengths.push(path.length as f64);
                path_nodes.push(path.nodes.len() as f64);
                expansions.push(path.expansions as f64);
            }
            PathResult::Unreachable => unreachable += 1,
            PathResult::LimitReached { .. } => limited += 1,
            PathResult::InvalidNode(_) => invalid += 1,
        }
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    all_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    lengths.sort_by(|a, b| a.partial_cmp(b).unwrap());
    path_nodes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    expansions.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg_of = |v: &[f64]| -> f64 {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    println!(
        "\npaths: {} random node pairs (seed {:#x}), max_expansions={}, heuristic_weight={:.2}, max_path_nodes={}",
        path_count, args.seed, limits.max_expansions, limits.heuristic_weight, limits.max_path_nodes
    );
    println!(
        "  solved {} ({:.1}%), unreachable {}, limit reached {}, invalid {}",
        solved,
        100.0 * solved as f64 / path_count.max(1) as f64,
        unreachable,
        limited,
        invalid
    );
    println!(
        "  us/path (solved): avg {:.2}, p50 {:.2}, p95 {:.2}, max {:.2} | all queries: avg {:.2}, p95 {:.2}",
        avg_of(&samples),
        percentile(&samples, 0.5),
        percentile(&samples, 0.95),
        percentile(&samples, 1.0),
        avg_of(&all_samples),
        percentile(&all_samples, 0.95),
    );
    println!(
        "  path length: avg {:.1} m, p50 {:.1} m, p95 {:.1} m | nodes: avg {:.1} | expansions: avg {:.1}, p50 {:.0}, p95 {:.0}, max {:.0}",
        avg_of(&lengths),
        percentile(&lengths, 0.5),
        percentile(&lengths, 0.95),
        avg_of(&path_nodes),
        avg_of(&expansions),
        percentile(&expansions, 0.5),
        percentile(&expansions, 0.95),
        percentile(&expansions, 1.0),
    );
    println!(
        "  single thread total {:.2} ms ({:.0} paths/s)",
        ms(single_total),
        path_count as f64 / single_total.as_secs_f64().max(1e-9)
    );

    // --- batch: 1 thread vs N threads ---------------------------------------
    let reference = graph.find_paths_nodes_batch(&pairs, limits);
    let run_batch = |threads: usize| -> (Duration, Vec<PathResult>) {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("failed to build rayon pool");
        let mut best = Duration::MAX;
        let mut last = Vec::new();
        for _ in 0..args.runs.max(1) {
            let started = Instant::now();
            let out = pool.install(|| graph.find_paths_nodes_batch(&pairs, limits));
            let elapsed = started.elapsed();
            if elapsed < best {
                best = elapsed;
            }
            last = out;
        }
        (best, last)
    };
    let report = |threads: usize, elapsed: Duration, out: &[PathResult]| -> f64 {
        let identical = out == reference.as_slice();
        let solved = out.iter().filter(|r| r.is_found()).count();
        let avg_us = us(elapsed) / path_count.max(1) as f64;
        println!(
            "  threads={:<2} | best total {:>8.2} ms | {:>7.2} us/path | {:>8.0} paths/s | solved {} | identical to 1-thread baseline: {}",
            threads,
            ms(elapsed),
            avg_us,
            path_count as f64 / elapsed.as_secs_f64().max(1e-9),
            solved,
            identical
        );
        avg_us
    };
    println!("\nbatch find_paths_nodes_batch (best of {} runs per config, warmup {}):", args.runs, args.warmup);
    let one_elapsed = single_total;
    match args.threads {
        Some(threads) => {
            let threads = threads.clamp(1, 256);
            let (elapsed, out) = run_batch(threads);
            let us_per_path = report(threads, elapsed, &out);
            let base_us = us(one_elapsed) / path_count.max(1) as f64;
            println!(
                "  scaling vs sequential loop: {:.2}x ({:.2} us/path -> {:.2} us/path, {:.0}% efficiency)",
                base_us / us_per_path.max(1e-9),
                base_us,
                us_per_path,
                base_us / us_per_path.max(1e-9) / threads as f64 * 100.0
            );
        }
        None => {
            let (one, one_out) = run_batch(1);
            let one_us = report(1, one, &one_out);
            if cpus > 1 {
                let (many, many_out) = run_batch(cpus);
                let many_us = report(cpus, many, &many_out);
                println!(
                    "  scaling: 1 -> {} threads: {:.2}x speedup ({:.0}% efficiency), {:.2} us/path -> {:.2} us/path, total {:.2} ms -> {:.2} ms",
                    cpus,
                    one_us / many_us.max(1e-9),
                    one_us / many_us.max(1e-9) / cpus as f64 * 100.0,
                    one_us,
                    many_us,
                    ms(one),
                    ms(many)
                );
            } else {
                println!("  scaling: only 1 CPU core available");
            }
        }
    }

    // --- point-to-point batch (nearest + A*) --------------------------------
    let points: Vec<([f32; 3], [f32; 3])> = (0..path_count.min(256))
        .map(|i| {
            let a = graph.node_position(pairs[i].0);
            let b = graph.node_position(pairs[i].1);
            // Offset the waypoints from the nodes to exercise nearest_node snapping.
            (
                [a[0] + 0.2, a[1] + 0.05, a[2] - 0.2],
                [b[0] - 0.15, b[1] + 0.05, b[2] + 0.1],
            )
        })
        .collect();
    let started = Instant::now();
    let point_paths = graph.find_paths_batch(&points, limits);
    let elapsed = started.elapsed();
    let solved = point_paths.iter().filter(|p| p.is_some()).count();
    println!(
        "\npoint-to-point batch find_paths_batch: {} queries, solved {} ({:.1}%), total {:.2} ms, {:.2} us/query",
        points.len(),
        solved,
        100.0 * solved as f64 / points.len().max(1) as f64,
        ms(elapsed),
        us(elapsed) / points.len().max(1) as f64
    );
}
