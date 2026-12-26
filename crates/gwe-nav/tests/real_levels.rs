//! The two real `level.ai` files of the project: `factory` (223 370 nodes,
//! version 10) and `labx8` (6 781 nodes). The tests skip themselves when the
//! game data is not available on the machine — unless `GWE_NAV_STRICT_LEVELS`
//! is set (non-empty and not `0`): in strict mode a missing file or a load
//! error fails the test instead of turning into a silent pass (plan 58, G7).
//!
//! The level root is `GWE_NAV_LEVELS_ROOT` when set, then the two project
//! checkouts (`D:\Games\GlobalWarRust\gamedata\levels`,
//! `C:\Games\stalker\GW\GlobalWar\gamedata\levels`).

use gwe_nav::{
    decode_plane_normal, plane_slope_deg, NavGraph, NearestStats, NodeFilter, PathLimits,
    PathOptions, PathResult, SteepThreshold, HEADER_SIZE,
};

const LEVEL_ROOTS: [&str; 2] = [
    "D:\\Games\\GlobalWarRust\\gamedata\\levels",
    "C:\\Games\\stalker\\GW\\GlobalWar\\gamedata\\levels",
];

/// Strict mode: a missing level file must fail the test instead of skipping.
fn strict_levels() -> bool {
    std::env::var("GWE_NAV_STRICT_LEVELS")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

fn load(level: &str) -> Option<(NavGraph, usize)> {
    let mut roots: Vec<String> = Vec::new();
    if let Ok(root) = std::env::var("GWE_NAV_LEVELS_ROOT") {
        if !root.is_empty() {
            roots.push(root);
        }
    }
    roots.extend(LEVEL_ROOTS.iter().map(|s| s.to_string()));
    let mut tried = Vec::new();
    for root in &roots {
        let path = format!("{root}\\{level}\\level.ai");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let len = bytes.len();
                // A file that exists but does not parse is always a failure.
                let graph = NavGraph::parse_level_ai(&bytes)
                    .unwrap_or_else(|e| panic!("{level}: cannot parse {path}: {e}"));
                return Some((graph, len));
            }
            Err(e) => tried.push(format!("{path} ({e})")),
        }
    }
    if strict_levels() {
        panic!(
            "{level}: level.ai is required (GWE_NAV_STRICT_LEVELS is set) but was not loaded; tried: {}",
            tried.join("; ")
        );
    }
    eprintln!(
        "skipping {level}: cannot read level.ai; tried: {}",
        tried.join("; ")
    );
    None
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
// --- plan 58B: strict profile (G2), far queries (G6), plane code (G7) --------

#[test]
fn labx8_strict_profile_rejects_the_steep_separated_pair_without_expansions() {
    let Some((graph, _)) = load("labx8") else {
        return;
    };
    let default = PathOptions::default();
    let forbid = PathOptions::new().forbid_steep();
    let limits = PathLimits::default();

    // The whole level is one SCC; the 8 steep links split it into 5 SCCs when
    // they are forbidden (plan 58, G2).
    assert_eq!(graph.strong_component_count(), 1);
    let builds_before = graph.profile_index_builds();
    assert_eq!(graph.strong_component_count_with_options(&forbid), 5);
    assert_eq!(
        graph.profile_index_builds(),
        builds_before + 1,
        "the restricted index is built once per policy"
    );
    assert_ne!(
        graph.strong_component_with_options(5206, &forbid),
        graph.strong_component_with_options(3464, &forbid)
    );

    // Default profile: the pair is reachable in both directions.
    assert_eq!(graph.can_reach_with_options(5206, 3464, &default), Some(true));
    assert_eq!(graph.can_reach_with_options(3464, 5206, &default), Some(true));
    assert!(graph.find_path(5206, 3464, limits).is_found());
    assert!(graph.find_path(3464, 5206, limits).is_found());

    // Strict profile: no directed path either way, rejected before any
    // expansion. Before the cache the strict A* spent 5 485 expansions on
    // 5206 -> 3464 and answered `Unreachable`; with one expansion allowed an
    // A* that ran would answer `LimitReached { expansions: 1, .. }`.
    for (a, b) in [(5206u32, 3464u32), (3464, 5206)] {
        assert_eq!(
            graph.can_reach_with_options(a, b, &forbid),
            Some(false),
            "{a} -> {b}"
        );
        assert_eq!(
            graph.find_path_with_options(a, b, limits, &forbid),
            PathResult::Unreachable,
            "{a} -> {b}"
        );
        assert_eq!(
            graph.find_path_with_options(a, b, limits.max_expansions(1), &forbid),
            PathResult::Unreachable,
            "{a} -> {b} must cost zero expansions"
        );
    }
    // A pair inside one strict SCC still routes without steep links.
    let path = graph
        .find_path_with_options(5206, 5289, limits, &forbid)
        .path()
        .expect("flat neighbour inside the same strict SCC");
    assert_eq!(path.nodes[0], 5206);
    assert_eq!(*path.nodes.last().unwrap(), 5289);
    assert_eq!(path.steep_link_count(&graph, &SteepThreshold::DEFAULT), 0);
    // Repeated queries reuse the cached index.
    let builds = graph.profile_index_builds();
    for _ in 0..8 {
        assert_eq!(graph.can_reach_with_options(5206, 3464, &forbid), Some(false));
    }
    assert_eq!(graph.profile_index_builds(), builds);
}

