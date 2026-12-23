//! Ring selection, floor/component filters, steep links, path options and the
//! component indices on synthetic graphs (compatibility of the old entry
//! points is covered by the existing `synthetic.rs` suite).

use gwe_nav::{
    NavGraph, NodeDef, NodeFilter, PathLimits, PathOptions, PathResult, SteepThreshold,
    INVALID_NODE, MAX_LINKS,
};

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn one_link(position: [f32; 3], to: u32) -> NodeDef {
    let mut links = [INVALID_NODE; MAX_LINKS];
    links[0] = to;
    NodeDef { position, links }
}

fn no_links(position: [f32; 3]) -> NodeDef {
    NodeDef {
        position,
        links: [INVALID_NODE; MAX_LINKS],
    }
}

/// `side x side` lattice in the y = 0 plane, `spacing` metres apart, no links.
fn grid_defs(side: u32, spacing: f32) -> Vec<NodeDef> {
    (0..side * side)
        .map(|i| {
            let x = (i % side) as f32 * spacing;
            let z = (i / side) as f32 * spacing;
            no_links([x, 0.0, z])
        })
        .collect()
}

fn grid_graph(side: u32, spacing: f32) -> NavGraph {
    let span = spacing * side as f32;
    let defs = grid_defs(side, spacing);
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [span, 4.0, span], &defs).expect("graph")
}

/// Two storeys of the same lattice: 64 ground nodes (y = 0) then 64 upper
/// nodes (y = 4), xz identical.
fn two_floor_graph() -> NavGraph {
    let side = 8u32;
    let spacing = 2.0;
    let mut defs = grid_defs(side, spacing);
    for i in 0..side * side {
        let x = (i % side) as f32 * spacing;
        let z = (i / side) as f32 * spacing;
        defs.push(no_links([x, 4.0, z]));
    }
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [16.0, 6.0, 16.0], &defs).expect("graph")
}

// --- ring selection --------------------------------------------------------

#[test]
fn nearest_node_in_ring_respects_the_radius_bounds() {
    let graph = grid_graph(10, 2.0); // 10x10 nodes, 2 m apart
    let mut best_hits = 0usize;
    for (px, pz) in [(9.0, 9.0), (3.0, 7.5), (0.0, 0.0), (18.0, 18.0)] {
        for &(min_r, max_r) in &[(3.0, 6.0), (0.0, 2.5), (5.0, 7.5), (2.0, 3.0)] {
            let point = [px, 0.0, pz];
            let got = graph.nearest_node_in_ring(point, min_r, max_r, &NodeFilter::default());
            // Brute force reference: closest node inside the annulus, ties by id.
            let want = (0..graph.node_count() as u32)
                .filter(|&id| {
                    let d = dist(graph.node_position(id), point);
                    d >= min_r && d <= max_r
                })
                .min_by(|&a, &b| {
                    let da = dist(graph.node_position(a), point);
                    let db = dist(graph.node_position(b), point);
                    da.partial_cmp(&db).unwrap().then(a.cmp(&b))
                });
            assert_eq!(got, want, "point {point:?} ring [{min_r}, {max_r}]");
            if let Some(id) = got {
                best_hits += 1;
                let d = dist(graph.node_position(id), point);
                assert!(
                    d >= min_r - 1e-4 && d <= max_r + 1e-4,
                    "node {id} at {d} m is outside [{min_r}, {max_r}]"
                );
            }
        }
    }
    assert!(best_hits > 0, "the ring test must find at least one node");

    // Degenerate arguments: empty rings and bad points return None.
    let g = &graph;
    assert_eq!(
        g.nearest_node_in_ring([9.0, 0.0, 9.0], 5.0, 3.0, &NodeFilter::default()),
        None
    );
    assert_eq!(
        g.nearest_node_in_ring([9.0, 0.0, 9.0], 0.0, 0.0, &NodeFilter::default()),
        None
    );
    assert_eq!(
        g.nearest_node_in_ring([9.0, 0.0, 9.0], 0.0, f32::NAN, &NodeFilter::default()),
        None
    );
    assert_eq!(
        g.nearest_node_in_ring([f32::NAN, 0.0, 0.0], 0.0, 5.0, &NodeFilter::default()),
        None
    );
    // A point far outside the grid has nothing in a small ring.
    assert_eq!(
        g.nearest_node_in_ring([1000.0, 0.0, 1000.0], 1.0, 5.0, &NodeFilter::default()),
        None
    );
}

