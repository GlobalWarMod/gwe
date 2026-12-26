//! `gwe-nav` — navigation over the X-Ray AI graphs (`level.ai`) for the
//! GlobalWar Engine.
//!
//! The crate has no engine, ECS or asset dependencies: it reads a `level.ai`
//! byte slice, keeps the full vertex array (positions, links, cover, plane) and
//! answers nearest-node and A* path queries. Node ids are the file indices,
//! i.e. the numbering X-Ray itself uses.
//!
//! # Layers
//!
//! * [`NavGraph`] — the parsed graph: [`NavGraph::parse_level_ai`] (full file,
//!   builds the spatial grid), [`NavGraph::parse_level_ai_lazy`] (grid on
//!   demand), [`NavGraph::from_nodes`] (procedural/test graphs);
//!   [`NavGraph::node_count`], [`NavGraph::node_position`],
//!   [`NavGraph::node_links`], [`NavGraph::node_cover`], [`NavGraph::stats`].
//! * [`NavGraph::nearest_node`] — closest vertex to a world point inside a
//!   radius, through a CSR grid over the xz plane (ring search, `O(1)` typical).
//!   A point whose distance to the node bounding box already exceeds the
//!   radius is rejected before the walk (`O(1)` for far queries, plan 58 G6);
//!   [`NavGraph::nearest_node_with_stats`] also reports the cells visited.
//! * [`NavGraph::find_path`] / [`NavGraph::find_path_in`] — A* between node
//!   ids with [`PathLimits`] (expansion budget, path length cap, heuristic
//!   weight) and an optional X-Ray style per-node access mask
//!   ([`NavGraph::find_path_masked`], [`NavGraph::search`],
//!   [`NavGraph::find_path_with_options`]).
//! * [`PathOptions`] — per-query link policy: forbid steep links
//!   (`allow_steep = false`) or penalise them (`steep_penalty`), with a
//!   configurable [`SteepThreshold`] (default `|dy| > 0.8 m` or slope `> 45°`,
//!   precomputed at parse time as a per-node bitmask).
//! * [`NodeFilter`] — floor/height band (levels are stacked by height: no
//!   floor id exists in `level.ai`), geometry normal code (`plane` is a
//!   compressed surface normal, [`decode_plane_normal`], not a floor id), weak
//!   connected component and steep policy for
//!   [`NavGraph::nearest_node_filtered`], [`NavGraph::nearest_node_in_ring`],
//!   [`NavGraph::choose_ring_node`], [`NavGraph::ring_nodes`] and
//!   [`NavGraph::find_path_points_filtered`].
//! * [`NavGraph::find_path_points`] — nearest node snapping plus A*.
//! * [`SearchContext`] — reusable per-node scratch (one per thread); the
//!   context-less entry points use a thread-local one.
//! * [`NavGraph::find_paths_batch`] / [`NavGraph::find_paths_nodes_batch`] —
//!   rayon-parallel batches with a deterministic result order (plus the
//!   `*_with_options` variants).
//! * [`NavGraph::weak_component`] / [`NavGraph::strong_component`] — connected
//!   components built once (`O(V + E)`); [`NavGraph::can_reach`] answers
//!   directed reachability on the condensation DAG in `O(1)`.
//!   [`NavGraph::can_reach_with_options`] does the same for the effective link
//!   policy of a query (the forbid-steep profile has its own cached component
//!   index, invalidated when the profile changes), and
//!   [`NavGraph::can_reach_masked`] adds a bounded reachability search with a
//!   short failure cache for dynamic access masks (plan 58 G2).
//!
//! # Format
//!
//! `level.ai` is `hdrNODES8` (`xray-16/src/Common/LevelStructure.hpp`) followed
//! by a flat vertex array; one record per vertex, 21..25 bytes depending on the
//! `xrAI_Versions` value (8..=13, GW ships version 10). A record holds four
//! packed link ids, the cover nibbles, the plane code and the packed xz/y
//! position. The file carries no access masks — X-Ray keeps those at runtime.
//! The parser rejects a vertex count above the addressable range of the
//! concrete layout (the 23-bit link ids of versions 8..=10 cap the graph at
//! 8 388 607 vertices), an inverted AABB, a packed xz outside the header grid
//! and non-finite decoded coordinates; a link id that is not the empty-slot
//! sentinel but points past the vertex array is counted as a lost reference
//! (`NavGraphStats::links_broken`).
//!
//! # Example
//!
//! ```
//! use gwe_nav::{NavGraph, PathLimits};
//!
//! fn plan(bytes: &[u8], from: [f32; 3], to: [f32; 3]) -> Option<f32> {
//!     let graph = NavGraph::parse_level_ai(bytes).ok()?;
//!     let limits = PathLimits::default().max_expansions(50_000);
//!     match graph.find_path_points(from, to, limits) {
//!         Some(path) => Some(path.length),
//!         None => None,
//!     }
//! }
//! ```
//!
//! # Limitations
//!
//! * `level.ai` is the AI graph of X-Ray, not a navmesh: nodes are sample
//!   points of walkable space, a link is a walkable straight step. There is no
//!   agent radius, no portal/physics check, no path smoothing (use the node
//!   positions as waypoints).
//! * Nodes at different heights share the xz plane (levels/floors are stacked
//!   by height), so [`NavGraph::nearest_node`] compares 3D distances and the
//!   caller should keep the query point close in height
//!   (`PathLimits::snap_distance`) or use [`NodeFilter::floor`] /
//!   [`NavGraph::nearest_node_filtered`].
//! * The graph is directed: only outgoing links are followed. Some real levels
//!   are not fully connected (isolated islands, one-way links, doors,
//!   teleports); [`NavGraph::strong_component`] exposes that split and
//!   [`NavGraph::can_reach`] / [`NavGraph::can_reach_with_options`] let the
//!   A* reject unreachable pairs in `O(1)`.
//! * The `plane` field of a vertex is a compressed surface normal
//!   ([`decode_plane_normal`]), not a floor id; [`NodeFilter::plane`] matches
//!   the code exactly.
//!
//! [`NavGraph::parse_level_ai`] builds the spatial grid, the steep bitmask and
//! the component indices eagerly (a few ms on the 223k-node `factory` graph);
//! [`NavGraph::parse_level_ai_lazy`] defers them to the first query that needs
//! them (`ensure_grid` / `ensure_components`, or automatically).

mod components;
mod error;
mod filter;
mod graph;
pub mod registry;
mod search;

pub use error::NavError;
pub use filter::{
    decode_plane_normal, plane_slope_deg, LinkInfo, NodeFilter, SteepStats, SteepThreshold,
};
pub use graph::{
    GridInfo, NavGraph, NavGraphStats, NavHeader, NearestStats, NodeCover, NodeDef, NodeId,
    HEADER_SIZE, INVALID_NODE, MAX_LINKS,
};
pub use search::{
    Path, PathLimits, PathOptions, PathResult, SearchContext, DEFAULT_MAX_EXPANSIONS,
    DEFAULT_SNAP_DISTANCE,
};

pub use registry::{
    AreaCostDef, NavFilterDef, NavLinkDef, NavLinkKind, NavRegistries, NavRegistryCounts,
    NavRegistryIssue,
};