#[test]
fn factory_strict_profile_rejects_steep_separated_pair_without_expansions() {
    let Some((graph, _)) = load("factory") else {
        return;
    };
    let forbid = PathOptions::new().forbid_steep();
    let limits = PathLimits::default();

    // 109 SCCs with every link, 307 without the steep ones.
    assert_eq!(graph.strong_component_count(), 109);
    assert_eq!(graph.strong_component_count_with_options(&forbid), 307);

    // 6210 -> 3223: a default path exists; the strict profile separates it.
    assert!(graph.find_path(6210, 3223, limits).is_found());
    assert_eq!(graph.can_reach_with_options(6210, 3223, &forbid), Some(false));
    assert_eq!(
        graph.find_path_with_options(6210, 3223, limits, &forbid),
        PathResult::Unreachable
    );
    // Before the cache the strict A* hit the 15 000 expansion limit on this
    // pair (plan 58, G2); `Unreachable` with one expansion allowed proves the
    // pair is now rejected before the search.
    assert_eq!(
        graph.find_path_with_options(6210, 3223, limits.max_expansions(1), &forbid),
        PathResult::Unreachable
    );
    // The reverse direction stays reachable under the strict profile: the
    // check is directed reachability, not component inequality.
    assert_eq!(graph.can_reach_with_options(3223, 6210, &forbid), Some(true));
    let path = graph
        .find_path_with_options(3223, 6210, limits, &forbid)
        .path()
        .expect("reverse strict path");
    assert_eq!(path.steep_link_count(&graph, &SteepThreshold::DEFAULT), 0);
}

#[test]
fn factory_far_nearest_queries_do_not_walk_the_grid() {
    let Some((graph, _)) = load("factory") else {
        return;
    };
    let info = graph.grid_info();
    // The reference numbers below assume the 242 x 232 grid of the level.
    assert_eq!((info.cells_x, info.cells_z), (242, 232), "{info:?}");
    // Before the fix a far point was clamped to the corner cell and the ring
    // walk probed 1 + 8 * sum(1..=241) = 233 289 cell slots (all 56 144 cells,
    // 223 370 node checks) because the lower bound stayed zero.
    let max_ring = info.cells_x.max(info.cells_z) as u64 - 1;
    let old_cell_slots = 1 + 8 * (max_ring * (max_ring + 1) / 2);
    assert_eq!(old_cell_slots, 233_289);

    let box_bounds = info.xz_bounds();
    let far = [box_bounds[1][0] + 1.0e6, 0.0, box_bounds[1][1] + 1.0e6];
    // Far XZ with a finite snap radius: rejected by the box check, 0 cells.
    let (id, stats) = graph.nearest_node_with_stats(far, 3.0);
    assert_eq!(id, None);
    assert_eq!(
        stats,
        NearestStats::default(),
        "a far query must not touch the grid (was 233 289 cell slots)"
    );
    let (id, stats) = graph.nearest_node_filtered_with_stats(far, 3.0, &NodeFilter::floor(0.0, 2.0));
    assert_eq!(id, None);
    assert_eq!(stats, NearestStats::default());
    // Unreachable height with a finite radius: 0 cells as well.
    let (id, stats) = graph.nearest_node_with_stats([0.0, 1.0e5, 0.0], 3.0);
    assert_eq!(id, None);
    assert_eq!(stats.cells_scanned, 0);

    // Unlimited radius still finds the true nearest node, but scans only a
    // corner of the grid instead of every cell.
    let (id, stats) = graph.nearest_node_with_stats(far, 0.0);
    let id = id.expect("nearest node");
    assert!(
        stats.cells_scanned < info.cell_count() / 8,
        "unlimited far query scanned {stats:?} of {} cells",
        info.cell_count()
    );
    let mut best = (f32::INFINITY, u32::MAX);
    for n in 0..graph.node_count() as u32 {
        let p = graph.node_position(n);
        let dx = p[0] - far[0];
        let dy = p[1] - far[1];
        let dz = p[2] - far[2];
        let d = dx * dx + dy * dy + dz * dz;
        if d < best.0 || (d == best.0 && n < best.1) {
            best = (d, n);
        }
    }
    assert_eq!(id, best.1, "the unlimited far query must return the brute-force nearest node");

    // A query right on a node still costs a single cell.
    let node_pos = graph.node_position(100_000);
    let (found, stats) = graph.nearest_node_with_stats(node_pos, 3.0);
    assert_eq!(found, Some(100_000));
    assert_eq!(stats.cells_scanned, 1, "{stats:?}");
}