#[test]
fn choose_ring_node_is_deterministic_and_seed_driven() {
    let graph = grid_graph(10, 2.0);
    let point = [9.0, 0.0, 9.0];
    let filter = NodeFilter::default();
    let mut distinct = std::collections::BTreeSet::new();
    for seed in 0..200u64 {
        let a = graph.choose_ring_node(point, 3.0, 10.0, &filter, seed);
        let b = graph.choose_ring_node(point, 3.0, 10.0, &filter, seed);
        assert_eq!(a, b, "seed {seed} must be reproducible");
        let id = a.expect("ring [3, 10] m around the lattice centre is not empty");
        let d = dist(graph.node_position(id), point);
        assert!(
            d >= 3.0 - 1e-4 && d <= 10.0 + 1e-4,
            "seed {seed}: node {id} at {d} m"
        );
        distinct.insert(id);
    }
    assert!(
        distinct.len() >= 8,
        "200 seeds must cover many nodes of the ring, got {}",
        distinct.len()
    );
    // Out-of-range requests are None.
    assert_eq!(graph.choose_ring_node(point, 20.0, 25.0, &filter, 1), None);
    assert_eq!(
        graph.choose_ring_node([f32::NAN, 0.0, 0.0], 1.0, 5.0, &filter, 1),
        None
    );
}

#[test]
fn ring_nodes_are_sorted_limited_and_recycled() {
    let graph = grid_graph(10, 2.0);
    let point = [9.0, 0.0, 9.0];
    let filter = NodeFilter::default();
    let all = graph.ring_nodes(point, 3.0, 10.0, &filter, 0);
    assert!(all.len() > 10);
    for pair in all.windows(2) {
        let da = dist(graph.node_position(pair[0]), point);
        let db = dist(graph.node_position(pair[1]), point);
        assert!(da < db + 1e-6, "ring list must be sorted by distance");
    }
    let top5 = graph.ring_nodes(point, 3.0, 10.0, &filter, 5);
    assert_eq!(top5, all[..5]);

    // ring_nodes_into reuses the caller's buffer: no reallocation once warm.
    let mut buf: Vec<u32> = Vec::with_capacity(all.len() + 4);
    let cap = buf.capacity();
    assert_eq!(
        graph.ring_nodes_into(point, 3.0, 10.0, &filter, &mut buf, 0),
        all.len()
    );
    assert_eq!(buf, all);
    assert_eq!(buf.capacity(), cap, "recycled buffer must not grow");
    assert_eq!(
        graph.ring_nodes_into(point, 3.0, 10.0, &filter, &mut buf, 3),
        3
    );
    assert_eq!(buf, all[..3]);
}

// --- floor / plane / component filters ------------------------------------

