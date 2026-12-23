//! Benchmark of the wave-7 navigation options over a real X-Ray `level.ai`
//! graph: steep links, node filters (floor/component), ring selection, A* with
//! [`PathOptions`] and the component fast-fail, plus heap allocation counts
//! (a counting global allocator wraps the system one).
//!
//! Usage:
//!   nav_options_bench [--root DIR] [--level NAME] [--points N] [--pairs N]
//!                     [--min-r M] [--max-r M] [--y-tol M] [--seed S]
//!                     [--max-expansions E] [--max-path-nodes N]
//!                     [--heuristic-weight W] [--steep-penalty P]
//!
//! The A* limits default to the ones `gwe-headless::sim` uses (15 000
//! expansions, 512 path nodes, weight 1.5).

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gwe_nav::{NavGraph, NodeFilter, NodeId, PathLimits, PathOptions, PathResult, SteepThreshold};

// --- allocation counting allocator -----------------------------------------

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn alloc_counts() -> u64 {
    ALLOC_COUNT.load(Ordering::Relaxed)
}

// --- args ------------------------------------------------------------------

struct Args {
    root: String,
    level: String,
    points: usize,
    pairs: usize,
    min_r: f32,
    max_r: f32,
    y_tol: f32,
    seed: u64,
    max_expansions: u32,
    max_path_nodes: u32,
    heuristic_weight: f32,
    steep_penalty: f32,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            root: "D:\\Games\\GlobalWarRust".to_string(),
            level: "factory".to_string(),
            points: 500,
            pairs: 60,
            min_r: 5.0,
            max_r: 16.0,
            y_tol: 2.0,
            seed: 0x9E37_79B9_7F4A_7C15,
            max_expansions: 15_000,
            max_path_nodes: 512,
            heuristic_weight: 1.5,
            steep_penalty: 4.0,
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
            "--points" => args.points = value().parse().expect("--points expects a number"),
            "--pairs" => args.pairs = value().parse().expect("--pairs expects a number"),
            "--min-r" => args.min_r = value().parse().expect("--min-r expects a float"),
            "--max-r" => args.max_r = value().parse().expect("--max-r expects a float"),
            "--y-tol" => args.y_tol = value().parse().expect("--y-tol expects a float"),
            "--seed" => args.seed = value().parse().expect("--seed expects a number"),
            "--max-expansions" => {
                args.max_expansions = value().parse().expect("--max-expansions expects a number")
            }
            "--max-path-nodes" => {
                args.max_path_nodes = value().parse().expect("--max-path-nodes expects a number")
            }
            "--heuristic-weight" => {
                args.heuristic_weight = value().parse().expect("--heuristic-weight expects a float")
            }
            "--steep-penalty" => {
                args.steep_penalty = value().parse().expect("--steep-penalty expects a float")
            }
            "--help" | "-h" => {
                println!(
                    "nav_options_bench [--root DIR] [--level NAME] [--points N] [--pairs N] \
                     [--min-r M] [--max-r M] [--y-tol M] [--seed S] [--max-expansions E] \
                     [--max-path-nodes N] [--heuristic-weight W] [--steep-penalty P]"
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument {other}"),
        }
    }
    args
}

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
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

// --- A* reporting ----------------------------------------------------------

struct AstarSummary {
    label: String,
    solved: usize,
    unreachable: usize,
    limited: usize,
    invalid: usize,
    avg_us: f64,
    p50_us: f64,
    p95_us: f64,
    max_us: f64,
    avg_expansions: f64,
    avg_length: f64,
    avg_nodes: f64,
    steep_paths: usize,
    avg_steep_links: f64,
    allocs_per_query: f64,
    bytes_per_query: f64,
    results: Vec<PathResult>,
}

