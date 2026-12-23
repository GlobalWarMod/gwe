//! Synthetic `level.ai` graphs: the node layouts of `level_graph_manager.h`
//! (versions 10, 7, 11, 12, 13), parser errors, A* semantics (shortest path,
//! directed links, unreachability, budgets, access masks), nearest-node
//! queries and the deterministic batch API.

use gwe_nav::{
    NavError, NavGraph, NodeDef, PathLimits, PathResult, SearchContext, HEADER_SIZE, INVALID_NODE,
    MAX_LINKS,
};

// --- level.ai writer (independent re-implementation of the packing) ---------

struct RawNode {
    x_cell: u32,
    z_cell: u32,
    y: u16,
    links: [u32; 4],
    high: u16,
    low: u16,
    plane: u16,
}

struct LevelBuilder {
    version: u32,
    size: f32,
    size_y: f32,
    aabb_min: [f32; 3],
    aabb_max: [f32; 3],
    nodes: Vec<RawNode>,
}

impl LevelBuilder {
    fn new(version: u32, size: f32, size_y: f32) -> Self {
        LevelBuilder {
            version,
            size,
            size_y,
            aabb_min: [0.0, 0.0, 0.0],
            aabb_max: [16.0, 8.0, 16.0],
            nodes: Vec::new(),
        }
    }

    fn row_length(&self) -> u32 {
        ((self.aabb_max[2] - self.aabb_min[2]) / self.size + 0.001 + 1.5).floor() as u32
    }

    fn link_mask(&self) -> u32 {
        match self.version {
            8 | 9 | 10 => (1 << 23) - 1,
            11 | 12 => (1 << 25) - 1,
            13 => (1 << 26) - 1,
            _ => (1 << 23) - 1,
        }
    }

    /// Adds a node placed at the given cell; links are node ids, `INVALID_NODE`
    /// means "no link".
    fn node(&mut self, x_cell: f32, z_cell: f32, y: f32, links: [u32; 4]) -> &mut Self {
        let mask = self.link_mask();
        let links = links.map(|l| if l == INVALID_NODE { mask } else { l });
        self.nodes.push(RawNode {
            x_cell: (x_cell / self.size).round() as u32,
            z_cell: (z_cell / self.size).round() as u32,
            y: ((y - self.aabb_min[1]) / self.size_y * 65535.0).round() as u16,
            links,
            high: 0x1234,
            low: 0xABCD,
            plane: 7,
        });
        self
    }

    fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.size_y.to_le_bytes());
        for v in self.aabb_min.iter().chain(self.aabb_max.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0xAAu8; 16]); // xrGUID
        assert_eq!(out.len(), HEADER_SIZE);

        let row_length = self.row_length();
        let link_bits: u32 = match self.version {
            8 | 9 | 10 => 23,
            11 | 12 => 25,
            _ => 26,
        };
        let data_bytes: usize = match self.version {
            8 | 9 | 10 => 12,
            _ => 13,
        };
        for node in &self.nodes {
            let mut bits: u128 = 0;
            for (i, link) in node.links.iter().enumerate() {
                bits |= (*link as u128) << (link_bits as usize * i);
            }
            let bytes = bits.to_le_bytes();
            out.extend_from_slice(&bytes[..data_bytes]);
            match self.version {
                8 | 9 => {
                    // NodeCompressed7: single cover, NodePosition4.
                    out.extend_from_slice(&node.high.to_le_bytes());
                    out.extend_from_slice(&node.plane.to_le_bytes());
                    let xz = node.x_cell * row_length + node.z_cell;
                    out.extend_from_slice(&xz.to_le_bytes()[..3]);
                    out.extend_from_slice(&node.y.to_le_bytes());
                }
                10 => {
                    out.extend_from_slice(&node.high.to_le_bytes());
                    out.extend_from_slice(&node.low.to_le_bytes());
                    out.extend_from_slice(&node.plane.to_le_bytes());
                    let xz = node.x_cell * row_length + node.z_cell;
                    out.extend_from_slice(&xz.to_le_bytes()[..3]);
                    out.extend_from_slice(&node.y.to_le_bytes());
                }
                11 => {
                    out.extend_from_slice(&node.high.to_le_bytes());
                    out.extend_from_slice(&node.low.to_le_bytes());
                    out.extend_from_slice(&node.plane.to_le_bytes());
                    let xz = node.x_cell * row_length + node.z_cell;
                    out.extend_from_slice(&xz.to_le_bytes()[..3]);
                    out.extend_from_slice(&node.y.to_le_bytes());
                }
                _ => {
                    // NodeCompressed12/13: NodePosition12 (4-byte xz).
                    out.extend_from_slice(&node.high.to_le_bytes());
                    out.extend_from_slice(&node.low.to_le_bytes());
                    out.extend_from_slice(&node.plane.to_le_bytes());
                    let xz = node.x_cell * row_length + node.z_cell;
                    out.extend_from_slice(&xz.to_le_bytes());
                    out.extend_from_slice(&node.y.to_le_bytes());
                }
            }
        }
        out
    }
}