#[test]
fn floor_filter_separates_stacked_storeys() {
    let graph = two_floor_graph();
    assert_eq!(graph.node_count(), 128);
    let point = [7.1, 0.5, 7.2];
    let ground = NodeFilter::floor(0.0, 1.5);
    let upper = NodeFilter::floor(4.0, 1.5);

    let g = graph
        .nearest_node_filtered(point, 5.0, &ground)
        .expect("ground node");
    assert!(g < 64, "ground id expected, got {g}");
    assert!((graph.node_position(g)[1] - 0.0).abs() < 1e-4);
    let u = graph
        .nearest_node_filtered(point, 5.0, &upper)
        .expect("upper node");
    assert!(u >= 64, "upper id expected, got {u}");
    assert!((graph.node_position(u)[1] - 4.0).abs() < 1e-4);
    // The upper and the ground nodes share xz: the plain nearest_node picks
    // the ground one (closer in 3D).
    assert_eq!(graph.nearest_node(point, 5.0), Some(g));

    // Default filter is byte-for-byte the old nearest_node.
    let unfiltered = NodeFilter::default();
    assert!(unfiltered.is_unfiltered());
    assert_eq!(
        graph.nearest_node_filtered(point, 3.0, &unfiltered),
        graph.nearest_node(point, 3.0)
    );
    let any = NodeFilter::new();
    assert_eq!(
        graph.nearest_node_filtered(point, 0.0, &any),
        graph.nearest_node(point, 0.0)
    );

    // A tolerance band between the storeys matches nothing.
    let between = NodeFilter::floor(2.0, 1.0);
    assert_eq!(graph.nearest_node_filtered(point, 10.0, &between), None);
    // Absolute range: only the upper storey.
    let high = NodeFilter::height_range(1.0, 5.0);
    assert_eq!(graph.nearest_node_filtered(point, 5.0, &high), Some(u));
    // y_max only.
    let low = NodeFilter::new().max_y(0.5);
    assert_eq!(graph.nearest_node_filtered(point, 5.0, &low), Some(g));
    // Plane filter: `from_nodes` graphs store plane 0 on every node.
    assert_eq!(
        graph.nearest_node_filtered(point, 5.0, &NodeFilter::new().plane(0)),
        Some(g)
    );
    assert_eq!(
        graph.nearest_node_filtered(point, 5.0, &NodeFilter::new().plane(7)),
        None
    );

    // Filtered ring respects the floor as well.
    let ring_up = graph
        .nearest_node_in_ring(point, 3.0, 8.0, &upper)
        .expect("upper ring node");
    assert!(ring_up >= 64);
    let d = dist(graph.node_position(ring_up), point);
    assert!(d >= 3.0 && d <= 8.0, "{d} m");
    // Ring of the ground filter only yields ground nodes.
    for id in graph.ring_nodes(point, 3.0, 8.0, &ground, 0) {
        assert!(id < 64, "ground ring returned {id}");
    }
}