fn astar_run<F>(label: &str, queries: &[(NodeId, NodeId)], mut solve: F) -> AstarSummary
where
    F: FnMut(NodeId, NodeId) -> PathResult,
{
    let mut times = Vec::with_capacity(queries.len());
    let mut expansions = Vec::new();
    let mut lengths = Vec::new();
    let mut nodes = Vec::new();
    let mut steep_links = Vec::new();
    let mut results = Vec::with_capacity(queries.len());
    let mut solved = 0usize;
    let mut unreachable = 0usize;
    let mut limited = 0usize;
    let mut invalid = 0usize;
    let mut allocs = 0u64;
    let mut bytes = 0u64;
    for &(from, to) in queries {
        let a0 = alloc_counts();
        let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
        let started = Instant::now();
        let result = solve(from, to);
        let elapsed = started.elapsed();
        allocs += alloc_counts() - a0;
        bytes += ALLOC_BYTES.load(Ordering::Relaxed) - b0;
        times.push(us(elapsed));
        match &result {
            PathResult::Found(path) => {
                solved += 1;
                expansions.push(path.expansions as f64);
                lengths.push(path.length as f64);
                nodes.push(path.nodes.len() as f64);
                let s = path
                    .nodes
                    .windows(2)
                    .filter(|w| solve_is_steep(w[0], w[1]))
                    .count();
                steep_links.push(s as f64);
            }
            PathResult::Unreachable => unreachable += 1,
            PathResult::LimitReached { expansions: e, .. } => {
                limited += 1;
                expansions.push(*e as f64);
            }
            PathResult::InvalidNode(_) => invalid += 1,
        }
        results.push(result);
    }
    let mut sorted = times.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = queries.len().max(1) as f64;
    AstarSummary {
        label: label.to_string(),
        solved,
        unreachable,
        limited,
        invalid,
        avg_us: avg(&times),
        p50_us: percentile(&sorted, 0.5),
        p95_us: percentile(&sorted, 0.95),
        max_us: percentile(&sorted, 1.0),
        avg_expansions: avg(&expansions),
        avg_length: avg(&lengths),
        avg_nodes: avg(&nodes),
        steep_paths: steep_links.iter().filter(|&&s| s > 0.0).count(),
        avg_steep_links: avg(&steep_links),
        allocs_per_query: allocs as f64 / n,
        bytes_per_query: bytes as f64 / n,
        results,
    }
}

/// Steep check of a path step under the default threshold (computed from the
/// benchmark's cached geometry-free helper; set by `main` via a static graph).
static mut BENCH_GRAPH: *const NavGraph = std::ptr::null();

fn solve_is_steep(a: NodeId, b: NodeId) -> bool {
    // SAFETY: set once in `main` before any `astar_run`, graph outlives all runs.
    unsafe { (*BENCH_GRAPH).is_link_steep(a, b) }
}

fn print_summary(s: &AstarSummary) {
    println!(
        "  {:<26} solved {:>3} ({:>5.1}%) unreach {:>3} limit {:>3} | avg {:>8.2} us p50 {:>8.2} p95 {:>8.2} max {:>9.2} | exp avg {:>8.0} | len avg {:>6.1} m nodes {:>5.1} | steep paths {:>3} ({:>5.1}%), steep links {:>4.2} | allocs/query {:.2} ({:.0} B)",
        s.label,
        s.solved,
        100.0 * s.solved as f64 / (s.solved + s.unreachable + s.limited + s.invalid).max(1) as f64,
        s.unreachable,
        s.limited,
        s.avg_us,
        s.p50_us,
        s.p95_us,
        s.max_us,
        s.avg_expansions,
        s.avg_length,
        s.avg_nodes,
        s.steep_paths,
        100.0 * s.steep_paths as f64 / s.solved.max(1) as f64,
        s.avg_steep_links,
        s.allocs_per_query,
        s.bytes_per_query,
    );
}

