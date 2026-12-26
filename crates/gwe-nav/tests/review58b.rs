//! Plan 58B regression tests: strict-profile reachability cache and masked
//! checks (G2), far-outside nearest-node queries and work counters (G6),
//! `level.ai` resource validation and `plane` normal decoding (G7).
//!
//! Real-level counterparts live in `real_levels.rs`.

use gwe_nav::{
    decode_plane_normal, plane_slope_deg, NavError, NavGraph, NearestStats, NodeDef, NodeFilter,
    PathLimits, PathOptions, PathResult, SteepThreshold, HEADER_SIZE, INVALID_NODE, MAX_LINKS,
};

fn def(pos: [f32; 3], links: &[u32]) -> NodeDef {
    let mut arr = [INVALID_NODE; MAX_LINKS];
    for (slot, &link) in links.iter().take(MAX_LINKS).enumerate() {
        arr[slot] = link;
    }
    NodeDef {
        position: pos,
        links: arr,
    }
}

fn no_links(pos: [f32; 3]) -> NodeDef {
    def(pos, &[])
}

fn one_link(pos: [f32; 3], to: u32) -> NodeDef {
    def(pos, &[to])
}

fn graph_from(defs: &[NodeDef], aabb_min: [f32; 3], aabb_max: [f32; 3]) -> NavGraph {
    NavGraph::from_nodes(0.5, 4.0, aabb_min, aabb_max, defs).expect("graph")
}

fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

// --- G2: strict-profile reachability and masked checks ----------------------

/// 0 -> 1 -> 2, a 2 m step between 2 and 3 (steep in both directions),
/// 3 -> 4 -> 5 on the upper floor.
fn steep_step_graph() -> NavGraph {
    let defs = [
        one_link([0.0, 0.0, 0.0], 1),
        one_link([1.0, 0.0, 0.0], 2),
        one_link([2.0, 0.0, 0.0], 3), // 2 -> 3: dy 2 m, horizontal 1 m: steep
        def([3.0, 2.0, 0.0], &[2, 4]), // 3 -> 2 steep, 3 -> 4 flat
        one_link([4.0, 2.0, 0.0], 5),
        no_links([5.0, 2.0, 0.0]),
    ];
    graph_from(&defs, [0.0, 0.0, 0.0], [6.0, 4.0, 2.0])
}

#[test]
fn strict_profile_rejects_separated_pairs_with_zero_expansions() {
    let graph = steep_step_graph();
    let default = PathOptions::default();
    let forbid = PathOptions::new().forbid_steep();
    let limits = PathLimits::default();

    // Default profile: 2 and 3 share an SCC, 0 reaches 5, the reverse does not.
    assert_eq!(graph.can_reach_with_options(2, 3, &default), Some(true));
    assert_eq!(graph.can_reach_with_options(3, 2, &default), Some(true));
    assert_eq!(graph.can_reach_with_options(0, 5, &default), Some(true));
    assert_eq!(graph.can_reach_with_options(5, 0, &default), Some(false));
    assert!(graph.find_path_with_options(0, 5, limits, &default).is_found());
    assert_eq!(
        graph.find_path_with_options(0, 5, limits.max_expansions(1), &default),
        PathResult::LimitReached {
            expansions: 1,
            best_node: 1,
            best_dist: 20.0f32.sqrt(),
        },
        "the default profile does enter the A* on this pair"
    );

    // Strict profile: the steep step separates the two sides in both directions.
    // The remaining strict graph is acyclic (0 -> 1 -> 2, 3 -> 2, 3 -> 4 -> 5),
    // so every node is its own component.
    assert_eq!(graph.strong_component_count_with_options(&forbid), 6);
    assert_ne!(
        graph.strong_component_with_options(2, &forbid),
        graph.strong_component_with_options(3, &forbid)
    );
    for (a, b) in [(2u32, 3u32), (3, 2), (0, 5), (5, 0)] {
        assert_eq!(
            graph.can_reach_with_options(a, b, &forbid),
            Some(false),
            "strict {a} -> {b}"
        );
        assert_eq!(
            graph.find_path_with_options(a, b, limits, &forbid),
            PathResult::Unreachable,
            "strict {a} -> {b}"
        );
        // One expansion allowed: a query that reached the A* would answer
        // `LimitReached { expansions: 1, .. }`; `Unreachable` proves the pair
        // was rejected before a single expansion (plan 58 G2).
        assert_eq!(
            graph.find_path_with_options(a, b, limits.max_expansions(1), &forbid),
            PathResult::Unreachable,
            "strict {a} -> {b} must not spend expansions"
        );
    }

    // Pairs that stay inside one strict SCC still route.
    assert_eq!(graph.can_reach_with_options(0, 2, &forbid), Some(true));
    assert_eq!(graph.can_reach_with_options(3, 5, &forbid), Some(true));
    assert_eq!(
        graph
            .find_path_with_options(0, 2, limits, &forbid)
            .path()
            .expect("0 -> 2")
            .nodes,
        vec![0, 1, 2]
    );
    // Invalid ids stay `None`.
    assert_eq!(graph.can_reach_with_options(0, 99, &forbid), None);
    assert_eq!(graph.can_reach_with_options(99, 0, &forbid), None);
}