#[test]
fn component_and_steep_node_filters() {
    // Two fully linked islands: A at the origin, B 100 m away along x.
    let side = 4u32;
    let spacing = 2.0;
    let mut defs: Vec<NodeDef> = Vec::new();
    for island in 0..2u32 {
        let base_x = island as f32 * 100.0;
        for i in 0..side * side {
            let x = (i % side) as f32 * spacing;
            let z = (i / side) as f32 * spacing;
            let mut links = [INVALID_NODE; MAX_LINKS];
            let mut degree = 0usize;
            if i % side + 1 < side {
                links[degree] = island * side * side + i + 1;
                degree += 1;
            }
            if i / side + 1 < side {
                links[degree] = island * side * side + i + side;
            }
            defs.push(NodeDef {
                position: [base_x + x, 0.0, z],
                links,
            });
        }
    }
    // Island A is nodes 0..16 at x in 0..6, island B is 16..32 at x in 100..106.
    let graph =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [106.0, 4.0, 8.0], &defs).expect("graph");
    assert_eq!(graph.weak_component_count(), 2);
    let comp_a = graph.weak_component(0).unwrap();
    let comp_b = graph.weak_component(16).unwrap();
    assert_ne!(comp_a, comp_b);
    assert_eq!(graph.weak_component(99), None);

    let near_b = [101.0, 0.0, 1.0];
    let island_a = NodeFilter::new().component(comp_a);
    let island_b = NodeFilter::new().component(comp_b);
    assert_eq!(graph.nearest_node_filtered(near_b, 20.0, &island_a), None);
    let hit = graph
        .nearest_node_filtered(near_b, 20.0, &island_b)
        .expect("node of B");
    assert!(hit >= 16 && hit < 32);
    assert_eq!(
        graph.nearest_node_in_ring(near_b, 1.0, 20.0, &island_a),
        None
    );
    assert!(graph
        .nearest_node_in_ring(near_b, 1.0, 20.0, &island_b)
        .is_some());

    // Node steep policy: 0 has only a steep link (3 m drop), 2 has a flat one.
    let defs = [
        one_link([0.0, 3.0, 0.0], 1),
        no_links([0.0, 0.0, 0.0]),
        one_link([10.0, 0.0, 0.0], 3),
        no_links([11.0, 0.0, 0.0]),
    ];
    let graph =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [12.0, 4.0, 4.0], &defs).expect("graph");
    assert!(graph.is_link_steep(0, 1));
    assert!(!graph.is_link_steep(2, 3));
    assert_eq!(graph.node_steep_mask(0), 0b1);
    assert_eq!(graph.node_steep_mask(2), 0);
    let no_steep = NodeFilter::new().allow_steep(false);
    // Node 0 has only a steep link and is rejected; the link-less node 1 is not
    // a steep dead end, so a tight query around node 0 finds nothing.
    assert_eq!(
        graph.nearest_node_filtered([0.1, 3.0, 0.1], 0.5, &no_steep),
        None
    );
    assert_eq!(
        graph.nearest_node_filtered([0.1, 3.0, 0.1], 0.5, &NodeFilter::default()),
        Some(0)
    );
    assert_eq!(
        graph.nearest_node_filtered([10.1, 0.0, 0.1], 5.0, &no_steep),
        Some(2)
    );
}

// --- steep links and path options -----------------------------------------

/// Node 1 has a steep shortcut to the goal (node 2) and a 6-hop staircase
/// (3 -> 4 -> 5 -> 6 -> 7 -> 2) with <= 0.5 m steps.
fn steep_graph() -> NavGraph {
    let defs = vec![
        one_link([0.0, 0.0, 0.0], 1), // 0
        NodeDef {
            position: [1.0, 0.0, 0.0], // 1
            links: [2, 3, INVALID_NODE, INVALID_NODE],
        },
        no_links([2.0, 2.5, 0.0]),    // 2 goal
        one_link([1.0, 0.5, 1.0], 4), // 3
        one_link([1.0, 1.0, 2.0], 5), // 4
        one_link([1.0, 1.5, 3.0], 6), // 5
        one_link([1.0, 2.0, 4.0], 7), // 6
        one_link([2.0, 2.5, 4.0], 2), // 7
    ];
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [4.0, 4.0, 6.0], &defs).expect("graph")
}