/// Row-major chain of `count` nodes, 1 m apart along +x, every node linked to
/// the next 3 nodes (like the X-Ray 0.7 m grid neighbourhood).
fn chain_builder(version: u32, count: u32) -> LevelBuilder {
    let mut b = LevelBuilder::new(version, 0.5, 4.0);
    b.aabb_max = [count as f32 + 2.0, 4.0, 4.0];
    for i in 0..count {
        let links = [i + 1, i + 2, i + 3, INVALID_NODE].map(|l| if l >= count { INVALID_NODE } else { l });
        b.node(i as f32, 0.0, 0.0, links);
    }
    b
}

fn limits() -> PathLimits {
    PathLimits::default()
}

// --- parser ----------------------------------------------------------------

#[test]
fn parses_v10_nodes_positions_links_cover_plane() {
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.node(2.0, 4.0, 1.0, [1, 2, INVALID_NODE, INVALID_NODE]);
    b.node(3.0, 4.0, 1.0, [INVALID_NODE; 4]);
    b.node(2.0, 5.0, 1.0, [0, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
    let bytes = b.build();
    assert_eq!(bytes.len(), HEADER_SIZE + 3 * 23);

    let graph = NavGraph::parse_level_ai(&bytes).expect("parse");
    assert_eq!(graph.node_count(), 3);
    assert_eq!(graph.header().version, 10);
    assert_eq!(graph.header().node_size(), Some(23));
    assert_eq!(graph.header().cell_size, 0.5);
    assert_eq!(graph.header().cell_size_y, 4.0);
    assert_eq!(graph.header().vertex_count, 3);
    assert_eq!(graph.header().guid, [0xAA; 16]);
    assert_eq!(graph.row_length(), 33); // floor(16 / 0.5 + 0.001 + 1.5)

    // Positions: x/z from the packed cell, y from the 16-bit height.
    let p0 = graph.node_position(0);
    assert!((p0[0] - 2.0).abs() < 1e-4, "{p0:?}");
    assert!((p0[1] - 1.0).abs() < 0.01, "{p0:?}");
    assert!((p0[2] - 4.0).abs() < 1e-4, "{p0:?}");
    let p1 = graph.node_position(1);
    assert!((p1[0] - 3.0).abs() < 1e-4);
    assert!((p1[2] - 4.0).abs() < 1e-4);

    // Links: invalid slots become INVALID_NODE.
    let links0 = graph.node_links(0);
    assert_eq!(links0[0], 1);
    assert_eq!(links0[1], 2);
    assert_eq!(links0[2], INVALID_NODE);
    assert_eq!(links0[3], INVALID_NODE);
    assert_eq!(graph.node_links(1), [INVALID_NODE; 4]);
    assert_eq!(graph.iter_links(0).collect::<Vec<_>>(), vec![1, 2]);

    // Cover nibbles and plane.
    let cover = graph.node_cover(0).expect("cover");
    assert_eq!(cover.high, [0x4, 0x3, 0x2, 0x1]);
    assert_eq!(cover.low, [0xD, 0xC, 0xB, 0xA]);
    assert_eq!(graph.node_plane(0), Some(7));

    let stats = graph.stats();
    assert_eq!(stats.nodes, 3);
    assert_eq!(stats.links_valid, 3);
    assert_eq!(stats.links_empty, 12 - 3);
    assert_eq!(stats.isolated_nodes, 1);
    assert_eq!(stats.max_degree, 2);
    // No link points back into a self-loop or out of range.
    assert!(graph.is_valid_node(2));
    assert!(!graph.is_valid_node(3));
    assert!(graph.node_position(3)[0].is_nan());
    assert_eq!(graph.try_node_position(3), None);
}

#[test]
fn parses_every_supported_layout() {
    for version in [8u32, 9, 10, 11, 12, 13] {
        let mut b = LevelBuilder::new(version, 0.5, 4.0);
        b.node(1.0, 1.0, 0.5, [1, 2, INVALID_NODE, INVALID_NODE]);
        b.node(2.0, 1.0, 0.5, [2, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
        b.node(3.0, 1.0, 0.5, [0, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
        let bytes = b.build();
        let graph = NavGraph::parse_level_ai(&bytes).unwrap_or_else(|e| panic!("v{version}: {e}"));
        assert_eq!(graph.node_count(), 3, "v{version}");
        assert_eq!(graph.node_links(0)[..2], [1, 2], "v{version}");
        assert_eq!(graph.node_links(0)[2], INVALID_NODE, "v{version}");
        assert_eq!(graph.node_links(1)[0], 2, "v{version}");
        assert_eq!(graph.node_links(2)[0], 0, "v{version}");
        let p = graph.node_position(0);
        assert!((p[0] - 1.0).abs() < 1e-4, "v{version}: {p:?}");
        assert!((p[2] - 1.0).abs() < 1e-4, "v{version}: {p:?}");
        assert!((p[1] - 0.5).abs() < 0.01, "v{version}: {p:?}");
        // The shortest path through the chain is found on every layout.
        let path = graph.find_path(0, 2, limits()).path().expect("path");
        assert_eq!(path.nodes[0], 0, "v{version}");
        assert_eq!(*path.nodes.last().unwrap(), 2, "v{version}");
    }
}

#[test]
fn rejects_broken_files() {
    let bytes = chain_builder(10, 4).build();
    assert!(matches!(
        NavGraph::parse_level_ai(&bytes[..10]),
        Err(NavError::TooShort { .. })
    ));
    // Stale version.
    let mut bad_version = bytes.clone();
    bad_version[0] = 7;
    assert_eq!(
        NavGraph::parse_level_ai_lazy(&bad_version).err(),
        Some(NavError::UnsupportedVersion(7))
    );
    // Truncated vertex array.
    let cut = &bytes[..bytes.len() - 5];
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(cut),
        Err(NavError::TruncatedNodes { .. })
    ));
    // Zero vertices.
    let mut zero = bytes.clone();
    zero[4..8].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        NavGraph::parse_level_ai_lazy(&zero).err(),
        Some(NavError::EmptyGraph)
    );
    // Absurd vertex count.
    let mut huge = bytes.clone();
    huge[4..8].copy_from_slice(&(u32::MAX).to_le_bytes());
    assert_eq!(
        NavGraph::parse_level_ai_lazy(&huge).err(),
        Some(NavError::TooManyNodes(u32::MAX))
    );
    // A cell size of zero is unusable.
    let mut zero_cell = bytes.clone();
    zero_cell[8..12].copy_from_slice(&0.0f32.to_le_bytes());
    assert!(matches!(
        NavGraph::parse_level_ai_lazy(&zero_cell),
        Err(NavError::InvalidHeader(_))
    ));
    // A link pointing past the vertex array is ignored, not trusted.
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.node(1.0, 1.0, 0.0, [1, 99, INVALID_NODE, INVALID_NODE]);
    b.node(2.0, 1.0, 0.0, [INVALID_NODE; 4]);
    let graph = NavGraph::parse_level_ai(&b.build()).expect("parse");
    assert_eq!(graph.node_links(0), [1, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
}

// --- path search -----------------------------------------------------------

/// Four nodes on a line, forward links only: 0 -> 1 -> 2 -> 3.
fn line_graph() -> NavGraph {
    let defs = [
        NodeDef { position: [0.0, 0.0, 0.0], links: [1, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [1.0, 0.0, 0.0], links: [2, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [2.0, 0.0, 0.0], links: [3, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [3.0, 0.0, 0.0], links: [INVALID_NODE; 4] },
    ];
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [4.0, 4.0, 4.0], &defs).expect("graph")
}

#[test]
fn finds_the_only_path_on_a_line() {
    let graph = line_graph();
    match graph.find_path(0, 3, limits()) {
        PathResult::Found(path) => {
            assert_eq!(path.nodes, vec![0, 1, 2, 3]);
            assert!((path.length - 3.0).abs() < 1e-4, "{}", path.length);
            assert!((path.cost - path.length).abs() < 1e-4);
            assert_eq!(path.expansions, 3);
            assert_eq!(path.points(&graph).len(), 4);
        }
        other => panic!("expected a path, got {other:?}"),
    }
    // Same node: a one-element path.
    match graph.find_path(2, 2, limits()) {
        PathResult::Found(path) => {
            assert_eq!(path.nodes, vec![2]);
            assert_eq!(path.length, 0.0);
            assert_eq!(path.expansions, 0);
        }
        other => panic!("expected a degenerate path, got {other:?}"),
    }
    // The graph is directed: there is no way back.
    assert_eq!(graph.find_path(3, 0, limits()), PathResult::Unreachable);
    // Bad ids are reported, not indexed.
    assert_eq!(graph.find_path(0, 9, limits()), PathResult::InvalidNode(9));
    assert_eq!(graph.find_path(9, 0, limits()), PathResult::InvalidNode(9));
    assert_eq!(graph.find_path(INVALID_NODE, 0, limits()), PathResult::InvalidNode(INVALID_NODE));
}

/// Diamond: 0 -> 1 -> 2 (2 m) and 0 -> 3 -> 4 -> 2 (~3.4 m).
fn diamond_graph() -> NavGraph {
    let defs = [
        NodeDef { position: [0.0, 0.0, 0.0], links: [1, 3, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [1.0, 0.0, 0.0], links: [2, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [2.0, 0.0, 0.0], links: [INVALID_NODE; 4] },
        NodeDef { position: [1.0, 0.0, 1.0], links: [4, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
        NodeDef { position: [2.0, 0.0, 1.0], links: [2, INVALID_NODE, INVALID_NODE, INVALID_NODE] },
    ];
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [3.0, 4.0, 3.0], &defs).expect("graph")
}

#[test]
fn picks_the_shortest_route_and_respects_the_access_mask() {
    let graph = diamond_graph();
    let path = graph.find_path(0, 2, limits()).path().expect("path");
    assert_eq!(path.nodes, vec![0, 1, 2]);
    assert!((path.length - 2.0).abs() < 1e-4);

    // Blocking node 1 forces the long branch.
    let mut blocked = vec![false; graph.node_count()];
    blocked[1] = true;
    let path = graph.find_path_masked(0, 2, limits(), &blocked).path().expect("path");
    assert_eq!(path.nodes, vec![0, 3, 4, 2]);
    assert!(path.length > 3.0 && path.length < 3.5, "{}", path.length);

    // Blocking both branches makes it unreachable.
    blocked[3] = true;
    assert_eq!(graph.find_path_masked(0, 2, limits(), &blocked), PathResult::Unreachable);
    // A blocked start/goal is unreachable as well.
    let mut blocked_goal = vec![false; graph.node_count()];
    blocked_goal[2] = true;
    assert_eq!(graph.find_path_masked(0, 2, limits(), &blocked_goal), PathResult::Unreachable);
    // A short mask is treated as "not blocked" outside its length.
    let short = vec![false; 2];
    assert!(graph.find_path_masked(0, 2, limits(), &short).is_found());

    // An isolated node is unreachable.
    let defs = [
        NodeDef { position: [0.0, 0.0, 0.0], links: [INVALID_NODE; 4] },
        NodeDef { position: [1.0, 0.0, 0.0], links: [INVALID_NODE; 4] },
    ];
    let islands = NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [2.0, 4.0, 2.0], &defs).expect("graph");
    assert_eq!(islands.find_path(0, 1, limits()), PathResult::Unreachable);
    assert_eq!(islands.stats().isolated_nodes, 2);
}

#[test]
fn respects_the_expansion_and_length_budgets() {
    // 200 nodes in a row: 0 -> 1 -> ... -> 199.
    let defs: Vec<NodeDef> = (0..200)
        .map(|i| NodeDef {
            position: [i as f32, 0.0, 0.0],
            links: [
                if i + 1 < 200 { i + 1 } else { INVALID_NODE },
                INVALID_NODE,
                INVALID_NODE,
                INVALID_NODE,
            ],
        })
        .collect();
    let graph =
        NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [201.0, 4.0, 4.0], &defs).expect("graph");

    let full = graph.find_path(0, 199, limits()).path().expect("path");
    assert_eq!(full.nodes.len(), 200);
    assert!((full.length - 199.0).abs() < 1e-3);
    assert_eq!(full.expansions, 199);

    // The expansion budget stops the search.
    let tight = limits().max_expansions(10);
    match graph.find_path(0, 199, tight) {
        PathResult::LimitReached { expansions, best_node, best_dist } => {
            assert_eq!(expansions, 10);
            assert!(best_node <= 11, "best_node {best_node}");
            assert!((best_dist - (199.0 - best_node as f32)).abs() < 1e-3, "{best_dist}");
        }
        other => panic!("expected LimitReached, got {other:?}"),
    }
    // Zero means "no budget".
    let unlimited = graph.find_path(0, 199, limits().max_expansions(0));
    assert!(unlimited.is_found());

    // The path length cap prunes the search instead of reporting a false path.
    let capped = limits().max_path_nodes(10);
    match graph.find_path(0, 199, capped) {
        PathResult::LimitReached { best_node, .. } => assert!(best_node <= 9, "{best_node}"),
        other => panic!("expected LimitReached, got {other:?}"),
    }
    // A cap that fits the path changes nothing.
    let ok_cap = limits().max_path_nodes(200);
    let path = graph.find_path(0, 199, ok_cap).path().expect("path");
    assert_eq!(path.nodes.len(), 200);
}

#[test]
fn heuristic_weight_trades_length_for_expansions() {
    let graph = diamond_graph();
    let optimal = graph.find_path(0, 2, limits()).path().expect("path");
    let greedy = graph
        .find_path(0, 2, limits().heuristic_weight(4.0))
        .path()
        .expect("path");
    assert!(greedy.length >= optimal.length - 1e-4);
    assert!(greedy.expansions <= optimal.expansions);
    // Weights that make no sense fall back to 1.0 instead of breaking the search.
    assert!(graph.find_path(0, 2, limits().heuristic_weight(f32::NAN)).is_found());
    assert!(graph.find_path(0, 2, limits().heuristic_weight(0.0)).is_found());
}

#[test]
fn search_context_is_reusable_and_matches_the_thread_local_path() {
    let graph = diamond_graph();
    let mut ctx = SearchContext::with_node_count(graph.node_count());
    assert!(ctx.memory_bytes() > 0);
    for _ in 0..5 {
        let a = graph.find_path_in(&mut ctx, 0, 2, limits());
        let b = graph.find_path(0, 2, limits());
        assert_eq!(a, b);
        let c = graph.search(&mut ctx, 0, 4, limits(), None);
        assert!(c.is_found());
    }
    // A context sized for another graph is re-sized, not misused.
    let mut small = SearchContext::new();
    let line = line_graph();
    assert_eq!(line.find_path_in(&mut small, 0, 3, limits()).path().unwrap().nodes, vec![0, 1, 2, 3]);
    assert_eq!(graph.find_path_in(&mut small, 0, 2, limits()).path().unwrap().nodes, vec![0, 1, 2]);
}

#[test]
fn batch_queries_are_deterministic_and_ordered() {
    let graph = diamond_graph();
    let points = [
        ([0.0, 0.0, 0.0], [2.0, 0.0, 0.0]),
        ([2.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
        ([0.0, 0.0, 0.0], [2.0, 0.0, 1.0]),
        ([1.0, 0.0, 1.0], [2.0, 0.0, 0.0]),
        ([10.0, 10.0, 10.0], [0.0, 0.0, 0.0]), // nothing to snap to
    ];
    let batch = graph.find_paths_batch(&points, limits());
    assert_eq!(batch.len(), points.len());
    for (i, &(a, b)) in points.iter().enumerate() {
        assert_eq!(batch[i], graph.find_path_points(a, b, limits()), "query {i}");
    }
    assert!(batch[0].is_some());
    assert!(batch[1].is_none()); // directed graph: no way back
    assert!(batch[4].is_none());

    // Node pairs go through find_path and keep the query order.
    let pairs = [(0, 2), (2, 0), (2, 2), (0, 99)];
    let results = graph.find_paths_nodes_batch(&pairs, limits());
    assert_eq!(results.len(), pairs.len());
    for (i, &(a, b)) in pairs.iter().enumerate() {
        assert_eq!(results[i], graph.find_path(a, b, limits()), "pair {i}");
    }
    assert!(results[0].is_found());
    assert_eq!(results[1], PathResult::Unreachable);
    assert!(results[2].is_found());
    assert_eq!(results[3], PathResult::InvalidNode(99));
}

#[test]
fn path_between_world_points_snaps_to_the_nearest_nodes() {
    let graph = diamond_graph();
    let path = graph
        .find_path_points([0.1, 0.0, -0.1], [2.05, 0.0, 0.05], limits())
        .expect("path");
    assert_eq!(path.nodes, vec![0, 1, 2]);

    // Too far from any node with a small snap radius.
    let strict = limits().snap_distance(0.05);
    assert!(graph.find_path_points([0.6, 0.0, 0.5], [2.0, 0.0, 0.0], strict).is_none());
    // An unlimited snap radius still finds both ends.
    let loose = limits().snap_distance(0.0);
    assert!(graph.find_path_points([0.6, 0.0, 0.5], [2.0, 0.0, 0.0], loose).is_some());

    let mut ctx = SearchContext::new();
    let via_ctx = graph.find_path_points_in(&mut ctx, [0.1, 0.0, -0.1], [2.05, 0.0, 0.05], limits());
    assert_eq!(via_ctx.map(|p| p.nodes), Some(vec![0, 1, 2]));
}

// --- nearest node ----------------------------------------------------------

fn grid_graph(side: u32, spacing: f32) -> NavGraph {
    let span = spacing * side as f32;
    let defs: Vec<NodeDef> = (0..side * side)
        .map(|i| {
            let x = (i % side) as f32 * spacing;
            let z = (i / side) as f32 * spacing;
            NodeDef { position: [x, 0.0, z], links: [INVALID_NODE; 4] }
        })
        .collect();
    NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [span, 4.0, span], &defs).expect("graph")
}

#[test]
fn nearest_node_finds_exact_and_far_points() {
    let graph = grid_graph(10, 2.0); // 10x10 nodes, 2 m apart
    let info = graph.grid_info();
    assert!(info.cell_count() >= 1);
    assert!(graph.grid_ready());

    // Exactly on a node.
    for id in [0u32, 9, 33, 55, 99] {
        let p = graph.node_position(id);
        assert_eq!(graph.nearest_node(p, 0.5), Some(id), "node {id}");
    }
    // Between four nodes, closer to one of them.
    let near = graph.nearest_node([2.4, 0.0, 4.9], 5.0).expect("node");
    let pos = graph.node_position(near);
    assert!((pos[0] - 2.4).abs() <= 1.1 && (pos[2] - 4.9).abs() <= 1.1, "{pos:?}");

    // Distance limit: nothing within 0.1 m of the empty middle.
    assert_eq!(graph.nearest_node([1.0, 0.0, 1.0], 0.1), None);
    assert_eq!(graph.nearest_node([1.0, 0.0, 1.0], 2.0), Some(0)); // corner is 1.41 m away
    // Unlimited radius: far outside the AABB snaps to the closest corner.
    assert_eq!(graph.nearest_node([-100.0, 0.0, -100.0], 0.0), Some(0));
    assert_eq!(graph.nearest_node([100.0, 0.0, 100.0], f32::INFINITY), Some(99));
    // 3D distance includes the height: a node 30 m up is not the nearest.
    let mut defs: Vec<NodeDef> = (0..4)
        .map(|i| NodeDef { position: [i as f32, 0.0, 0.0], links: [INVALID_NODE; 4] })
        .collect();
    defs[2].position = [2.0, 30.0, 0.0];
    let tall = NavGraph::from_nodes(0.5, 4.0, [0.0, 0.0, 0.0], [4.0, 40.0, 4.0], &defs).expect("graph");
    assert_eq!(tall.nearest_node([2.2, 0.2, 0.2], 50.0), Some(3));
    assert_eq!(tall.nearest_node([2.2, 31.0, 0.2], 50.0), Some(2));

    // Non-finite queries return nothing instead of looping.
    assert_eq!(graph.nearest_node([f32::NAN, 0.0, 0.0], 1.0), None);
}

#[test]
fn nearest_node_matches_brute_force_over_a_dense_grid() {
    let graph = grid_graph(24, 1.5);
    let mut seed = 0x1234_5678_9ABC_DEF0u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    for _ in 0..200 {
        // Points slightly off the node lattice, so distances are not exact ties.
        let point = [next() * 36.0 + 0.13, next() * 3.0, next() * 36.0 + 0.07];
        let want = (0..graph.node_count() as u32)
            .min_by(|&a, &b| {
                let da = dist2(graph.node_position(a), point);
                let db = dist2(graph.node_position(b), point);
                da.partial_cmp(&db).unwrap().then(a.cmp(&b))
            })
            .unwrap();
        let got = graph.nearest_node(point, 0.0).expect("nearest");
        let d_want = dist2(graph.node_position(want), point).sqrt();
        let d_got = dist2(graph.node_position(got), point).sqrt();
        assert!((d_want - d_got).abs() < 1e-3, "got {got} ({d_got}), want {want} ({d_want})");
    }
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[test]
fn grid_is_built_lazily_and_matches_the_eager_parse() {
    let mut b = LevelBuilder::new(10, 0.5, 4.0);
    b.aabb_max = [8.0, 4.0, 8.0];
    for i in 0..8u32 {
        let next = if i + 1 < 8 { i + 1 } else { INVALID_NODE };
        b.node(i as f32, 1.0, 0.0, [next, INVALID_NODE, INVALID_NODE, INVALID_NODE]);
    }
    let bytes = b.build();
    let lazy = NavGraph::parse_level_ai_lazy(&bytes).expect("parse");
    assert!(!lazy.grid_ready());
    let eager = NavGraph::parse_level_ai(&bytes).expect("parse");
    assert!(eager.grid_ready());
    assert_eq!(lazy.grid_info(), eager.grid_info());
    // Path queries do not need the grid.
    let path = lazy.find_path(0, 7, limits()).path().expect("path");
    assert_eq!(path.nodes.len(), 8);
    assert!(!lazy.grid_ready());
    // The first nearest query builds it.
    assert_eq!(lazy.nearest_node(lazy.node_position(5), 0.01), Some(5));
    assert!(lazy.grid_ready());
    assert_eq!(
        lazy.nearest_node([3.2, 0.1, 1.1], 3.0),
        eager.nearest_node([3.2, 0.1, 1.1], 3.0)
    );
}

#[test]
fn from_nodes_rejects_bad_input() {
    assert!(matches!(
        NavGraph::from_nodes(0.5, 4.0, [0.0; 3], [1.0; 3], &[]),
        Err(NavError::EmptyGraph)
    ));
    let defs = [NodeDef { position: [0.0; 3], links: [INVALID_NODE; MAX_LINKS] }];
    assert!(matches!(
        NavGraph::from_nodes(0.0, 4.0, [0.0; 3], [1.0; 3], &defs),
        Err(NavError::InvalidHeader(_))
    ));
    assert!(matches!(
        NavGraph::from_nodes(0.5, 0.0, [0.0; 3], [1.0; 3], &defs),
        Err(NavError::InvalidHeader(_))
    ));
    let nan = [NodeDef { position: [f32::NAN, 0.0, 0.0], links: [INVALID_NODE; MAX_LINKS] }];
    assert!(matches!(
        NavGraph::from_nodes(0.5, 4.0, [0.0; 3], [1.0; 3], &nan),
        Err(NavError::InvalidHeader(_))
    ));
}