/// Independent steep predicate of the default threshold: `|dy| > 0.8 m` or
/// slope above 45° (in this graph `|dy| >= 1.0` always clears both limits).
fn default_steep(a: [f32; 3], b: [f32; 3]) -> bool {
    let dy = (b[1] - a[1]).abs();
    if dy > 0.8 {
        return true;
    }
    let horizontal = ((b[0] - a[0]).powi(2) + (b[2] - a[2]).powi(2)).sqrt();
    dy > horizontal
}

#[test]
fn strict_reachability_matches_an_independent_bfs() {
    // 8 nodes on a 1 m lattice with heights 0, 0.5 and 1.0: a link is steep
    // exactly when its height step is 1.0 m (clear of the 0.8 m / 45° limits).
    let n = 8usize;
    let heights = [0.0f32, 0.5, 1.0, 0.5, 1.0, 0.5, 1.0, 0.0];
    let positions: Vec<[f32; 3]> = (0..n)
        .map(|i| [(i % 4) as f32, heights[i], (i / 4) as f32])
        .collect();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rng = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let forbid = PathOptions::new().forbid_steep();
    let limits = PathLimits::default();
    for case in 0..24 {
        let mut edges: Vec<(usize, usize)> = Vec::new();
        for i in 0..n {
            for _ in 0..3 {
                let j = (rng() % n as u64) as usize;
                if i != j && !edges.contains(&(i, j)) {
                    edges.push((i, j));
                }
            }
        }
        let mut defs: Vec<NodeDef> = positions.iter().map(|&p| no_links(p)).collect();
        for i in 0..n {
            let links: Vec<u32> = edges
                .iter()
                .filter(|&&(a, _)| a == i)
                .map(|&(_, b)| b as u32)
                .collect();
            defs[i] = def(positions[i], &links);
        }
        let graph = graph_from(&defs, [-1.0, -1.0, -1.0], [6.0, 6.0, 6.0]);
        // Independent reachability over the non-steep edges.
        let mut reach = [[false; 8]; 8];
        for s in 0..n {
            reach[s][s] = true;
            let mut stack = vec![s];
            while let Some(u) = stack.pop() {
                for &(a, b) in &edges {
                    if a == u && !default_steep(positions[a], positions[b]) && !reach[s][b] {
                        reach[s][b] = true;
                        stack.push(b);
                    }
                }
            }
        }
        for i in 0..n as u32 {
            for j in 0..n as u32 {
                let want = reach[i as usize][j as usize];
                assert_eq!(
                    graph.can_reach_with_options(i, j, &forbid),
                    Some(want),
                    "case {case} strict reach {i} -> {j}"
                );
                let result = graph.find_path_with_options(i, j, limits, &forbid);
                if i == j || want {
                    let path = match &result {
                        PathResult::Found(path) => path.clone(),
                        other => panic!("case {case}: {i} -> {j} reachable but {other:?}"),
                    };
                    for pair in path.nodes.windows(2) {
                        assert!(
                            !graph.is_link_steep(pair[0], pair[1]),
                            "case {case}: strict path uses steep link {pair:?}"
                        );
                    }
                } else {
                    assert_eq!(
                        result,
                        PathResult::Unreachable,
                        "case {case}: {i} -> {j} must be unreachable"
                    );
                }
            }
        }
    }
}