#[test]
fn steep_link_flags_and_statistics() {
    let graph = steep_graph();
    assert!(graph.is_link_steep(1, 2), "2.5 m drop over 1 m is steep");
    assert!(!graph.is_link_steep(1, 3));
    assert!(!graph.is_link_steep(7, 2));
    assert!(!graph.is_link_steep(2, 1), "not a link");
    assert!(!graph.is_link_steep(99, 0), "bad id");
    // The bitmask agrees with the geometry test.
    for id in 0..graph.node_count() as u32 {
        for (slot, &to) in graph
            .node_links(id)
            .iter()
            .take_while(|&&l| l != INVALID_NODE)
            .enumerate()
        {
            let by_mask = (graph.node_steep_mask(id) >> slot) & 1 != 0;
            assert_eq!(by_mask, graph.is_link_steep(id, to), "link {id} -> {to}");
        }
    }

    let info = graph
        .link_info(1, 2, &SteepThreshold::DEFAULT)
        .expect("link info");
    assert_eq!(info.from, 1);
    assert_eq!(info.to, 2);
    assert!((info.dy - 2.5).abs() < 1e-4);
    assert!((info.horizontal - 1.0).abs() < 1e-4);
    assert!((info.angle_deg - 68.198).abs() < 0.01, "{}", info.angle_deg);
    assert!(info.steep);
    assert!(graph.link_info(2, 1, &SteepThreshold::DEFAULT).is_none());

    let stats = graph.steep_link_stats(&SteepThreshold::DEFAULT);
    assert_eq!(stats.links, 8);
    assert_eq!(stats.steep, 1);
    assert_eq!(stats.steep_by_dy, 1);
    assert!((stats.max_dy - 2.5).abs() < 1e-4);
    assert!((stats.max_angle_deg - 68.198).abs() < 0.01);

    // Threshold parameterisation on a 0.5 m step with a 0.4 m horizontal run
    // (slope 51.3°, under the 0.8 m height limit but over the 45° slope).
    let slope = [one_link([0.0, 0.0, 0.0], 1), no_links([0.4, 0.5, 0.0])];
    let slope =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [2.0, 4.0, 2.0], &slope).expect("graph");
    assert!(
        slope.is_link_steep(0, 1),
        "51° slope trips the default angle test"
    );
    assert!(!slope.is_link_steep_with(0, 1, &SteepThreshold::dy_only(0.8)));
    assert!(slope.is_link_steep_with(0, 1, &SteepThreshold::dy_only(0.4)));
    assert!(slope.is_link_steep_with(0, 1, &SteepThreshold::new(0.0, 45.0)));
    assert!(!slope.is_link_steep_with(0, 1, &SteepThreshold::new(0.8, 60.0)));
    let stats = slope.steep_link_stats(&SteepThreshold::dy_only(0.8));
    assert_eq!(
        (
            stats.links,
            stats.steep,
            stats.steep_by_dy,
            stats.steep_by_angle
        ),
        (1, 0, 0, 0)
    );
    let info = slope.link_info(0, 1, &SteepThreshold::DEFAULT).unwrap();
    assert!((info.angle_deg - 51.34).abs() < 0.05, "{}", info.angle_deg);
    assert!((info.length - 0.6403).abs() < 1e-3, "{}", info.length);
}

