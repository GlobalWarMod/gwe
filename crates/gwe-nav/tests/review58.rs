//! Plan 58 regression tests for graph components, length-limited A* and the
//! spatial grid nearest/ring queries (G3, G4, G5 and small-graph baselines).

use gwe_nav::{
    NavGraph, NodeDef, NodeFilter, PathLimits, PathResult, INVALID_NODE, MAX_LINKS,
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

fn make_graph(n: usize, edges: &[(usize, usize)]) -> NavGraph {
    let mut defs: Vec<NodeDef> = (0..n)
        .map(|i| def([(i % 4) as f32 * 1.5, (i / 4) as f32, (i % 3) as f32 * 1.1], &[]))
        .collect();
    for &(a, b) in edges {
        let mut links: Vec<u32> = defs[a]
            .links
            .iter()
            .copied()
            .filter(|&l| l != INVALID_NODE)
            .collect();
        let b = b as u32;
        if a != b as usize && !links.contains(&b) && links.len() < MAX_LINKS {
            links.push(b);
            defs[a] = def(defs[a].position, &links);
        }
    }
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [8.0, 4.0, 8.0], &defs).expect("graph")
}

fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

// --- G3: components ---------------------------------------------------------

#[test]
fn weak_components_survive_a_second_union_from_a_stale_root() {
    // 0 -> 1, 2 -> 3, 4 -> [0, 2]: all five nodes are one weak component.
    // With the old stale `a`, 4 was attached to 0 and then re-attached to 2,
    // splitting the graph into two weak components.
    let graph = make_graph(5, &[(0, 1), (2, 3), (4, 0), (4, 2)]);
    assert_eq!(graph.weak_component_count(), 1);
    for id in 0..5u32 {
        assert_eq!(graph.weak_component(id), Some(0), "node {id}");
    }
    assert!(graph.can_reach(4, 1).unwrap(), "4 -> 0 -> 1 is directed reachable");
    assert!(!graph.can_reach(1, 4).unwrap(), "no path back to 4");
}

#[test]
fn components_match_an_independent_bfs_on_every_four_node_digraph() {
    let n = 4usize;
    let mut pairs = Vec::new();
    for i in 0..n {
        for j in 0..n {
            if i != j {
                pairs.push((i, j));
            }
        }
    }
    assert_eq!(pairs.len(), 12);
    for mask in 0..(1u32 << 12) {
        let mut edges = Vec::new();
        let mut adj = vec![Vec::new(); n];
        let mut und = vec![Vec::new(); n];
        for (bit, &(i, j)) in pairs.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                edges.push((i, j));
                adj[i].push(j);
                und[i].push(j);
                und[j].push(i);
            }
        }
        let graph = make_graph(n, &edges);

        // Independent transitive reachability (BFS from every node).
        let mut reach = [[false; 4]; 4];
        for s in 0..n {
            let mut stack = vec![s];
            reach[s][s] = true;
            while let Some(u) = stack.pop() {
                for &v in &adj[u] {
                    if !reach[s][v] {
                        reach[s][v] = true;
                        stack.push(v);
                    }
                }
            }
        }
        // Independent weak components via BFS over the undirected edges.
        let mut weak = [usize::MAX; 4];
        let mut weak_count = 0usize;
        for s in 0..n {
            if weak[s] != usize::MAX {
                continue;
            }
            let label = weak_count;
            weak_count += 1;
            let mut stack = vec![s];
            weak[s] = label;
            while let Some(u) = stack.pop() {
                for &v in &und[u] {
                    if weak[v] == usize::MAX {
                        weak[v] = label;
                        stack.push(v);
                    }
                }
            }
        }
        let mut strong_rep = [usize::MAX; 4];
        let mut strong_count = 0usize;
        for s in 0..n {
            let same = |a: usize, b: usize| reach[a][b] && reach[b][a];
            if (0..s).any(|p| same(p, s)) {
                strong_rep[s] = strong_rep[(0..s).find(|&p| same(p, s)).unwrap()];
            } else {
                strong_rep[s] = strong_count;
                strong_count += 1;
            }
        }
        assert_eq!(graph.weak_component_count() as usize, weak_count, "mask {mask:#x}");
        assert_eq!(graph.strong_component_count() as usize, strong_count, "mask {mask:#x}");
        for i in 0..n {
            for j in 0..n {
                assert_eq!(
                    graph.weak_component(i as u32) == graph.weak_component(j as u32),
                    weak[i] == weak[j],
                    "weak {i},{j} mask {mask:#x}"
                );
                assert_eq!(
                    graph.strong_component(i as u32) == graph.strong_component(j as u32),
                    strong_rep[i] == strong_rep[j],
                    "strong {i},{j} mask {mask:#x}"
                );
                assert_eq!(
                    graph.can_reach(i as u32, j as u32),
                    Some(reach[i][j]),
                    "can_reach {i}->{j} mask {mask:#x}"
                );
                // Small-graph baseline for the O(1) negative check (G2):
                let result = graph.find_path(i as u32, j as u32, PathLimits::default());
                if i == j || reach[i][j] {
                    assert!(result.is_found(), "path {i}->{j} mask {mask:#x}: {result:?}");
                } else {
                    assert_eq!(
                        result,
                        PathResult::Unreachable,
                        "path {i}->{j} mask {mask:#x}"
                    );
                }
            }
        }
    }
}