#[test]
fn profile_cache_rebuilds_only_when_the_edge_set_changes() {
    // 0 -> 1 rises 0.5 m over 0.3 m: steep under DEFAULT (slope 59°), flat
    // under a dy-only 0.8 m threshold.
    let defs = [one_link([0.0, 0.0, 0.0], 1), no_links([0.3, 0.5, 0.0])];
    let graph = graph_from(&defs, [0.0, 0.0, 0.0], [2.0, 4.0, 2.0]);
    let forbid_default = PathOptions::new().forbid_steep();
    let forbid_dy08 =
        PathOptions::new().forbid_steep().steep_threshold(SteepThreshold::dy_only(0.8));
    let forbid_dy02 =
        PathOptions::new().forbid_steep().steep_threshold(SteepThreshold::dy_only(0.2));

    // The graph itself is connected; only the strict policies differ.
    assert_eq!(graph.can_reach(0, 1), Some(true));
    assert_eq!(
        graph.can_reach_with_options(0, 1, &PathOptions::default()),
        Some(true)
    );
    assert_eq!(graph.profile_index_builds(), 0, "the all-links profile is not restricted");

    let base = graph.profile_index_builds();
    for _ in 0..5 {
        assert_eq!(graph.can_reach_with_options(0, 1, &forbid_default), Some(false));
    }
    assert_eq!(
        graph.profile_index_builds(),
        base + 1,
        "repeated queries with one policy reuse the cached index"
    );

    // A different threshold is a different edge set: the cache must not answer
    // with the default-threshold result.
    assert_eq!(graph.can_reach_with_options(0, 1, &forbid_dy08), Some(true));
    assert_eq!(graph.profile_index_builds(), base + 2);

    // Switching back hits the second cache slot (no rebuild).
    assert_eq!(graph.can_reach_with_options(0, 1, &forbid_default), Some(false));
    assert_eq!(graph.profile_index_builds(), base + 2);

    // A third distinct policy builds once more (the cache keeps two slots).
    assert_eq!(graph.can_reach_with_options(0, 1, &forbid_dy02), Some(false));
    assert_eq!(graph.profile_index_builds(), base + 3);

    // The A* follows the same profile as the reachability check.
    let limits = PathLimits::default();
    assert_eq!(
        graph.find_path_with_options(0, 1, limits, &forbid_default),
        PathResult::Unreachable
    );
    assert!(graph.find_path_with_options(0, 1, limits, &forbid_dy08).is_found());
}

/// Diamond `0 -> 1 -> 2`, `0 -> 3 -> 4 -> 2` plus a long dead-end branch
/// `0 -> 5 -> 6 -> ... -> 24` (so an exhaustive A* costs many expansions).
fn masked_graph() -> NavGraph {
    let n = 25usize;
    let mut defs: Vec<NodeDef> = Vec::new();
    defs.push(def([0.0, 0.0, 0.0], &[1, 3, 5])); // 0
    defs.push(one_link([1.0, 0.0, 0.0], 2)); // 1
    defs.push(no_links([2.0, 0.0, 0.0])); // 2 goal
    defs.push(one_link([0.0, 0.0, 1.0], 4)); // 3
    defs.push(one_link([1.0, 0.0, 1.0], 2)); // 4
    for i in 5..n {
        let x = (i - 4) as f32 * 0.5;
        let next = if i + 1 < n { i + 1 } else { 0 };
        let links: &[u32] = if i + 1 < n { &[next as u32] } else { &[] };
        defs.push(def([x, 0.0, 2.0], links));
    }
    graph_from(&defs, [0.0, 0.0, 0.0], [11.0, 4.0, 3.0])
}

#[test]
fn masked_reachability_rejects_failures_and_follows_the_door() {
    let graph = masked_graph();
    let default = PathOptions::default();
    let limits = PathLimits::default();
    let n = graph.node_count();
    // Both short branches blocked: only the dead-end chain is left.
    let mut closed = vec![false; n];
    closed[1] = true;
    closed[3] = true;

    assert_eq!(
        graph.can_reach_masked(0, 2, Some(&closed), &default),
        Some(false),
        "the reachable set is exhausted within the work bound"
    );
    // The dead-end chain is 20 nodes long: an A* with 5 expansions would
    // answer `LimitReached`, so `Unreachable` proves the check ran first.
    assert_eq!(
        graph.find_path_masked(0, 2, limits.max_expansions(5), &closed),
        PathResult::Unreachable
    );
    // Repeated identical masked queries are answered from the failure cache.
    for _ in 0..3 {
        assert_eq!(
            graph.can_reach_masked(0, 2, Some(&closed), &default),
            Some(false)
        );
    }
    assert_eq!(
        graph.find_path_masked(0, 2, limits.max_expansions(5), &closed),
        PathResult::Unreachable
    );

    // The door opens (node 1 unblocked): the cached failure must not leak.
    let mut opened = closed.clone();
    opened[1] = false;
    assert_eq!(
        graph.can_reach_masked(0, 2, Some(&opened), &default),
        Some(true)
    );
    let path = graph
        .find_path_masked(0, 2, limits, &opened)
        .path()
        .expect("door open path");
    assert_eq!(path.nodes, vec![0, 1, 2]);

    // No mask at all: the profile answer.
    assert_eq!(graph.can_reach_masked(0, 2, None, &default), Some(true));
    // A short mask is "not blocked" past its length (same rule as the A*).
    let short = vec![false; 2];
    let path = graph
        .find_path_masked(0, 2, limits, &short)
        .path()
        .expect("short all-false mask blocks nothing");
    assert_eq!(path.nodes, vec![0, 1, 2]);
    let mut short_blocked = vec![false; 2];
    short_blocked[1] = true;
    let path = graph
        .find_path_masked(0, 2, limits, &short_blocked)
        .path()
        .expect("short mask blocks node 1 only");
    assert_eq!(path.nodes, vec![0, 3, 4, 2]);

    // Strict profile + mask: the profile says "reachable" (staircase exists),
    // the mask removes it, so the bounded search proves the failure.
    let steep = steep_step_graph();
    let mut block_stairs = vec![false; steep.node_count()];
    block_stairs[4] = true;
    assert_eq!(
        steep.can_reach_masked(0, 5, Some(&block_stairs), &PathOptions::new().forbid_steep()),
        Some(false)
    );
    assert_eq!(
        steep.find_path_masked_with_options(
            0,
            5,
            limits.max_expansions(5),
            &block_stairs,
            &PathOptions::new().forbid_steep()
        ),
        PathResult::Unreachable
    );
}