#[test]
fn path_options_control_steep_links() {
    let graph = steep_graph();
    let limits = PathLimits::default();

    // Default options are neutral and identical to the old find_path.
    let plain = graph.find_path(1, 2, limits);
    let with_default = graph.find_path_with_options(1, 2, limits, &PathOptions::default());
    assert_eq!(plain, with_default);
    assert_eq!(with_default.path_ref().unwrap().nodes, vec![1, 2]);
    assert_eq!(
        with_default
            .path_ref()
            .unwrap()
            .steep_link_count(&graph, &SteepThreshold::DEFAULT),
        1
    );

    // Forbid steep: the staircase is the only route left.
    let forbid = PathOptions::new().forbid_steep();
    let stairs = graph
        .find_path_with_options(1, 2, limits, &forbid)
        .path()
        .expect("stairs path");
    assert_eq!(stairs.nodes, vec![1, 3, 4, 5, 6, 7, 2]);
    assert_eq!(stairs.steep_link_count(&graph, &SteepThreshold::DEFAULT), 0);
    assert!(!stairs.has_steep_link(&graph, &SteepThreshold::DEFAULT));
    assert!(stairs.length > plain.path_ref().unwrap().length + 5.0);
    // Non-steep path: cost equals the geometric length.
    assert!((stairs.cost - stairs.length).abs() < 1e-4);

    // Penalty: a small multiplier keeps the shortcut but raises its cost.
    let greedy_cost = PathOptions::new().steep_penalty(1.5);
    let penalised = graph
        .find_path_with_options(1, 2, limits, &greedy_cost)
        .path()
        .expect("penalised shortcut");
    assert_eq!(penalised.nodes, vec![1, 2]);
    assert!((penalised.length - plain.path_ref().unwrap().length).abs() < 1e-4);
    assert!((penalised.cost - penalised.length * 1.5).abs() < 1e-3);

    // A heavy penalty makes the staircase cheaper even though steep is allowed.
    let heavy = PathOptions::new().steep_penalty(10.0);
    let detour = graph
        .find_path_with_options(1, 2, limits, &heavy)
        .path()
        .expect("detour");
    assert_eq!(detour.nodes, vec![1, 3, 4, 5, 6, 7, 2]);

    // Degenerate penalties are clamped to 1.0 (no discount, never a crash).
    for bad in [0.0, 0.5, -3.0, f32::NAN, f32::INFINITY] {
        let opts = PathOptions::new().steep_penalty(bad);
        let p = graph
            .find_path_with_options(1, 2, limits, &opts)
            .path()
            .expect("path");
        assert_eq!(p.nodes, vec![1, 2]);
        assert!((p.cost - p.length).abs() < 1e-4);
    }

    // Custom threshold disables the angle criterion: the 2.5 m drop still
    // trips dy > 0.8, a 0.5 m drop would not.
    let dy_only = PathOptions::new().steep_threshold(SteepThreshold::dy_only(0.8));
    let p = graph
        .find_path_with_options(1, 2, limits, &dy_only)
        .path()
        .unwrap();
    assert_eq!(p.nodes, vec![1, 2]);

    // The mask + options combination behaves like options alone on this graph.
    let blocked = vec![false; graph.node_count()];
    assert_eq!(
        graph.find_path_masked_with_options(1, 2, limits, &blocked, &forbid),
        graph.find_path_with_options(1, 2, limits, &forbid)
    );
    let mut block_goal = vec![false; graph.node_count()];
    block_goal[2] = true;
    assert_eq!(
        graph.find_path_masked_with_options(1, 2, limits, &block_goal, &forbid),
        PathResult::Unreachable
    );
}

#[test]
fn forbidding_steep_links_can_make_a_pair_unreachable() {
    let defs = [one_link([0.0, 0.0, 0.0], 1), no_links([2.0, 3.0, 0.0])];
    let graph =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [2.0, 4.0, 2.0], &defs).expect("graph");
    let limits = PathLimits::default();
    assert!(graph.find_path(0, 1, limits).is_found());
    assert_eq!(
        graph.find_path_with_options(0, 1, limits, &PathOptions::new().forbid_steep()),
        PathResult::Unreachable
    );
    assert!(
        graph.can_reach(0, 1) == Some(true),
        "the graph itself is connected"
    );
}

// --- components and fast failure ------------------------------------------

#[test]
fn components_and_can_reach_fast_fail() {
    // 0 -> 1 -> 2 chain plus an isolated 3 -> 4 pair.
    let defs = [
        one_link([0.0, 0.0, 0.0], 1),
        one_link([1.0, 0.0, 0.0], 2),
        no_links([2.0, 0.0, 0.0]),
        one_link([10.0, 0.0, 0.0], 4),
        no_links([11.0, 0.0, 0.0]),
    ];
    let graph =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [12.0, 4.0, 2.0], &defs).expect("graph");
    let limits = PathLimits::default();

    // Weak components join what the undirected links join.
    assert_eq!(graph.weak_component(0), graph.weak_component(2));
    assert_eq!(graph.weak_component(3), graph.weak_component(4));
    assert_ne!(graph.weak_component(0), graph.weak_component(3));
    assert_eq!(graph.weak_component_count(), 2);
    // Every node of a one-way chain is its own strong component.
    assert_ne!(graph.strong_component(0), graph.strong_component(2));
    assert_eq!(graph.strong_component_count(), 5);
    assert_eq!(graph.strong_component(99), None);

    // Reachability on the condensation DAG is exact.
    assert_eq!(graph.can_reach(0, 2), Some(true));
    assert_eq!(graph.can_reach(0, 4), Some(false));
    assert_eq!(graph.can_reach(2, 0), Some(false));
    assert_eq!(graph.can_reach(3, 4), Some(true));
    assert_eq!(graph.can_reach(0, 0), Some(true));
    assert_eq!(graph.can_reach(99, 0), None);

    // Reversed and cross-island pairs fail without a search.
    assert_eq!(graph.find_path(2, 0, limits), PathResult::Unreachable);
    assert_eq!(graph.find_path(0, 4, limits), PathResult::Unreachable);
    assert!(graph.find_path(0, 2, limits).is_found());
    assert!(graph.find_path(3, 4, limits).is_found());
    // A capped path on a reachable pair still reports LimitReached.
    let capped = limits.max_expansions(1);
    assert!(matches!(
        graph.find_path(0, 2, capped),
        PathResult::LimitReached { .. }
    ));
}