// --- G4: length-limited A* --------------------------------------------------

fn plan_g4_graph() -> NavGraph {
    // XZ: S(0,0) A(1,0) B(2,0) M(3,0) T(4,0) C(1,3).
    let defs = [
        def([0.0, 0.0, 0.0], &[1, 5]), // S -> A, C
        def([1.0, 0.0, 0.0], &[2]),    // A -> B
        def([2.0, 0.0, 0.0], &[3]),    // B -> M
        def([3.0, 0.0, 0.0], &[4]),    // M -> T
        def([4.0, 0.0, 0.0], &[]),     // T
        def([1.0, 0.0, 3.0], &[3]),    // C -> M
    ];
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [5.0, 4.0, 4.0], &defs).expect("graph")
}

#[test]
fn depth_budget_skips_a_cycle_before_an_unavoidable_detour() {
    // Retracing 0->1->0 consumes the entire expansion budget in a layered
    // search. The only route to 3 initially heads *away* from the goal.
    let nodes = [
        def([0.0, 0.0, 0.0], &[1, 2]),
        def([1.0, 0.0, 0.0], &[0]),
        def([0.0, 0.0, 10.0], &[3]),
        def([2.0, 0.0, 0.0], &[]),
    ];
    let graph = NavGraph::from_nodes(1.0, 2.0, [0.0; 3], [3.0, 2.0, 11.0], &nodes).unwrap();
    let limits = PathLimits::default().max_expansions(3).max_path_nodes(512);
    for weight in [1.0, 1.5] {
        let limits = limits.heuristic_weight(weight);
        let path = graph.find_path(0, 3, limits).path().unwrap();
        assert_eq!(path.nodes, [0, 2, 3]);
        assert_eq!(path.expansions, 3);
        assert!(matches!(
            graph.find_path(0, 3, limits.max_expansions(2)),
            PathResult::LimitReached { expansions: 2, .. }
        ));
        assert!(matches!(
            graph.find_path_masked(0, 3, limits, &[false, false, true, false]),
            PathResult::Unreachable
        ));
    }
}