#[test]
fn masked_reachability_bounds_the_work_and_keeps_the_search() {
    // 6 000-node chain: blocking node 5 000 leaves 5 000 reachable nodes, more
    // than the bounded search may visit, so the check returns `None`.
    let n = 6000usize;
    let defs: Vec<NodeDef> = (0..n)
        .map(|i| {
            let links: &[u32] = if i + 1 < n { &[(i + 1) as u32] } else { &[] };
            def([i as f32, 0.0, 0.0], links)
        })
        .collect();
    let graph = graph_from(&defs, [0.0, 0.0, 0.0], [6001.0, 4.0, 4.0]);
    let default = PathOptions::default();
    let limits = PathLimits::default();

    let mut far_block = vec![false; n];
    far_block[5000] = true;
    assert_eq!(
        graph.can_reach_masked(0, 5999, Some(&far_block), &default),
        None,
        "the bounded search gives up instead of claiming unreachability"
    );
    // The A* still runs and answers for itself.
    assert!(matches!(
        graph.find_path_masked(0, 5999, limits.max_expansions(5), &far_block),
        PathResult::LimitReached { .. }
    ));

    // A block close to the start is proven within the bound.
    let mut near_block = vec![false; n];
    near_block[100] = true;
    assert_eq!(
        graph.can_reach_masked(0, 5999, Some(&near_block), &default),
        Some(false)
    );
    assert_eq!(
        graph.find_path_masked(0, 5999, limits.max_expansions(5), &near_block),
        PathResult::Unreachable
    );
}

// --- G6: nearest-node queries far outside the level -------------------------

fn grid_graph(side: u32, spacing: f32) -> NavGraph {
    let span = spacing * side as f32;
    let defs: Vec<NodeDef> = (0..side * side)
        .map(|i| {
            no_links([
                (i % side) as f32 * spacing,
                0.0,
                (i / side) as f32 * spacing,
            ])
        })
        .collect();
    graph_from(&defs, [0.0, 0.0, 0.0], [span, 4.0, span])
}

/// Two storeys of the same lattice: ground nodes at y = 0, upper at y = 4.
fn two_floor_graph() -> NavGraph {
    let side = 8u32;
    let spacing = 2.0;
    let mut defs: Vec<NodeDef> = (0..side * side)
        .map(|i| {
            no_links([
                (i % side) as f32 * spacing,
                0.0,
                (i / side) as f32 * spacing,
            ])
        })
        .collect();
    for i in 0..side * side {
        defs.push(no_links([
            (i % side) as f32 * spacing,
            4.0,
            (i / side) as f32 * spacing,
        ]));
    }
    graph_from(&defs, [0.0, 0.0, 0.0], [16.0, 6.0, 16.0])
}

fn brute_nearest(graph: &NavGraph, point: [f32; 3], max_dist: f32, filter: &NodeFilter) -> Option<u32> {
    let limit = if max_dist.is_finite() && max_dist > 0.0 {
        max_dist
    } else {
        f32::INFINITY
    };
    let limit_sq = limit * limit;
    let mut best: Option<(f32, u32)> = None;
    for id in 0..graph.node_count() as u32 {
        if !filter.matches(graph, id) {
            continue;
        }
        let d = dist_sq(graph.node_position(id), point);
        if d > limit_sq {
            continue;
        }
        if best.is_none_or(|(bd, bid)| d < bd || (d == bd && id < bid)) {
            best = Some((d, id));
        }
    }
    best.map(|(_, id)| id)
}