fn main() {
    let args = parse_args();
    let file = PathBuf::from(&args.root)
        .join("gamedata")
        .join("levels")
        .join(&args.level)
        .join("level.ai");
    println!("== GWE nav options benchmark ==  level {}", args.level);
    println!("file: {}", file.display());
    let bytes =
        std::fs::read(&file).unwrap_or_else(|e| panic!("cannot read {}: {e}", file.display()));

    let t0 = Instant::now();
    let graph = NavGraph::parse_level_ai_lazy(&bytes).expect("level.ai parse failed");
    let parse_ms = ms(t0.elapsed());
    let t0 = Instant::now();
    graph.ensure_grid();
    let grid_ms = ms(t0.elapsed());
    let t0 = Instant::now();
    graph.ensure_components();
    let comp_ms = ms(t0.elapsed());
    unsafe {
        BENCH_GRAPH = &graph as *const NavGraph;
    }
    let header = *graph.header();
    let stats = graph.stats();
    let grid = graph.grid_info();
    println!(
        "parse: {:.2} ms | grid: {:.2} ms (cell {:.3} m, {} cells) | components: {:.2} ms | total {:.2} ms",
        parse_ms,
        grid_ms,
        grid.cell_size,
        grid.cell_count(),
        comp_ms,
        parse_ms + grid_ms + comp_ms
    );
    println!(
        "graph: nodes={} links={} isolated={} | weak components={} strong components={} | AABB y [{:.2}, {:.2}]",
        stats.nodes,
        stats.links_valid,
        stats.isolated_nodes,
        graph.weak_component_count(),
        graph.strong_component_count(),
        header.aabb_min[1],
        header.aabb_max[1]
    );
    // Component size distribution of the strong components (bench-only work).
    {
        let mut sizes = vec![0u32; graph.strong_component_count() as usize];
        for id in 0..graph.node_count() as u32 {
            sizes[graph.strong_component(id).unwrap() as usize] += 1;
        }
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let top: Vec<String> = sizes.iter().take(5).map(|s| s.to_string()).collect();
        println!("strong component sizes (top 5): {}", top.join(", "));
    }

    // --- steep link statistics ---------------------------------------------
    let t0 = Instant::now();
    let steep_default = graph.steep_link_stats(&SteepThreshold::DEFAULT);
    let steep_stats_us = us(t0.elapsed());
    let steep_dy_only = graph.steep_link_stats(&SteepThreshold::dy_only(0.8));
    let steep_angle_only = graph.steep_link_stats(&SteepThreshold::new(0.0, 45.0));
    println!(
        "steep links (default: |dy| > {:.1} m or slope > {:.0} deg): {:.2} us | {} of {} links = {:.3}% | by dy {} ({:.3}%), by angle {} ({:.3}%) | max dy {:.2} m, max slope {:.1} deg",
        SteepThreshold::DEFAULT.max_dy,
        SteepThreshold::DEFAULT.max_angle_deg,
        steep_stats_us,
        steep_default.steep,
        steep_default.links,
        100.0 * steep_default.steep as f64 / steep_default.links.max(1) as f64,
        steep_default.steep_by_dy,
        100.0 * steep_default.steep_by_dy as f64 / steep_default.links.max(1) as f64,
        steep_default.steep_by_angle,
        100.0 * steep_default.steep_by_angle as f64 / steep_default.links.max(1) as f64,
        steep_default.max_dy,
        steep_default.max_angle_deg
    );
    println!(
        "  dy-only (0.8 m): {} ({:.3}%) | angle-only (>45 deg): {} ({:.3}%)",
        steep_dy_only.steep,
        100.0 * steep_dy_only.steep as f64 / steep_dy_only.links.max(1) as f64,
        steep_angle_only.steep,
        100.0 * steep_angle_only.steep as f64 / steep_angle_only.links.max(1) as f64
    );

    let mut rng = Rng(args.seed | 1);
    let n = graph.node_count() as u64;

    // --- nearest_node vs filtered nearest ----------------------------------
    let mut points: Vec<([f32; 3], f32, u32)> = Vec::with_capacity(args.points);
    for _ in 0..args.points {
        let id = (rng.next_u64() % n) as NodeId;
        let p = graph.node_position(id);
        let q = [p[0] + 0.2, p[1] + 0.1, p[2] - 0.15];
        points.push((q, p[1], graph.weak_component(id).unwrap()));
    }
    // Warmup.
    for &(q, y, c) in points.iter().take(32) {
        let _ = graph.nearest_node(q, 3.0);
        let _ = graph.nearest_node_filtered(q, 3.0, &NodeFilter::floor(y, args.y_tol).component(c));
    }

    let mut mismatches_default = 0usize;
    let mut floor_violations = 0usize;
    let mut different_from_nearest = 0usize;
    for &(q, y, _) in &points {
        let plain = graph.nearest_node(q, 3.0);
        let filtered = graph.nearest_node_filtered(q, 3.0, &NodeFilter::default());
        if plain != filtered {
            mismatches_default += 1;
        }
        let floor = NodeFilter::floor(y, args.y_tol);
        if let Some(id) = graph.nearest_node_filtered(q, 3.0, &floor) {
            if (graph.node_position(id)[1] - y).abs() > args.y_tol + 1e-3 {
                floor_violations += 1;
            }
        }
        if plain.is_some() && graph.nearest_node_filtered(q, 3.0, &floor) != plain {
            different_from_nearest += 1;
        }
    }

    let run_nearest = |label: &str, mut f: Box<dyn FnMut([f32; 3], f32, u32) -> Option<NodeId>>| {
        let mut times = Vec::with_capacity(points.len());
        let a0 = alloc_counts();
        let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
        let mut hits = 0usize;
        for &(q, y, c) in &points {
            let started = Instant::now();
            if f(q, y, c).is_some() {
                hits += 1;
            }
            times.push(us(started.elapsed()));
        }
        let allocs = (alloc_counts() - a0) as f64 / points.len().max(1) as f64;
        let bytes = (ALLOC_BYTES.load(Ordering::Relaxed) - b0) as f64 / points.len().max(1) as f64;
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "  {:<34} hits {:>4} ({:>5.1}%) | avg {:>7.3} us p50 {:>7.3} p95 {:>7.3} max {:>8.3} | allocs/call {:.2} ({:.0} B)",
            label,
            hits,
            100.0 * hits as f64 / points.len().max(1) as f64,
            avg(&times),
            percentile(&times, 0.5),
            percentile(&times, 0.95),
            percentile(&times, 1.0),
            allocs,
            bytes
        );
    };
    println!(
        "\nnearest_node vs nearest_node_filtered ({} points near random nodes, snap 3 m, floor tolerance {:.1} m):",
        points.len(),
        args.y_tol
    );
    run_nearest(
        "nearest_node (legacy)",
        Box::new(|q, _, _| graph.nearest_node(q, 3.0)),
    );
    run_nearest(
        "filtered (NodeFilter::default)",
        Box::new(|q, _, _| graph.nearest_node_filtered(q, 3.0, &NodeFilter::default())),
    );
    run_nearest(
        "filtered (floor)",
        Box::new(|q, y, _| graph.nearest_node_filtered(q, 3.0, &NodeFilter::floor(y, args.y_tol))),
    );
    run_nearest(
        "filtered (floor+component)",
        Box::new(|q, y, c| {
            graph.nearest_node_filtered(q, 3.0, &NodeFilter::floor(y, args.y_tol).component(c))
        }),
    );
    println!(
        "  consistency: default-filter != legacy: {} | floor violations: {} | floor pick != legacy pick: {}",
        mismatches_default, floor_violations, different_from_nearest
    );

    // --- ring selection ----------------------------------------------------
    println!(
        "\nring selection ({} nodes, ring [{:.1}, {:.1}] m, floor tolerance {:.1} m):",
        points.len(),
        args.min_r,
        args.max_r,
        args.y_tol
    );
    let run_ring =
        |label: &str, mut f: Box<dyn FnMut([f32; 3], f32, u32, u64) -> Option<NodeId>>| {
            let mut times = Vec::with_capacity(points.len());
            let a0 = alloc_counts();
            let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
            let mut hits = 0usize;
            let mut bound_violations = 0usize;
            let mut floor_violations = 0usize;
            let mut deterministic = true;
            for (i, &(q, y, c)) in points.iter().enumerate() {
                let seed = args.seed.wrapping_add(i as u64 * 0x9E37_79B9);
                let started = Instant::now();
                let got = f(q, y, c, seed);
                times.push(us(started.elapsed()));
                if let Some(id) = got {
                    hits += 1;
                    let p = graph.node_position(id);
                    let d = dist3(p, q);
                    if d < args.min_r - 1e-3 || d > args.max_r + 1e-3 {
                        bound_violations += 1;
                    }
                    if (p[1] - y).abs() > args.y_tol + 1e-3 {
                        floor_violations += 1;
                    }
                    if f(q, y, c, seed) != got {
                        deterministic = false;
                    }
                }
            }
            let allocs = (alloc_counts() - a0) as f64 / points.len().max(1) as f64;
            let bytes =
                (ALLOC_BYTES.load(Ordering::Relaxed) - b0) as f64 / points.len().max(1) as f64;
            times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
            "  {:<34} hits {:>4} ({:>5.1}%) | avg {:>7.3} us p50 {:>7.3} p95 {:>7.3} max {:>8.3} | allocs/call {:.2} ({:.0} B) | out-of-ring {} floor-viol {} deterministic {}",
            label,
            hits,
            100.0 * hits as f64 / points.len().max(1) as f64,
            avg(&times),
            percentile(&times, 0.5),
            percentile(&times, 0.95),
            percentile(&times, 1.0),
            allocs,
            bytes,
            bound_violations,
            floor_violations,
            deterministic
        );
        };
    run_ring(
        "nearest_node_in_ring (floor)",
        Box::new(|q, y, _, _| {
            graph.nearest_node_in_ring(q, args.min_r, args.max_r, &NodeFilter::floor(y, args.y_tol))
        }),
    );
    run_ring(
        "choose_ring_node (floor, seed)",
        Box::new(|q, y, _, seed| {
            graph.choose_ring_node(
                q,
                args.min_r,
                args.max_r,
                &NodeFilter::floor(y, args.y_tol),
                seed,
            )
        }),
    );
    run_ring(
        "choose_ring_node (floor+component)",
        Box::new(|q, y, c, seed| {
            graph.choose_ring_node(
                q,
                args.min_r,
                args.max_r,
                &NodeFilter::floor(y, args.y_tol).component(c),
                seed,
            )
        }),
    );
    // Recycled buffer: ring_nodes_into allocates nothing after warm-up.
    let mut ring_buf: Vec<NodeId> = Vec::with_capacity(64);
    let mut ring_counts = Vec::with_capacity(points.len());
    for &(q, y, _) in points.iter().take(32) {
        graph.ring_nodes_into(
            q,
            args.min_r,
            args.max_r,
            &NodeFilter::floor(y, args.y_tol),
            &mut ring_buf,
            0,
        );
    }
    let a0 = alloc_counts();
    let mut ring_candidates = 0usize;
    for &(q, y, _) in &points {
        ring_candidates += graph.ring_nodes_into(
            q,
            args.min_r,
            args.max_r,
            &NodeFilter::floor(y, args.y_tol),
            &mut ring_buf,
            0,
        );
        ring_counts.push(ring_buf.len() as f64);
    }
    let ring_allocs = (alloc_counts() - a0) as f64 / points.len().max(1) as f64;
    println!(
        "  ring_nodes_into (reused buffer)       total candidates {}, avg {:.1}, max {}, allocs/call after warm-up {:.2}",
        ring_candidates,
        avg(&ring_counts),
        ring_counts.iter().cloned().fold(0.0, f64::max),
        ring_allocs
    );

    // --- A* pair sets ------------------------------------------------------
    let limits = PathLimits::default()
        .max_expansions(args.max_expansions)
        .max_path_nodes(args.max_path_nodes)
        .heuristic_weight(args.heuristic_weight);
    // Same-floor pairs in the sim's ring shape: random origin, ring pick on the
    // same floor inside [min_r, max_r].
    let mut ring_pairs: Vec<(NodeId, NodeId)> = Vec::with_capacity(args.pairs);
    let mut attempts = 0usize;
    while ring_pairs.len() < args.pairs && attempts < args.pairs * 50 {
        attempts += 1;
        let a = (rng.next_u64() % n) as NodeId;
        let p = graph.node_position(a);
        let filter = NodeFilter::floor(p[1], args.y_tol);
        if let Some(b) = graph.choose_ring_node(p, args.min_r, args.max_r, &filter, rng.next_u64())
        {
            ring_pairs.push((a, b));
        }
    }
    let mut random_pairs: Vec<(NodeId, NodeId)> = Vec::with_capacity(args.pairs);
    for _ in 0..args.pairs {
        random_pairs.push((
            (rng.next_u64() % n) as NodeId,
            (rng.next_u64() % n) as NodeId,
        ));
    }
    let mut cross_pairs: Vec<(NodeId, NodeId)> = Vec::new();
    for _ in 0..200_000 {
        if cross_pairs.len() >= args.pairs {
            break;
        }
        let a = (rng.next_u64() % n) as NodeId;
        let b = (rng.next_u64() % n) as NodeId;
        if graph.can_reach(a, b) == Some(false) {
            cross_pairs.push((a, b));
        }
    }

    let opts_neutral = PathOptions::default();
    let opts_forbid = PathOptions::new().forbid_steep();
    let opts_penalty = PathOptions::new().steep_penalty(args.steep_penalty);
    let opts_dy_only_forbid = PathOptions::new()
        .forbid_steep()
        .steep_threshold(SteepThreshold::dy_only(0.8));

    println!(
        "\nA* limits: max_expansions={} max_path_nodes={} weight={} | steep_penalty={}",
        limits.max_expansions, limits.max_path_nodes, limits.heuristic_weight, args.steep_penalty
    );

    // Warm up the thread-local SearchContext: the first path query allocates
    // the per-node state array (~16 B per node), which must not pollute the
    // first measured mode.
    if let Some(&(a, b)) = ring_pairs.first().or_else(|| random_pairs.first()) {
        for _ in 0..4 {
            let _ = graph.find_path(a, b, limits);
            let _ = graph.find_path_with_options(a, b, limits, &opts_neutral);
            let _ = graph.find_path_with_options(a, b, limits, &opts_forbid);
        }
    }

    for (set_name, pairs) in [
        ("same-floor ring pairs", &ring_pairs),
        ("random node pairs", &random_pairs),
    ] {
        println!("\nA* over {} {}:", pairs.len(), set_name);
        let legacy = astar_run("legacy find_path", pairs, |a, b| {
            graph.find_path(a, b, limits)
        });
        let neutral = astar_run("options default (neutral)", pairs, |a, b| {
            graph.find_path_with_options(a, b, limits, &opts_neutral)
        });
        let forbid = astar_run("allow_steep = false", pairs, |a, b| {
            graph.find_path_with_options(a, b, limits, &opts_forbid)
        });
        let dy_only = astar_run("forbid steep (dy > 0.8 only)", pairs, |a, b| {
            graph.find_path_with_options(a, b, limits, &opts_dy_only_forbid)
        });
        let penalty = astar_run(
            &format!("steep_penalty = {:.1}", args.steep_penalty),
            pairs,
            |a, b| graph.find_path_with_options(a, b, limits, &opts_penalty),
        );
        for s in [&legacy, &neutral, &forbid, &dy_only, &penalty] {
            print_summary(s);
        }
        println!(
            "  neutral-options overhead vs legacy find_path: {:+.2}% avg, {:+.2}% p95 | neutral results identical to legacy: {}",
            100.0 * (neutral.avg_us / legacy.avg_us.max(1e-9) - 1.0),
            100.0 * (neutral.p95_us / legacy.p95_us.max(1e-9) - 1.0),
            neutral.results == legacy.results
        );
    }

    // --- component fast-fail ----------------------------------------------
    if !cross_pairs.is_empty() {
        println!(
            "\ncomponent fast-fail over {} pairs with can_reach == false:",
            cross_pairs.len()
        );
        let timed = astar_run("cross-component find_path", &cross_pairs, |a, b| {
            graph.find_path(a, b, limits)
        });
        print_summary(&timed);
        let all_unreachable = timed.unreachable == cross_pairs.len();
        println!(
            "  all Unreachable: {} | avg {:>7.3} us (0 expansions, O(1) reachability bit test)",
            all_unreachable, timed.avg_us
        );
    }

    // --- batch API ---------------------------------------------------------
    println!("\nbatch API on {} same-floor ring pairs:", ring_pairs.len());
    let t0 = Instant::now();
    let batch_legacy = graph.find_paths_nodes_batch(&ring_pairs, limits);
    let legacy_ms = ms(t0.elapsed());
    let t0 = Instant::now();
    let batch_forbid = graph.find_paths_nodes_batch_with_options(&ring_pairs, limits, &opts_forbid);
    let forbid_ms = ms(t0.elapsed());
    let t0 = Instant::now();
    let batch_forbid_again =
        graph.find_paths_nodes_batch_with_options(&ring_pairs, limits, &opts_forbid);
    let forbid_ms2 = ms(t0.elapsed());
    let forbid_matches_single = ring_pairs.iter().enumerate().all(|(i, &(a, b))| {
        batch_forbid[i] == graph.find_path_with_options(a, b, limits, &opts_forbid)
    });
    println!(
        "  legacy batch {:.2} ms | forbid-steep batch {:.2} ms (rerun {:.2} ms) | deterministic {} | equals single queries {}",
        legacy_ms,
        forbid_ms,
        forbid_ms2,
        batch_forbid == batch_forbid_again,
        forbid_matches_single
    );
    let batch_solved = batch_legacy.iter().filter(|r| r.is_found()).count();
    let forbid_solved = batch_forbid.iter().filter(|r| r.is_found()).count();
    println!(
        "  solved: legacy {} / {}, forbid-steep {} / {}",
        batch_solved,
        ring_pairs.len(),
        forbid_solved,
        ring_pairs.len()
    );
}