#[test]
fn length_limit_keeps_the_admissible_shallower_path() {
    let graph = plan_g4_graph();
    // Cheap path S->A->B->M->T uses 5 nodes; S->C->M->T uses 4 nodes.
    let found = match graph.find_path(
        0,
        4,
        PathLimits::default().max_path_nodes(4).heuristic_weight(1.0),
    ) {
        PathResult::Found(path) => path,
        other => panic!("expected the admissible 4-node path, got {other:?}"),
    };
    assert_eq!(found.nodes, vec![0, 5, 3, 4]);
    let expected = 10.0f32.sqrt() + 13.0f32.sqrt() + 1.0;
    assert!((found.length - expected).abs() < 1e-3, "{} vs {expected}", found.length);
    assert!((found.cost - expected).abs() < 1e-3, "{} vs {expected}", found.cost);

    // Without the cap the cheap 5-node path wins.
    let cheap = graph.find_path(0, 4, PathLimits::default()).path().expect("path");
    assert_eq!(cheap.nodes, vec![0, 1, 2, 3, 4]);
    assert!((cheap.cost - 4.0).abs() < 1e-4);
    // A cap of 5 nodes also admits the cheap path.
    let capped5 = graph.find_path(0, 4, PathLimits::default().max_path_nodes(5)).path().unwrap();
    assert_eq!(capped5.nodes, vec![0, 1, 2, 3, 4]);
    // A 3-node cap cannot reach T.
    assert!(matches!(
        graph.find_path(0, 4, PathLimits::default().max_path_nodes(3)),
        PathResult::LimitReached { .. }
    ));
}

/// Layered dynamic program: minimum path cost with at most `max_nodes` nodes.
fn layered_min_cost(graph: &NavGraph, from: u32, to: u32, max_nodes: u32) -> Option<f32> {
    let n = graph.node_count();
    let max_edges = max_nodes as usize - 1;
    let mut cur = vec![f32::INFINITY; n];
    cur[from as usize] = 0.0;
    let mut best: Option<f32> = if from == to { Some(0.0f32) } else { None };
    for _ in 0..max_edges {
        let mut next = vec![f32::INFINITY; n];
        for u in 0..n {
            if !cur[u].is_finite() {
                continue;
            }
            let pu = graph.node_position(u as u32);
            for v in graph.iter_links(u as u32) {
                let pv = graph.node_position(v);
                let cost = cur[u] + dist_sq(pu, pv).sqrt();
                if cost < next[v as usize] {
                    next[v as usize] = cost;
                }
            }
        }
        if next[to as usize].is_finite() {
            best = Some(match best {
                Some(b) => b.min(next[to as usize]),
                None => next[to as usize],
            });
        }
        cur = next;
    }
    best
}

#[test]
fn length_limited_astar_matches_layered_dijkstra_on_small_graphs() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rng = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for case in 0..16 {
        let n = 7usize;
        let positions: Vec<[f32; 3]> = (0..n)
            .map(|i| {
                [
                    (i % 3) as f32 * 2.0 + (i / 3) as f32 * 0.7,
                    (i % 2) as f32 * 0.4,
                    (i / 3) as f32 * 2.0,
                ]
            })
            .collect();
        let mut edges = Vec::new();
        for i in 0..n {
            let degree = 1 + (rng() % 3) as usize;
            for _ in 0..degree {
                let j = (rng() % n as u64) as usize;
                if i != j && !edges.contains(&(i, j)) {
                    edges.push((i, j));
                }
            }
        }
        let mut defs: Vec<NodeDef> = positions.iter().map(|&p| def(p, &[])).collect();
        for &(a, b) in &edges {
            let mut links: Vec<u32> = defs[a]
                .links
                .iter()
                .copied()
                .filter(|&l| l != INVALID_NODE)
                .collect();
            links.push(b as u32);
            defs[a] = def(positions[a], &links);
        }
        let graph = NavGraph::from_nodes(
            0.5,
            4.0,
            [-10.0, 0.0, -10.0],
            [20.0, 10.0, 20.0],
            &defs,
        )
        .expect("graph");
        for max_nodes in 1..=6u32 {
            let limits = PathLimits::default().max_path_nodes(max_nodes);
            for from in 0..n as u32 {
                for to in 0..n as u32 {
                    let expected = layered_min_cost(&graph, from, to, max_nodes);
                    // Weighted A* may choose a longer route, but a deeper prefix
                    // must not suppress the only path within the node limit.
                    let weighted = graph.find_path(from, to, limits.heuristic_weight(1.5));
                    assert_eq!(weighted.is_found(), expected.is_some(), "case {case}: {from}->{to}");
                    if let Some(path) = weighted.path_ref() {
                        assert!(path.nodes.len() <= max_nodes as usize);
                        assert_eq!(path.nodes.first(), Some(&from));
                        assert_eq!(path.nodes.last(), Some(&to));
                        let mut length = 0.0;
                        for pair in path.nodes.windows(2) {
                            assert!(graph.node_links(pair[0]).contains(&pair[1]));
                            let a = graph.node_position(pair[0]);
                            let b = graph.node_position(pair[1]);
                            length += ((a[0] - b[0]).powi(2)
                                + (a[1] - b[1]).powi(2)
                                + (a[2] - b[2]).powi(2)).sqrt();
                        }
                        assert!((length - path.cost).abs() <= 1e-4);
                        assert!(path.cost <= 1.5 * expected.unwrap() + 1e-3);
                    }
                    let result = graph.find_path(from, to, limits);
                    match (result, expected) {
                        (PathResult::Found(path), Some(cost)) => {
                            assert_eq!(path.nodes[0], from, "case {case}");
                            assert_eq!(*path.nodes.last().unwrap(), to, "case {case}");
                            assert!(
                                path.nodes.len() <= max_nodes as usize,
                                "case {case}: path {:?} exceeds {max_nodes}",
                                path.nodes
                            );
                            assert!(
                                (path.cost - cost).abs() <= 1e-3 * (1.0 + cost),
                                "case {case} {from}->{to} max {max_nodes}: got {} want {cost}",
                                path.cost
                            );
                            for pair in path.nodes.windows(2) {
                                assert!(
                                    graph.node_links(pair[0]).contains(&pair[1]),
                                    "case {case}: {:?} not a link",
                                    pair
                                );
                            }
                        }
                        (PathResult::LimitReached { .. } | PathResult::Unreachable, None) => {}
                        (other, expected) => panic!(
                            "case {case} {from}->{to} max {max_nodes}: {other:?} vs expected {expected:?}"
                        ),
                    }
                }
            }
        }
    }
}