#[test]
fn far_queries_are_rejected_before_the_grid_walk() {
    let graph = grid_graph(10, 2.0); // 10x10 nodes, 2 m apart, 25 grid cells
    let info = graph.grid_info();
    let box_bounds = info.xz_bounds();
    let far = [box_bounds[1][0] + 1.0e6, 0.0, box_bounds[1][1] + 1.0e6];

    // Far XZ with a finite radius: the distance to the node box already
    // exceeds the radius, so not a single cell is touched.
    let (id, stats) = graph.nearest_node_with_stats(far, 3.0);
    assert_eq!(id, None);
    assert_eq!(stats, NearestStats::default(), "far query must not scan cells: {stats:?}");
    let floor = NodeFilter::floor(0.0, 1.0);
    let (id, stats) = graph.nearest_node_filtered_with_stats(far, 3.0, &floor);
    assert_eq!(id, None);
    assert_eq!(stats, NearestStats::default(), "{stats:?}");
    // Negative coordinates on the other side behave the same.
    let far_neg = [box_bounds[0][0] - 1.0e6, 0.0, box_bounds[0][1] - 1.0e6];
    let (id, stats) = graph.nearest_node_with_stats(far_neg, 3.0);
    assert_eq!(id, None);
    assert_eq!(stats.cells_scanned, 0);

    // Unreachable height with a finite radius: rejected by the height box.
    let (id, stats) = graph.nearest_node_with_stats([9.0, 1000.0, 9.0], 3.0);
    assert_eq!(id, None);
    assert_eq!(stats, NearestStats::default(), "{stats:?}");
    let (id, stats) = graph.nearest_node_with_stats([9.0, -1000.0, 9.0], 3.0);
    assert_eq!(id, None);
    assert_eq!(stats.cells_scanned, 0);

    // A filter that rejects every node scans only the cells of the radius box.
    let rejecting = NodeFilter::new().plane(999);
    let (id, stats) = graph.nearest_node_filtered_with_stats([9.0, 0.0, 9.0], 2.0, &rejecting);
    assert_eq!(id, None);
    assert!(stats.cells_scanned > 0, "the radius box is scanned: {stats:?}");
    assert!(
        stats.cells_scanned <= 16,
        "only the cells inside the radius may be scanned, got {stats:?} of {}",
        info.cell_count()
    );
    assert_eq!(brute_nearest(&graph, [9.0, 0.0, 9.0], 2.0, &rejecting), None);

    // Adjacent floor: the height band keeps the query on its own storey, the
    // plane/height box does not walk the whole lattice.
    let two = two_floor_graph();
    let upper = NodeFilter::floor(4.0, 0.5);
    let ground = NodeFilter::floor(0.0, 0.5);
    let on_upper = [8.0, 4.2, 8.0];
    let hit = two.nearest_node_filtered(on_upper, 1.0, &upper).expect("upper node");
    assert!((two.node_position(hit)[1] - 4.0).abs() < 1e-3);
    assert_eq!(
        two.nearest_node_filtered(on_upper, 1.0, &ground),
        None,
        "the ground storey is 4 m below: out of the 1 m snap radius"
    );
    // With a radius that reaches the ground storey the band still selects it.
    let hit_ground = two.nearest_node_filtered(on_upper, 5.0, &ground).expect("ground node");
    assert!((two.node_position(hit_ground)[1]).abs() < 1e-3);
    assert_eq!(
        two.nearest_node_filtered([8.0, 0.2, 8.0], 1.0, &upper),
        None
    );
    let (hit, stats) = two.nearest_node_filtered_with_stats(on_upper, 1.0, &upper);
    assert!(hit.is_some());
    assert!(stats.cells_scanned <= 4, "{stats:?}");
}

#[test]
fn nearest_queries_match_brute_force_for_far_points_and_every_radius() {
    let graph = grid_graph(10, 2.0);
    let floor = NodeFilter::floor(0.0, 0.5);
    let points: [[f32; 3]; 10] = [
        [1.0e5, 0.0, 1.0e5],
        [-1.0e5, 0.0, -1.0e5],
        [0.0, 0.0, 1.0e5],
        [1.0e5, 0.0, 9.0],
        [-50.0, 0.0, 9.0],
        [-0.5, 0.0, 0.0],
        [9.0, 0.0, 9.0],
        [3.0, 0.0, 4.9],
        [9.0, 1000.0, 9.0],
        [18.0, 0.0, 18.0],
    ];
    let radii = [0.0f32, 0.5, 1.0, 3.0, 30.0, 1.0e5, f32::INFINITY];
    for &point in &points {
        for &radius in &radii {
            let want = brute_nearest(&graph, point, radius, &NodeFilter::default());
            let (got, stats) = graph.nearest_node_with_stats(point, radius);
            assert_eq!(got, want, "nearest {point:?} r={radius} stats={stats:?}");
            if radius.is_finite() && radius > 0.0 && stats.cells_scanned > 0 {
                assert!(
                    stats.cells_scanned <= graph.grid_info().cell_count(),
                    "{stats:?}"
                );
            }
            let want_f = brute_nearest(&graph, point, radius, &floor);
            let (got_f, _) = graph.nearest_node_filtered_with_stats(point, radius, &floor);
            assert_eq!(got_f, want_f, "filtered {point:?} r={radius}");
        }
    }

    // Unlimited far query: still the true nearest node, scanning only a corner
    // of the grid instead of all 25 cells... and never more than the grid.
    let box_bounds = graph.grid_info().xz_bounds();
    let far = [box_bounds[1][0] + 1.0e6, 0.0, box_bounds[1][1] + 1.0e6];
    let (id, stats) = graph.nearest_node_with_stats(far, 0.0);
    assert_eq!(id, Some(99), "the closest node to a far +x/+z corner");
    assert!(
        stats.cells_scanned <= 16,
        "unlimited far query should stop after a few rings, got {stats:?}"
    );
    assert!(stats.nodes_checked <= 25, "{stats:?}");
}

