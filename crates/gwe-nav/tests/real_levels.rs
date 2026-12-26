//! The two real `level.ai` files of the project: `factory` (223 370 nodes,
//! version 10) and `labx8` (6 781 nodes). The tests skip themselves when the
//! game data is not available on the machine.

use gwe_nav::{NavGraph, NodeFilter, PathLimits, PathResult, SteepThreshold, HEADER_SIZE};

const LEVELS_ROOT: &str = "D:\\Games\\GlobalWarRust\\gamedata\\levels";

fn load(level: &str) -> Option<(NavGraph, usize)> {
    let path = format!("{LEVELS_ROOT}\\{level}\\level.ai");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("skipping {level}: cannot read {path}: {e}");
            return None;
        }
    };
    let len = bytes.len();
    let graph = NavGraph::parse_level_ai(&bytes).unwrap_or_else(|e| panic!("{level}: {e}"));
    Some((graph, len))
}

fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut state = seed | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

fn check_path(graph: &NavGraph, path: &gwe_nav::Path, from: u32, to: u32) {
    assert_eq!(path.nodes[0], from, "path must start at the source node");
    assert_eq!(
        *path.nodes.last().unwrap(),
        to,
        "path must end at the goal node"
    );
    for pair in path.nodes.windows(2) {
        let links = graph.node_links(pair[0]);
        assert!(
            links.contains(&pair[1]),
            "path step {} -> {} is not a graph link",
            pair[0],
            pair[1]
        );
    }
    let straight = {
        let a = graph.node_position(from);
        let b = graph.node_position(to);
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    };
    assert!(
        path.length + 1e-3 >= straight,
        "path {} m is shorter than the straight line {} m",
        path.length,
        straight
    );
    assert!((path.cost - path.length).abs() <= 1e-3 * path.length.max(1.0));
    assert!(path.nodes.len() >= 2);
}

struct SampleReport {
    solved: usize,
    unreachable: usize,
    limited: usize,
    total: usize,
}

fn sample_paths(graph: &NavGraph, count: usize, seed: u64) -> SampleReport {
    let limits = PathLimits::default();
    let mut next = rng(seed);
    let node_count = graph.node_count() as u64;
    let mut report = SampleReport {
        solved: 0,
        unreachable: 0,
        limited: 0,
        total: count,
    };
    for _ in 0..count {
        let from = (next() % node_count) as u32;
        let to = (next() % node_count) as u32;
        match graph.find_path(from, to, limits) {
            PathResult::Found(path) => {
                report.solved += 1;
                check_path(graph, &path, from, to);
            }
            PathResult::Unreachable => report.unreachable += 1,
            PathResult::LimitReached { .. } => report.limited += 1,
            PathResult::InvalidNode(id) => panic!("unexpected invalid node {id}"),
        }
    }
    report
}

fn check_positions_inside_aabb(graph: &NavGraph, level: &str) {
    let header = *graph.header();
    let margin = header.cell_size * 2.0 + 1.0;
    let mut bad = 0usize;
    for id in 0..graph.node_count() as u32 {
        let p = graph.node_position(id);
        let inside = (0..3).all(|axis| {
            p[axis] >= header.aabb_min[axis] - margin && p[axis] <= header.aabb_max[axis] + margin
        });
        if !inside {
            if bad < 5 {
                eprintln!("{level}: node {id} at {p:?} is outside the AABB");
            }
            bad += 1;
        }
    }
    assert_eq!(bad, 0, "{level}: {bad} nodes outside the AABB");
}

fn check_nearest_round_trip(graph: &NavGraph) {
    let mut next = rng(0xFEED_BEEF);
    let node_count = graph.node_count() as u64;
    for _ in 0..200 {
        let id = (next() % node_count) as u32;
        let p = graph.node_position(id);
        let found = graph
            .nearest_node(p, 1.0)
            .expect("node at its own position");
        let q = graph.node_position(found);
        let d = ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt();
        assert!(
            d <= 1e-3,
            "nearest_node({p:?}) = {found} at {q:?} ({d} m away)"
        );
    }
}