// --- G5: nearest node and ring queries --------------------------------------

fn line4_graph() -> NavGraph {
    // X = [0, 2, 4, 9], Y = Z = 0; graph step 1 -> grid cell 3 as in plan 58 G5.
    let defs = [
        def([0.0, 0.0, 0.0], &[]),
        def([2.0, 0.0, 0.0], &[]),
        def([4.0, 0.0, 0.0], &[]),
        def([9.0, 0.0, 0.0], &[]),
    ];
    NavGraph::from_nodes(1.0, 4.0, [0.0, 0.0, 0.0], [10.0, 4.0, 4.0], &defs).expect("graph")
}

#[test]
fn nearest_node_ties_choose_the_lower_id_and_the_last_cell_is_found() {
    let graph = line4_graph();
    let info = graph.grid_info();
    assert!((info.cell_size - 3.0).abs() < 1e-6, "{info:?}");
    assert_eq!(info.cells_x, 3, "{info:?}");

    // Point X=3 is exactly between node 1 (X=2) and node 2 (X=4).
    assert_eq!(graph.nearest_node([3.0, 0.0, 0.0], 2.0), Some(1));
    let filter = NodeFilter::height_range(-1.0, 1.0);
    assert_eq!(
        graph.nearest_node_filtered([3.0, 0.0, 0.0], 2.0, &filter),
        Some(1)
    );
    // Far outside the grid: the rightmost node is clamped into the last cell.
    assert_eq!(graph.nearest_node([10.0, 0.0, 0.0], 1.0), Some(3));
    assert_eq!(
        graph.nearest_node_filtered([10.0, 0.0, 0.0], 1.0, &filter),
        Some(3)
    );

    // Ring queries from X=10 with radius 1 must include X=9 in the clamped
    // last cell (the old bounding box started past the grid and returned None).
    let all = NodeFilter::default();
    assert_eq!(graph.nearest_node_in_ring([10.0, 0.0, 0.0], 0.0, 1.0, &all), Some(3));
    assert_eq!(graph.ring_nodes([10.0, 0.0, 0.0], 0.0, 1.0, &all, 0), vec![3]);
    let seed = 0x5EED_1234u64;
    assert_eq!(graph.choose_ring_node([10.0, 0.0, 0.0], 0.0, 1.0, &all, seed), Some(3));
    assert_eq!(
        graph.choose_ring_node([10.0, 0.0, 0.0], 0.0, 1.0, &all, seed),
        graph.choose_ring_node([10.0, 0.0, 0.0], 0.0, 1.0, &all, seed)
    );
}