#[test]
fn labx8_plane_code_is_a_normal_not_a_floor_id() {
    let Some((graph, _)) = load("labx8") else {
        return;
    };
    // 1 280 nodes share plane code 126 while spanning ~29 m of height: the code
    // is the flat-floor normal (0, 1, 0), not a floor identifier (plan 58, G7).
    let mut count = 0usize;
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    let mut low_node = None;
    let mut high_node = None;
    for id in 0..graph.node_count() as u32 {
        if graph.node_plane(id) == Some(126) {
            count += 1;
            let y = graph.node_position(id)[1];
            lo = lo.min(y);
            hi = hi.max(y);
            if y < -30.0 && low_node.is_none() {
                low_node = Some(id);
            }
            if y > -12.0 && high_node.is_none() {
                high_node = Some(id);
            }
        }
    }
    assert_eq!(count, 1_280, "plane 126 node count changed");
    assert!((lo - (-36.72)).abs() < 0.05, "lowest plane 126 node at {lo}");
    assert!((hi - (-7.90)).abs() < 0.05, "highest plane 126 node at {hi}");
    assert!(hi - lo > 20.0, "one plane code spans {:.2} m of height", hi - lo);

    let flat = decode_plane_normal(126);
    assert!(
        flat[0].abs() < 1e-4 && (flat[1] - 1.0).abs() < 1e-4 && flat[2].abs() < 1e-4,
        "{flat:?}"
    );
    assert!(plane_slope_deg(126) < 0.01, "{}", plane_slope_deg(126));
    // A ramp/wall code is not vertical.
    assert!(plane_slope_deg(0x1FBF) > 44.0 && plane_slope_deg(0x1FBF) < 46.0);

    // The exact-equality filter matches both parallel "platforms": the same
    // code is accepted at two heights ~29 m apart.
    let low = low_node.expect("low plane-126 node");
    let high = high_node.expect("high plane-126 node");
    for id in [low, high] {
        let p = graph.node_position(id);
        let hit = graph
            .nearest_node_filtered(p, 3.0, &NodeFilter::new().plane(126))
            .expect("plane 126 node at its own position");
        assert_eq!(graph.node_plane(hit), Some(126));
        assert_eq!(graph.node_plane_normal(id), Some(flat));
    }
    assert!(graph.node_position(high)[1] - graph.node_position(low)[1] > 20.0);

    // The height band is what separates the storeys: the plane filter alone
    // keeps matching the other platform's code, the band rejects it.
    let high_pos = graph.node_position(high);
    let same_floor = NodeFilter::floor(high_pos[1], 2.0).plane(126);
    let hit = graph
        .nearest_node_filtered(high_pos, 5.0, &same_floor)
        .expect("plane 126 node on the same floor band");
    assert!((graph.node_position(hit)[1] - high_pos[1]).abs() <= 2.0 + 1e-3);
    let wrong_floor = NodeFilter::floor(graph.node_position(low)[1], 2.0).plane(126);
    assert_eq!(
        graph.nearest_node_filtered(high_pos, 5.0, &wrong_floor),
        None,
        "the low floor band cannot reach the high platform"
    );
}