#[test]
fn factory_graph_structure() {
    let Some((graph, file_len)) = load("factory") else {
        return;
    };
    assert_eq!(graph.node_count(), 223_370);
    assert_eq!(graph.header().vertex_count, 223_370);
    assert_eq!(graph.header().version, 10);
    assert_eq!(graph.header().node_size(), Some(23));
    // The file is exactly the header plus the vertex array (no trailing data).
    assert_eq!(file_len, HEADER_SIZE + 223_370 * 23);
    assert!((graph.header().cell_size - 0.70).abs() < 1e-3);
    assert!((graph.header().cell_size_y - 31.069).abs() < 1e-2);

    let stats = graph.stats();
    assert_eq!(stats.nodes, 223_370);
    assert_eq!(stats.links_valid + stats.links_empty, 223_370 * 4);
    assert!(
        stats.links_valid > 223_370 * 3,
        "expected a dense graph, got {} links",
        stats.links_valid
    );
    assert_eq!(stats.max_degree, 4);
    assert!(
        stats.isolated_nodes < 223_370 / 100,
        "too many isolated nodes: {}",
        stats.isolated_nodes
    );
    // Every link points inside the vertex array.
    for id in 0..graph.node_count() as u32 {
        for link in graph.iter_links(id) {
            assert!(
                (link as usize) < graph.node_count(),
                "link {link} out of range"
            );
        }
    }
    check_positions_inside_aabb(&graph, "factory");
    eprintln!(
        "factory: {} nodes, links {} valid / {} empty, isolated {}, row_length {}",
        stats.nodes,
        stats.links_valid,
        stats.links_empty,
        stats.isolated_nodes,
        graph.row_length()
    );
}

#[test]
fn factory_random_pairs_are_mostly_connected() {
    let Some((graph, _)) = load("factory") else {
        return;
    };
    let report = sample_paths(&graph, 100, 0x0123_4567_89AB_CDEF);
    eprintln!(
        "factory random pairs: solved {} / {}, unreachable {}, limit reached {}",
        report.solved, report.total, report.unreachable, report.limited
    );
    assert!(
        report.solved * 2 >= report.total,
        "only {} of {} random pairs are connected",
        report.solved,
        report.total
    );
    check_nearest_round_trip(&graph);
}