fn next_up(x: f32) -> f32 {
    if x == 0.0 {
        f32::from_bits(1)
    } else if x > 0.0 {
        f32::from_bits(x.to_bits() + 1)
    } else {
        f32::from_bits(x.to_bits() - 1)
    }
}

fn next_down(x: f32) -> f32 {
    if x == 0.0 {
        -f32::from_bits(1)
    } else if x > 0.0 {
        f32::from_bits(x.to_bits() - 1)
    } else {
        f32::from_bits(x.to_bits() + 1)
    }
}

fn brute_nearest(graph: &NavGraph, point: [f32; 3], max_dist: f32) -> Option<u32> {
    let limit = if max_dist.is_finite() && max_dist > 0.0 {
        max_dist
    } else {
        f32::INFINITY
    };
    let limit_sq = limit * limit;
    let mut best: Option<(f32, u32)> = None;
    for id in 0..graph.node_count() as u32 {
        let d = dist_sq(graph.node_position(id), point);
        if d > limit_sq {
            continue;
        }
        if best.map_or(true, |(bd, bid)| d < bd || (d == bd && id < bid)) {
            best = Some((d, id));
        }
    }
    best.map(|(_, id)| id)
}

fn brute_ring(
    graph: &NavGraph,
    point: [f32; 3],
    min_r: f32,
    max_r: f32,
) -> Option<Vec<u32>> {
    if !max_r.is_finite() || max_r <= 0.0 {
        return None;
    }
    let min_r = if min_r.is_finite() && min_r > 0.0 { min_r } else { 0.0 };
    if min_r > max_r {
        return None;
    }
    let min_sq = min_r * min_r;
    let max_sq = max_r * max_r;
    let mut hits: Vec<(f32, u32)> = (0..graph.node_count() as u32)
        .filter_map(|id| {
            let d = dist_sq(graph.node_position(id), point);
            (d >= min_sq && d <= max_sq).then_some((d, id))
        })
        .collect();
    hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Some(hits.into_iter().map(|(_, id)| id).collect())
}

#[test]
fn nearest_and_ring_queries_match_brute_force_including_ulp_boundaries() {
    let graphs = [line4_graph(), {
        let defs: Vec<NodeDef> = (0..20)
            .map(|i| {
                def(
                    [
                        (i % 5) as f32 * 1.7,
                        (i / 10) as f32 * 0.5,
                        (i / 5) as f32 * 1.3,
                    ],
                    &[],
                )
            })
            .collect();
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [8.0, 4.0, 6.0], &defs).unwrap()
    }];
    let filter = NodeFilter::height_range(-10.0, 10.0);
    let radii = [0.0f32, 0.5, 1.0, 1.7, 2.0, 3.0, 20.0];
    for graph in &graphs {
        let xs_base = [0.0f32, 1.7, 3.0, 4.0, 5.5, 8.0, 9.0, 10.0, -0.5];
        let zs_base = [0.0f32, 1.0, 2.0, 3.0, -0.5];
        let mut xs = Vec::new();
        for x in xs_base {
            xs.push(x);
            xs.push(next_up(x));
            xs.push(next_down(x));
        }
        for &x in &xs {
            for &z in &zs_base {
                let point = [x, 0.0, z];
                for &r in &radii {
                    let want = brute_nearest(graph, point, r);
                    assert_eq!(
                        graph.nearest_node(point, r),
                        want,
                        "nearest {point:?} r={r}"
                    );
                    assert_eq!(
                        graph.nearest_node_filtered(point, r, &filter),
                        want,
                        "filtered {point:?} r={r}"
                    );
                }
                for &(min_r, max_r) in &[(0.0f32, 1.0f32), (1.0, 2.0), (0.5, 3.0), (0.0, 20.0)] {
                    let want = brute_ring(graph, point, min_r, max_r);
                    let got = graph.nearest_node_in_ring(point, min_r, max_r, &filter);
                    assert_eq!(
                        got,
                        want.as_ref().and_then(|v| v.first().copied()),
                        "ring nearest {point:?} [{min_r}, {max_r}]"
                    );
                    let nodes = graph.ring_nodes(point, min_r, max_r, &filter, 0);
                    assert_eq!(
                        Some(nodes),
                        want,
                        "ring nodes {point:?} [{min_r}, {max_r}]"
                    );
                }
            }
        }
    }
}
// --- baseline: weight-1 A* against Dijkstra on small graphs -----------------