// --- G7: level.ai resource validation ---------------------------------------

/// Minimal `level.ai` writer with per-node plane codes (v10 layout, 23 bytes).
struct LevelBuilder {
    version: u32,
    size: f32,
    size_y: f32,
    aabb_min: [f32; 3],
    aabb_max: [f32; 3],
    nodes: Vec<RawNode>,
}

struct RawNode {
    x_cell: u32,
    z_cell: u32,
    y: u16,
    links: [u32; 4],
    plane: u16,
}

impl LevelBuilder {
    fn new(version: u32, size: f32, size_y: f32) -> Self {
        LevelBuilder {
            version,
            size,
            size_y,
            aabb_min: [0.0, 0.0, 0.0],
            aabb_max: [8.0, 4.0, 8.0],
            nodes: Vec::new(),
        }
    }

    fn row_length(&self) -> u32 {
        ((self.aabb_max[2] - self.aabb_min[2]) / self.size + 0.001 + 1.5).floor() as u32
    }

    fn column_length(&self) -> u32 {
        ((self.aabb_max[0] - self.aabb_min[0]) / self.size + 0.001 + 1.5).floor() as u32
    }

    fn link_mask(&self) -> u32 {
        match self.version {
            8..=10 => (1 << 23) - 1,
            11 | 12 => (1 << 25) - 1,
            _ => (1 << 26) - 1,
        }
    }

    fn node(&mut self, x_cell: u32, z_cell: u32, y: f32, links: [u32; 4], plane: u16) -> &mut Self {
        let mask = self.link_mask();
        let links = links.map(|l| if l == INVALID_NODE { mask } else { l });
        let y = ((y - self.aabb_min[1]) / self.size_y * 65535.0).round() as u16;
        self.nodes.push(RawNode {
            x_cell,
            z_cell,
            y,
            links,
            plane,
        });
        self
    }

    fn header(&self, count: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.size_y.to_le_bytes());
        for v in self.aabb_min.iter().chain(self.aabb_max.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0xAAu8; 16]);
        assert_eq!(out.len(), HEADER_SIZE);
        out
    }

    fn build(&self) -> Vec<u8> {
        let mut out = self.header(self.nodes.len() as u32);
        let row_length = self.row_length();
        let link_bits: u32 = match self.version {
            8..=10 => 23,
            11 | 12 => 25,
            _ => 26,
        };
        let data_bytes: usize = if self.version <= 10 { 12 } else { 13 };
        for node in &self.nodes {
            let mut bits: u128 = 0;
            for (i, link) in node.links.iter().enumerate() {
                bits |= (*link as u128) << (link_bits as usize * i);
            }
            let bytes = bits.to_le_bytes();
            out.extend_from_slice(&bytes[..data_bytes]);
            out.extend_from_slice(&0x1234u16.to_le_bytes()); // cover high
            out.extend_from_slice(&0xABCDu16.to_le_bytes()); // cover low
            out.extend_from_slice(&node.plane.to_le_bytes());
            let xz = node.x_cell * row_length + node.z_cell;
            if self.version <= 11 {
                out.extend_from_slice(&xz.to_le_bytes()[..3]);
            } else {
                out.extend_from_slice(&xz.to_le_bytes());
            }
            out.extend_from_slice(&node.y.to_le_bytes());
        }
        out
    }
}

#[test]
fn parser_enforces_the_vertex_limit_of_the_concrete_layout() {
    // Version 10 has 23-bit link ids: the all-ones value is the empty-link
    // sentinel, so at most (1 << 23) - 1 = 8 388 607 vertices are addressable.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    let header = b.header((1 << 23) - 1 + 1);
    assert_eq!(
        NavGraph::parse_level_ai_lazy(&header).err(),
        Some(NavError::TooManyNodes(8_388_608)),
        "one vertex past the 23-bit range must be rejected"
    );
    // The last addressable count passes the limit and then fails on the
    // missing vertex array instead (the limit is exact, not a guess).
    let header = b.header((1 << 23) - 1);
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&header),
        Err(NavError::TruncatedNodes { .. })
    ));

    // Version 11/12 have 25-bit links (33 554 431) and version 13 has 26-bit
    // links, so 8 388 608 vertices are fine there (the global cap is 16 777 216).
    for version in [11u32, 12, 13] {
        b.version = version;
        let header = b.header(8_388_608);
        assert!(
            matches!(
                NavGraph::parse_level_ai_lazy(&header),
                Err(NavError::TruncatedNodes { .. })
            ),
            "v{version}: the 23-bit limit must not apply to a wider layout"
        );
        let header = b.header(16_777_217);
        assert_eq!(
            NavGraph::parse_level_ai_lazy(&header).err(),
            Some(NavError::TooManyNodes(16_777_217)),
            "v{version}: the global cap still applies"
        );
    }
}