#[test]
fn labx8_graph_structure_and_paths() {
    let Some((graph, file_len)) = load("labx8") else {
        return;
    };
    assert_eq!(graph.node_count(), 6_781);
    assert_eq!(graph.header().vertex_count, 6_781);
    assert_eq!(graph.header().version, 10);
    assert_eq!(file_len, HEADER_SIZE + 6_781 * 23);
    check_positions_inside_aabb(&graph, "labx8");
    let report = sample_paths(&graph, 100, 0x00C0_FFEE_1234_5678);
    eprintln!(
        "labx8 random pairs: solved {} / {}, unreachable {}, limit reached {}",
        report.solved, report.total, report.unreachable, report.limited
    );
    assert!(
        report.solved * 2 >= report.total,
        "only {} of {} random pairs are connected",
        report.solved,
        report.total
    );
    check_nearest_round_trip(&graph);

    // A point-to-point query from node positions with the default snap radius.
    let limits = PathLimits::default();
    let mut next = rng(42);
    let node_count = graph.node_count() as u64;
    let mut snapped = 0usize;
    for _ in 0..20 {
        let a = graph.node_position((next() % node_count) as u32);
        let b = graph.node_position((next() % node_count) as u32);
        if graph.find_path_points(a, b, limits).is_some() {
            snapped += 1;
        }
    }
    eprintln!("labx8 point-to-point queries solved: {snapped} / 20");
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[test]
fn labx8_steep_ring_floor_and_components() {
    let Some((graph, _)) = load("labx8") else {
        return;
    };
    // The whole level is one component, in both senses.
    assert_eq!(graph.weak_component_count(), 1);
    assert_eq!(graph.strong_component_count(), 1);
    assert_eq!(
        graph.can_reach(0, graph.node_count() as u32 - 1),
        Some(true)
    );

    // 8 steep links out of 23 267 (0.03 %), all height steps > 0.8 m.
    let stats = graph.steep_link_stats(&SteepThreshold::DEFAULT);
    assert_eq!(stats.links, 23_267);
    assert_eq!(stats.steep, 8, "expected 8 steep links on labx8");
    assert_eq!(stats.steep_by_dy, 8);
    assert_eq!(stats.steep_by_angle, 8);
    assert_eq!(
        graph.steep_link_stats(&SteepThreshold::dy_only(0.8)).steep,
        8
    );
    assert!(
        stats.max_dy > 8.0,
        "labx8 has a >8 m drop: {}",
        stats.max_dy
    );

    // Ring + floor selection around random nodes: the pick stays in the ring,
    // on the floor, and is deterministic for a fixed seed.
    let mut next = rng(0x5EED);
    let n = graph.node_count() as u64;
    let (min_r, max_r, tol) = (5.0f32, 16.0f32, 2.0f32);
    let mut ring_hits = 0usize;
    for _ in 0..300 {
        let id = (next() % n) as u32;
        let p = graph.node_position(id);
        let filter = NodeFilter::floor(p[1], tol);
        if let Some(hit) = graph.choose_ring_node(p, min_r, max_r, &filter, next()) {
            let q = graph.node_position(hit);
            let d = dist3(p, q);
            assert!(
                d >= min_r - 1e-3 && d <= max_r + 1e-3,
                "ring pick {hit} at {d} m"
            );
            assert!(
                (q[1] - p[1]).abs() <= tol + 1e-3,
                "floor pick {hit}: dy {} m",
                (q[1] - p[1]).abs()
            );
            let seed = 0xABCD_1234u64;
            assert_eq!(
                graph.choose_ring_node(p, min_r, max_r, &filter, seed),
                graph.choose_ring_node(p, min_r, max_r, &filter, seed)
            );
            ring_hits += 1;
        }
        if let Some(f) = graph.nearest_node_filtered(p, tol.max(1.0), &filter) {
            assert!((graph.node_position(f)[1] - p[1]).abs() <= tol + 1e-3);
        }
        // Default filter == legacy nearest_node.
        assert_eq!(
            graph.nearest_node_filtered(p, 3.0, &NodeFilter::default()),
            graph.nearest_node(p, 3.0)
        );
    }
    assert!(
        ring_hits > 50,
        "ring search must hit on most nodes, got {ring_hits}/300"
    );
}

#[test]
fn factory_components_steep_stats_and_fast_fail() {
    let Some((graph, _)) = load("factory") else {
        return;
    };
    // 17 weak components (physical islands), 109 strong components (directed).
    assert_eq!(graph.weak_component_count(), 17);
    assert_eq!(graph.strong_component_count(), 109);
    let stats = graph.steep_link_stats(&SteepThreshold::DEFAULT);
    assert_eq!(stats.links, 843_746);
    assert_eq!(stats.steep, 1_072, "expected 1072 steep links on factory");
    assert_eq!(stats.steep_by_dy, 783);
    assert_eq!(stats.steep_by_angle, 1_072);

    // Same strong component => a path always exists (unlimited budget).
    // Different components are NOT automatically unreachable: reachability is
    // directed on the condensation DAG (plan 58, G3). Distinct SCCs may still
    // be connected one way; only `can_reach == Some(false)` proves no path.
    let unlimited = PathLimits::default().max_expansions(0);
    let limits = PathLimits::default();
    let mut next = rng(0xC0FFEE);
    let n = graph.node_count() as u64;
    let mut same_checked = 0usize;
    let mut fail_checked = 0usize;
    for _ in 0..20_000 {
        let a = (next() % n) as u32;
        let b = (next() % n) as u32;
        if graph.strong_component(a) == graph.strong_component(b) {
            if same_checked < 4 {
                assert!(
                    graph.find_path(a, b, unlimited).is_found(),
                    "same strong component {a} -> {b} but no path found"
                );
                same_checked += 1;
            }
        } else {
            match graph.can_reach(a, b) {
                Some(false) => {
                    if fail_checked < 20 {
                        assert_eq!(graph.find_path(a, b, limits), PathResult::Unreachable);
                        fail_checked += 1;
                    }
                }
                Some(true) => {}
                None => {}
            }
        }
        if same_checked >= 4 && fail_checked >= 20 {
            break;
        }
    }
    assert!(
        same_checked >= 4 && fail_checked >= 20,
        "sample too small: same {same_checked}, fail {fail_checked}"
    );

    // A direct link between distinct SCCs is a directed path and the DAG
    // reachability bitset must say so.
    let mut cross_arcs = 0usize;
    for u in 0..graph.node_count() as u32 {
        let cu = graph.strong_component(u);
        for v in graph.iter_links(u) {
            if graph.strong_component(v) != cu {
                assert_eq!(graph.can_reach(u, v), Some(true), "cross-SCC arc {u} -> {v}");
                cross_arcs += 1;
            }
        }
    }
    assert!(cross_arcs > 0, "factory must have arcs between distinct SCCs");
    assert!(
        graph.find_path(8288, 8287, limits).is_found(),
        "8288 -> 8287 is a cross-SCC path (plan 58, G3)"
    );
}