/// Plain Dijkstra over node links (cost = 3D euclidean link length).
fn dijkstra(graph: &NavGraph, from: u32, to: u32) -> Option<(f32, Vec<u32>)> {
    let n = graph.node_count();
    let mut dist = vec![f32::INFINITY; n];
    let mut prev = vec![u32::MAX; n];
    let mut done = vec![false; n];
    dist[from as usize] = 0.0;
    loop {
        let mut u = usize::MAX;
        let mut best = f32::INFINITY;
        for i in 0..n {
            if !done[i] && dist[i] < best {
                best = dist[i];
                u = i;
            }
        }
        if u == usize::MAX {
            break;
        }
        done[u] = true;
        if u == to as usize {
            break;
        }
        let pu = graph.node_position(u as u32);
        for v in graph.iter_links(u as u32) {
            let pv = graph.node_position(v);
            let nd = dist[u] + dist_sq(pu, pv).sqrt();
            if nd < dist[v as usize] {
                dist[v as usize] = nd;
                prev[v as usize] = u as u32;
            }
        }
    }
    if !dist[to as usize].is_finite() {
        return None;
    }
    let mut nodes = Vec::new();
    let mut cur = to;
    loop {
        nodes.push(cur);
        if cur == from {
            break;
        }
        cur = prev[cur as usize];
    }
    nodes.reverse();
    Some((dist[to as usize], nodes))
}

#[test]
fn weight_one_astar_matches_dijkstra_on_small_graphs() {
    let mut seed = 0x1234_5678_9ABC_DEF1u64;
    let mut rng = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let limits = PathLimits::default().heuristic_weight(1.0).max_expansions(0);
    for case in 0..12 {
        let n = 8usize;
        let positions: Vec<[f32; 3]> = (0..n)
            .map(|i| {
                [
                    (i % 4) as f32 * 1.4,
                    (i % 2) as f32 * 0.6,
                    (i / 4) as f32 * 1.9,
                ]
            })
            .collect();
        let mut defs: Vec<NodeDef> = positions.iter().map(|&p| def(p, &[])).collect();
        for i in 0..n {
            let degree = 1 + (rng() % 3) as usize;
            let mut links: Vec<u32> = Vec::new();
            for _ in 0..degree {
                let j = (rng() % n as u64) as usize;
                if i != j && !links.contains(&(j as u32)) {
                    links.push(j as u32);
                }
            }
            defs[i] = def(positions[i], &links);
        }
        let graph = NavGraph::from_nodes(
            0.5,
            4.0,
            [-10.0, 0.0, -10.0],
            [20.0, 10.0, 20.0],
            &defs,
        )
        .expect("graph");
        for from in 0..n as u32 {
            for to in 0..n as u32 {
                let expected = dijkstra(&graph, from, to);
                let got = graph.find_path(from, to, limits);
                match (got, expected) {
                    (PathResult::Found(path), Some((cost, _))) => {
                        assert!(
                            (path.cost - cost).abs() <= 1e-3 * (1.0 + cost),
                            "case {case} {from}->{to}: {} vs {cost}",
                            path.cost
                        );
                        assert_eq!(path.nodes[0], from);
                        assert_eq!(*path.nodes.last().unwrap(), to);
                        for pair in path.nodes.windows(2) {
                            assert!(graph.node_links(pair[0]).contains(&pair[1]));
                        }
                    }
                    (PathResult::Unreachable, None) => {}
                    (other, expected) => {
                        panic!("case {case} {from}->{to}: {other:?} vs {expected:?}")
                    }
                }
            }
        }
    }
}