#[test]
fn parser_rejects_bad_aabb_packed_xz_and_non_finite_positions() {
    // Inverted AABB.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.aabb_min = [8.0, 0.0, 0.0];
    b.aabb_max = [0.0, 4.0, 8.0];
    b.node(1, 1, 0.0, [INVALID_NODE; 4], 0);
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&b.build()),
        Err(NavError::InvalidHeader(_))
    ));
    // Inverted vertical bounds only (the xz grid is still valid).
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.aabb_min = [0.0, 4.0, 0.0];
    b.aabb_max = [8.0, 0.0, 8.0];
    b.node(1, 1, 2.0, [INVALID_NODE; 4], 0);
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&b.build()),
        Err(NavError::InvalidHeader(_))
    ));

    // Packed xz outside the header grid: x_cell == column_length.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.node(1, 1, 0.0, [INVALID_NODE; 4], 0);
    let column = b.column_length();
    let row = b.row_length();
    assert!(column > 1 && row > 1);
    let mut bytes = b.build();
    // Node record starts after the header; xz is at offset 18 of a v10 record.
    let xz = column * row;
    bytes[HEADER_SIZE + 18..HEADER_SIZE + 21].copy_from_slice(&xz.to_le_bytes()[..3]);
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&bytes),
        Err(NavError::InvalidHeader(_))
    ));

    // Finite header fields can still decode to a non-finite position: the
    // 16-bit height scaled by a huge cell_size_y overflows (65535 * 1e38 +
    // 3e38 > f32::MAX). The record is written by hand: all four links are the
    // empty sentinel (all ones), xz = 0, y = 65535.
    let mut b = LevelBuilder::new(10, 0.5, 1.0e38);
    b.aabb_min = [0.0, 3.0e38, 0.0];
    b.aabb_max = [8.0, 3.0e38, 8.0];
    let mut bytes = b.header(1);
    let mut rec = [0xFFu8; 23];
    rec[12..21].fill(0); // cover, plane, xz
    rec[21] = 0xFF; // y = 65535
    rec[22] = 0xFF;
    bytes.extend_from_slice(&rec);
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&bytes),
        Err(NavError::InvalidHeader(_))
    ));
}