// --- batch API with options / filters -------------------------------------

#[test]
fn batch_with_options_matches_single_queries() {
    let graph = steep_graph();
    let limits = PathLimits::default();
    let forbid = PathOptions::new().forbid_steep();
    let pairs = [(1, 2), (0, 2), (2, 0), (1, 2), (7, 2)];
    let batch = graph.find_paths_nodes_batch_with_options(&pairs, limits, &forbid);
    assert_eq!(batch.len(), pairs.len());
    for (i, &(a, b)) in pairs.iter().enumerate() {
        assert_eq!(
            batch[i],
            graph.find_path_with_options(a, b, limits, &forbid),
            "pair {i}"
        );
    }
    assert!(batch[0].is_found());
    assert_eq!(batch[2], PathResult::Unreachable);

    // Point-to-point batch with a floor filter snaps both ends on the floor
    // and routes with the options.
    let floor = graph;
    let filter = NodeFilter::floor(2.5, 0.6);
    let points = [
        ([2.0, 2.5, 4.0], [2.0, 2.5, 0.0]), // node 7 to node 2: both on the upper floor
        ([0.0, 0.0, 0.0], [2.0, 2.5, 0.0]), // 0 is on the ground: filtered out
    ];
    let batch = floor.find_paths_batch_with_options(&points, limits, &filter, &forbid);
    for (i, &(a, b)) in points.iter().enumerate() {
        assert_eq!(
            batch[i],
            floor.find_path_points_filtered(a, b, limits, &filter, &forbid),
            "point query {i}"
        );
    }
    assert!(batch[0].is_some());
    assert!(batch[1].is_none());
    // The steep-free route exists on the upper floor: 7 -> 2 is the only link.
    let path = batch[0].as_ref().unwrap();
    assert_eq!(path.nodes, vec![7, 2]);
}

// --- compatibility of the old API ------------------------------------------

#[test]
fn old_entry_points_keep_their_behaviour() {
    let graph = steep_graph();
    let limits = PathLimits::default();
    // Neutral options == old find_path on every pair.
    for a in 0..graph.node_count() as u32 {
        for b in 0..graph.node_count() as u32 {
            assert_eq!(
                graph.find_path(a, b, limits),
                graph.find_path_with_options(a, b, limits, &PathOptions::default()),
                "pair {a} -> {b}"
            );
            assert_eq!(
                graph.find_path(a, b, limits),
                graph.search_with_options(
                    &mut gwe_nav::SearchContext::new(),
                    a,
                    b,
                    limits,
                    None,
                    &PathOptions::default()
                ),
                "pair {a} -> {b} (explicit context)"
            );
        }
    }
    // nearest_node is unchanged by the filter machinery.
    assert_eq!(graph.nearest_node([1.0, 0.0, 0.0], 0.5), Some(1));
    assert_eq!(
        graph.nearest_node([1.0, 0.0, 0.0], 0.5),
        graph.nearest_node_filtered([1.0, 0.0, 0.0], 0.5, &NodeFilter::default())
    );
}
