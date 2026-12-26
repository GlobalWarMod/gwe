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
//!   floor id exists in `level.ai`), geometry plane, weak connected component
//!   and steep policy for [`NavGraph::nearest_node_filtered`],
//!   [`NavGraph::nearest_node_in_ring`], [`NavGraph::choose_ring_node`],
//!   [`NavGraph::ring_nodes`] and [`NavGraph::find_path_points_filtered`].
//! * [`NavGraph::find_path_points`] — nearest node snapping plus A*.
//! * [`SearchContext`] — reusable per-node scratch (one per thread); the
//!   context-less entry points use a thread-local one.
//! * [`NavGraph::find_paths_batch`] / [`NavGraph::find_paths_nodes_batch`] —
//!   rayon-parallel batches with a deterministic result order (plus the
//!   `*_with_options` variants).
//! * [`NavGraph::weak_component`] / [`NavGraph::strong_component`] — connected
//!   components built once (`O(V + E)`); different strong components make an
//!   A* query return [`crate::PathResult::Unreachable`] in `O(1)`.
//!
//! # Format
//!
//! `level.ai` is `hdrNODES8` (`xray-16/src/Common/LevelStructure.hpp`) followed
//! by a flat vertex array; one record per vertex, 21..25 bytes depending on the
//! `xrAI_Versions` value (8..=13, GW ships version 10). A record holds four
//! packed link ids, the cover nibbles, the plane id and the packed xz/y
//! position. The file carries no access masks — X-Ray keeps those at runtime.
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
//!   teleports); [`NavGraph::strong_component`] exposes that split and lets the
//!   A* reject unreachable pairs in `O(1)`.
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
pub use filter::{LinkInfo, NodeFilter, SteepStats, SteepThreshold};
pub use graph::{
    GridInfo, NavGraph, NavGraphStats, NavHeader, NodeCover, NodeDef, NodeId, HEADER_SIZE,
    INVALID_NODE, MAX_LINKS,
};
pub use search::{
    Path, PathLimits, PathOptions, PathResult, SearchContext, DEFAULT_MAX_EXPANSIONS,
    DEFAULT_SNAP_DISTANCE,
};

pub use registry::{
    AreaCostDef, NavFilterDef, NavLinkDef, NavLinkKind, NavRegistries, NavRegistryCounts,
    NavRegistryIssue,
};