#[test]
fn parser_counts_lost_links_separately_from_the_empty_sentinel() {
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    // Node 0: one good link (1), one lost reference (99), two empty slots.
    b.node(1, 1, 0.0, [1, 99, INVALID_NODE, INVALID_NODE], 0);
    b.node(2, 1, 0.0, [INVALID_NODE; 4], 0);
    let graph = NavGraph::parse_level_ai(&b.build()).expect("parse");
    assert_eq!(graph.node_links(0), [1, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
    let stats = graph.stats();
    assert_eq!(stats.nodes, 2);
    assert_eq!(stats.links_valid, 1);
    assert_eq!(stats.links_empty, 7);
    assert_eq!(stats.links_broken, 1, "the lost reference is not an empty slot");
    assert_eq!(stats.links_valid + stats.links_empty, 8);

    // Only sentinels: nothing is reported as broken.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.node(1, 1, 0.0, [1, INVALID_NODE, INVALID_NODE, INVALID_NODE], 0);
    b.node(2, 1, 0.0, [INVALID_NODE; 4], 0);
    let graph = NavGraph::parse_level_ai(&b.build()).expect("parse");
    assert_eq!(graph.stats().links_broken, 0);
    assert_eq!(graph.stats().links_empty, 7);

    // A self-link and a duplicate slot are dropped, but they are not lost
    // references either.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.node(1, 1, 0.0, [0, 1, 1, INVALID_NODE], 0);
    b.node(2, 1, 0.0, [INVALID_NODE; 4], 0);
    let graph = NavGraph::parse_level_ai(&b.build()).expect("parse");
    assert_eq!(graph.node_links(0), [1, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
    assert_eq!(graph.stats().links_broken, 0);
}

#[test]
fn plane_code_is_a_surface_normal_not_a_floor_id() {
    // 126 is the flat-floor normal (0, 1, 0); 125 is 0.46° off vertical.
    let flat = decode_plane_normal(126);
    assert!((flat[0]).abs() < 1e-4 && (flat[1] - 1.0).abs() < 1e-4 && flat[2].abs() < 1e-4, "{flat:?}");
    assert!(plane_slope_deg(126) < 0.01, "{}", plane_slope_deg(126));
    let near = decode_plane_normal(125);
    assert!((near[1] - 0.999968).abs() < 1e-4 && (near[2] - 0.008).abs() < 1e-4, "{near:?}");
    assert!((plane_slope_deg(125) - 0.458).abs() < 0.01, "{}", plane_slope_deg(125));

    // 0x1FBF is the 45° ramp normal (0.7071, 0.7071, 0).
    let ramp = decode_plane_normal(0x1FBF);
    assert!((ramp[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3, "{ramp:?}");
    assert!((ramp[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3, "{ramp:?}");
    assert!(ramp[2].abs() < 1e-4, "{ramp:?}");
    assert!((plane_slope_deg(0x1FBF) - 45.0).abs() < 0.05, "{}", plane_slope_deg(0x1FBF));

    // 0x1FFF folds to a vertical wall; 0 is the degenerate projective point.
    let wall = decode_plane_normal(0x1FFF);
    assert!(wall[1].abs() < 1e-4, "{wall:?}");
    assert!((plane_slope_deg(0x1FFF) - 90.0).abs() < 0.05, "{}", plane_slope_deg(0x1FFF));
    let degenerate = decode_plane_normal(0);
    assert!(degenerate.iter().all(|v| v.is_finite()), "{degenerate:?}");
    assert!((degenerate[2] - 1.0).abs() < 1e-4, "{degenerate:?}");

    // Sign bits: x negative, then y negative.
    let flipped_x = decode_plane_normal(126 | 0x8000);
    assert!(flipped_x[0] <= 0.0 && (flipped_x[1] - 1.0).abs() < 1e-4, "{flipped_x:?}");
    let flipped_y = decode_plane_normal(126 | 0x4000);
    assert!((flipped_y[1] + 1.0).abs() < 1e-4, "{flipped_y:?}");
}

#[test]
fn plane_filter_matches_parallel_platforms_by_exact_code() {
    // Two parallel platforms at y = 0 and y = 5 share the flat-floor code 126;
    // a third node on the ground has the near-flat code 125.
    let mut b = LevelBuilder::new(10, 0.5, 8.0);
    b.aabb_max = [8.0, 8.0, 8.0];
    b.node(4, 4, 0.0, [INVALID_NODE; 4], 126); // 0: ground, x = 2, z = 2
    b.node(6, 4, 0.0, [INVALID_NODE; 4], 125); // 1: ground, x = 3, z = 2
    b.node(4, 4, 5.0, [INVALID_NODE; 4], 126); // 2: upper platform, same xz
    let graph = NavGraph::parse_level_ai(&b.build()).expect("parse");
    let p0 = graph.node_position(0);
    let p2 = graph.node_position(2);
    assert!((p0[0] - 2.0).abs() < 1e-3 && (p0[2] - 2.0).abs() < 1e-3, "{p0:?}");
    assert!((p2[1] - 5.0).abs() < 0.01, "{p2:?}");
    assert_eq!(graph.node_plane_normal(0), Some(decode_plane_normal(126)));
    assert_eq!(graph.node_plane_normal(2), Some(decode_plane_normal(126)));
    assert_eq!(graph.node_plane_normal(1), Some(decode_plane_normal(125)));

    let flat = NodeFilter::new().plane(126);
    // The same code matches the ground platform and the upper platform.
    assert_eq!(graph.nearest_node_filtered([2.0, 0.2, 2.0], 1.0, &flat), Some(0));
    assert_eq!(graph.nearest_node_filtered([2.0, 5.2, 2.0], 1.0, &flat), Some(2));
    // Exact equality: code 125 does not match 126.
    assert_eq!(graph.nearest_node_filtered([3.0, 0.2, 2.0], 1.0, &flat), None);
    let near_flat = NodeFilter::new().plane(125);
    assert_eq!(graph.nearest_node_filtered([3.0, 0.2, 2.0], 1.0, &near_flat), Some(1));
    assert_eq!(graph.nearest_node_filtered([2.0, 5.2, 2.0], 1.0, &near_flat), None);

    // `plane` alone cannot tell the storeys apart: the height band does.
    assert_eq!(
        graph.nearest_node_filtered([2.0, 5.2, 2.0], 1.0, &NodeFilter::floor(5.0, 0.5).plane(126)),
        Some(2)
    );
    assert_eq!(
        graph.nearest_node_filtered([2.0, 5.2, 2.0], 1.0, &NodeFilter::floor(0.0, 0.5).plane(126)),
        None
    );
}
