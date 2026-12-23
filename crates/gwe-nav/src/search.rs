//! A* path search over a [`NavGraph`]: limits, results, reusable per-thread
//! search context and a deterministic parallel batch API (rayon).
//!
//! The search is a textbook A* over the node links of the AI graph: edge cost
//! is the 3D euclidean distance between the two node positions, the heuristic
//! is the 3D euclidean distance to the destination times
//! [`PathLimits::heuristic_weight`] (`1.0` = optimal paths, `> 1.0` = greedier
//! and faster, `<= 1.0` keeps the heuristic admissible). X-Ray's own level A*
//! (`xrAICore/Navigation/a_star.h`) walks the same links but weights the
//! heuristic differently; the node sequences are therefore comparable but not
//! necessarily identical.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::graph::{dist, NavGraph, NodeId, INVALID_NODE};

/// Default expansion budget of one path query.
pub const DEFAULT_MAX_EXPANSIONS: u32 = 100_000;

/// Default snapping radius of [`NavGraph::find_path_points`], metres. Matches
/// the 9x9 cell neighbourhood (`guess_vertex_id`) of the X-Ray graph.
pub const DEFAULT_SNAP_DISTANCE: f32 = 3.0;

/// Limits and tuning of a single A* query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathLimits {
    /// Maximum number of settled nodes before the search gives up
    /// (`0` = unlimited). The default is [`DEFAULT_MAX_EXPANSIONS`].
    pub max_expansions: u32,
    /// Maximum number of nodes in the resulting path (`0` = unlimited). Nodes
    /// that would make the path deeper are not enqueued.
    pub max_path_nodes: u32,
    /// Multiplier of the euclidean heuristic: `1.0` = optimal A*, larger values
    /// trade path quality for speed.
    pub heuristic_weight: f32,
    /// Snap radius in metres used by the point-based entry points
    /// ([`NavGraph::find_path_points`], [`NavGraph::find_paths_batch`]);
    /// `<= 0` or non-finite means "unlimited".
    pub snap_distance: f32,
}

impl Default for PathLimits {
    fn default() -> Self {
        PathLimits {
            max_expansions: DEFAULT_MAX_EXPANSIONS,
            max_path_nodes: 0,
            heuristic_weight: 1.0,
            snap_distance: DEFAULT_SNAP_DISTANCE,
        }
    }
}

impl PathLimits {
    /// Default limits ([`PathLimits::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`PathLimits::max_expansions`].
    pub fn max_expansions(mut self, value: u32) -> Self {
        self.max_expansions = value;
        self
    }

    /// Sets [`PathLimits::max_path_nodes`].
    pub fn max_path_nodes(mut self, value: u32) -> Self {
        self.max_path_nodes = value;
        self
    }

    /// Sets [`PathLimits::heuristic_weight`].
    pub fn heuristic_weight(mut self, value: f32) -> Self {
        self.heuristic_weight = value;
        self
    }

    /// Sets [`PathLimits::snap_distance`].
    pub fn snap_distance(mut self, value: f32) -> Self {
        self.snap_distance = value;
        self
    }
}

/// A found path: the node sequence plus its metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    /// Node ids from the start node to the destination node (inclusive).
    pub nodes: Vec<NodeId>,
    /// Geometric length of the path in metres (sum of 3D node-to-node distances).
    pub length: f32,
    /// A* cost of the path: the `g` value of the destination in the search
    /// tree (same definition as [`Path::length`] with the current edge cost).
    pub cost: f32,
    /// Number of nodes settled by the search (informational).
    pub expansions: u32,
}

impl Path {
    /// World positions of the path nodes.
    pub fn points(&self, graph: &NavGraph) -> Vec<[f32; 3]> {
        self.nodes.iter().map(|&id| graph.node_position(id)).collect()
    }
}

/// Outcome of a single path query.
#[derive(Debug, Clone, PartialEq)]
pub enum PathResult {
    /// A path was found.
    Found(Path),
    /// Both nodes exist, but no path connects them (the search space was
    /// exhausted, or the start/goal is blocked by the access mask).
    Unreachable,
    /// The expansion (or path length) budget ran out before the destination was
    /// reached. `best_node` is the discovered node closest to the goal and
    /// `best_dist` its distance to the goal in metres.
    LimitReached {
        expansions: u32,
        best_node: NodeId,
        best_dist: f32,
    },
    /// `from` or `to` is not a valid node id.
    InvalidNode(NodeId),
}

impl PathResult {
    /// The path, if the query succeeded.
    pub fn path(self) -> Option<Path> {
        match self {
            PathResult::Found(path) => Some(path),
            _ => None,
        }
    }

    /// Borrowing version of [`PathResult::path`].
    pub fn path_ref(&self) -> Option<&Path> {
        match self {
            PathResult::Found(path) => Some(path),
            _ => None,
        }
    }

    /// `true` for [`PathResult::Found`].
    pub fn is_found(&self) -> bool {
        matches!(self, PathResult::Found(_))
    }
}

/// Reusable scratch buffers of one A* search (one per thread in the batch API).
///
/// The per-node state is stamped with a search generation instead of being
/// cleared, so a query costs `O(visited nodes)` and no `O(N)` reset. For the
/// 223k-node `factory` graph one context holds `20 * node_count` bytes (~4.5 MB),
/// so keep one context per worker thread rather than per query.
#[derive(Debug)]
pub struct SearchContext {
    states: Vec<NodeState>,
    open: BinaryHeap<OpenEntry>,
    generation: u32,
}

#[derive(Debug, Clone, Copy)]
struct NodeState {
    /// `g` value of the A* search that visited the node.
    g: f32,
    /// Heuristic value for the current search generation (the target is fixed
    /// for one search, so it is computed once per node and reused on re-relax).
    h: f32,
    parent: NodeId,
    depth: u32,
    /// Search generation, [`CLOSED_BIT`] marks a settled node.
    stamp: u32,
}

const CLOSED_BIT: u32 = 1 << 31;
const GEN_MASK: u32 = !CLOSED_BIT;

#[derive(Debug, Clone, Copy)]
struct OpenEntry {
    f: f32,
    id: NodeId,
}

impl PartialEq for OpenEntry {
    fn eq(&self, other: &Self) -> bool {
        self.f == other.f && self.id == other.id
    }
}

impl Eq for OpenEntry {}

impl PartialOrd for OpenEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OpenEntry {
    /// `BinaryHeap` is a max-heap: invert the order so the entry with the
    /// smallest `f` (then the smallest node id) is popped first.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl Default for SearchContext {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchContext {
    /// Creates an empty context; it grows to the graph size on the first query.
    pub fn new() -> Self {
        SearchContext {
            states: Vec::new(),
            open: BinaryHeap::new(),
            generation: 0,
        }
    }

    /// Creates a context pre-sized for a graph with `node_count` nodes (avoids
    /// the first-query allocation).
    pub fn with_node_count(node_count: usize) -> Self {
        let mut ctx = Self::new();
        ctx.prepare(node_count);
        ctx
    }

    /// Bytes held by the context buffers (memory diagnostics).
    pub fn memory_bytes(&self) -> usize {
        self.states.capacity() * std::mem::size_of::<NodeState>()
            + self.open.capacity() * std::mem::size_of::<OpenEntry>()
    }

    fn prepare(&mut self, node_count: usize) {
        if self.states.len() != node_count {
            self.states.clear();
            self.states.resize(
                node_count,
                NodeState {
                    g: 0.0,
                    h: 0.0,
                    parent: INVALID_NODE,
                    depth: 0,
                    stamp: 0,
                },
            );
        }
        self.open.clear();
    }

    fn next_generation(&mut self) -> u32 {
        if self.generation >= GEN_MASK {
            for state in &mut self.states {
                state.stamp = 0;
            }
            self.generation = 1;
        } else {
            self.generation += 1;
        }
        self.generation
    }
}

thread_local! {
    /// Shared per-thread context used by the context-less entry points.
    static THREAD_CONTEXT: RefCell<SearchContext> = RefCell::new(SearchContext::new());
}

/// Runs `f` with the calling thread's reusable context.
fn with_thread_context<R>(f: impl FnOnce(&mut SearchContext) -> R) -> R {
    THREAD_CONTEXT.with(|cell| match cell.try_borrow_mut() {
        Ok(mut ctx) => f(&mut ctx),
        // Re-entrant call from inside a callback: fall back to a local context.
        Err(_) => f(&mut SearchContext::new()),
    })
}

impl NavGraph {
    /// A* path between two node ids.
    ///
    /// Uses the calling thread's reusable [`SearchContext`]; see
    /// [`NavGraph::find_path_in`] for an explicit context and
    /// [`NavGraph::find_path_masked`] for X-Ray style access masks.
    pub fn find_path(&self, from: NodeId, to: NodeId, limits: PathLimits) -> PathResult {
        with_thread_context(|ctx| self.find_path_in(ctx, from, to, limits))
    }

    /// A* path between two node ids with an explicit [`SearchContext`].
    pub fn find_path_in(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
    ) -> PathResult {
        self.search(ctx, from, to, limits, None)
    }

    /// A* path between two node ids with an access mask.
    ///
    /// `blocked` is indexed by node id (`true` = the node is not traversable),
    /// the in-memory equivalent of X-Ray's `CLevelGraph::m_access_mask`; short
    /// slices are treated as "not blocked". `level.ai` itself stores no masks.
    pub fn find_path_masked(
        &self,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: &[bool],
    ) -> PathResult {
        with_thread_context(|ctx| self.search(ctx, from, to, limits, Some(blocked)))
    }

    /// A* path between two node ids with an explicit context and access mask.
    pub fn search(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: Option<&[bool]>,
    ) -> PathResult {
        let n = self.node_count();
        if from as usize >= n {
            return PathResult::InvalidNode(from);
        }
        if to as usize >= n {
            return PathResult::InvalidNode(to);
        }
        let is_blocked = |id: NodeId| -> bool {
            match blocked {
                Some(mask) => mask.get(id as usize).copied().unwrap_or(false),
                None => false,
            }
        };
        if is_blocked(from) || is_blocked(to) {
            return PathResult::Unreachable;
        }
        if from == to {
            return PathResult::Found(Path {
                nodes: vec![from],
                length: 0.0,
                cost: 0.0,
                expansions: 0,
            });
        }

        let weight = if limits.heuristic_weight.is_finite() && limits.heuristic_weight > 0.0 {
            limits.heuristic_weight
        } else {
            1.0
        };
        let max_expansions = limits.max_expansions;
        let max_depth = limits.max_path_nodes;

        ctx.prepare(n as usize);
        let gen = ctx.next_generation();

        let target = self.node_position(to);
        let start_pos = self.node_position(from);
        let start_h = dist(start_pos, target);
        {
            let state = &mut ctx.states[from as usize];
            state.g = 0.0;
            state.h = start_h;
            state.parent = INVALID_NODE;
            state.depth = 0;
            state.stamp = gen;
        }
        ctx.open.push(OpenEntry {
            f: start_h * weight,
            id: from,
        });

        let mut expansions = 0u32;
        // Closest-to-goal node discovered so far (its heuristic is kept in the state).
        let mut best_node = from;
        let mut best_dist = start_h;
        // Set when the path length cap pruned some nodes: an empty open set then
        // means "budget ran out", not "no path exists".
        let mut depth_pruned = false;

        while let Some(entry) = ctx.open.pop() {
            let id = entry.id;
            let state = ctx.states[id as usize];
            // Only the current generation is relevant; settled nodes are final.
            if (state.stamp & GEN_MASK) != gen || (state.stamp & CLOSED_BIT) != 0 {
                continue;
            }
            if id == to {
                return PathResult::Found(build_path(self, ctx, from, to, gen, expansions));
            }
            if max_expansions != 0 && expansions >= max_expansions {
                return PathResult::LimitReached {
                    expansions,
                    best_node,
                    best_dist,
                };
            }
            ctx.states[id as usize].stamp = gen | CLOSED_BIT;
            expansions += 1;

            let pos = self.node_position(id);
            let depth = state.depth;
            if max_depth != 0 && depth + 1 >= max_depth {
                // No child of this node fits into the path length budget.
                depth_pruned = true;
                continue;
            }
            let g = state.g;
            let next_depth = depth + 1;
            for &next in self.links_slice(id) {
                if is_blocked(next) {
                    continue;
                }
                let next_state = ctx.states[next as usize];
                let next_gen = next_state.stamp & GEN_MASK;
                if next_gen == gen && (next_state.stamp & CLOSED_BIT) != 0 {
                    continue;
                }
                let next_pos = self.node_position(next);
                let cost = g + dist(pos, next_pos);
                if next_gen == gen && cost >= next_state.g {
                    continue;
                }
                // Same target for the whole search: the heuristic of a node is
                // computed once and reused when the node is relaxed again.
                let h = if next_gen == gen {
                    next_state.h
                } else {
                    dist(next_pos, target)
                };
                if h < best_dist {
                    best_dist = h;
                    best_node = next;
                }
                let state = &mut ctx.states[next as usize];
                state.g = cost;
                state.h = h;
                state.parent = id;
                state.depth = next_depth;
                state.stamp = gen;
                ctx.open.push(OpenEntry {
                    f: cost + h * weight,
                    id: next,
                });
            }
        }
        if depth_pruned {
            return PathResult::LimitReached {
                expansions,
                best_node,
                best_dist,
            };
        }
        PathResult::Unreachable
    }

    /// Nearest nodes + A* for two world points.
    ///
    /// Both points are snapped with [`NavGraph::nearest_node`] using
    /// [`PathLimits::snap_distance`]; `None` when a point has no node in that
    /// radius or when the snapped nodes are not connected.
    pub fn find_path_points(&self, from: [f32; 3], to: [f32; 3], limits: PathLimits) -> Option<Path> {
        let start = self.nearest_node(from, limits.snap_distance)?;
        let goal = self.nearest_node(to, limits.snap_distance)?;
        self.find_path(start, goal, limits).path()
    }

    /// [`NavGraph::find_path_points`] with an explicit [`SearchContext`].
    pub fn find_path_points_in(
        &self,
        ctx: &mut SearchContext,
        from: [f32; 3],
        to: [f32; 3],
        limits: PathLimits,
    ) -> Option<Path> {
        let start = self.nearest_node(from, limits.snap_distance)?;
        let goal = self.nearest_node(to, limits.snap_distance)?;
        self.find_path_in(ctx, start, goal, limits).path()
    }

    /// Deterministic parallel batch of point-to-point queries (rayon).
    ///
    /// The result has the same length and order as `queries`; every query is
    /// solved independently with the worker thread's own [`SearchContext`], so
    /// the output is identical for any number of threads. Each worker thread
    /// keeps one context (`~20 * node_count` bytes, ~4.5 MB for `factory`), and
    /// the contexts stay allocated for the lifetime of the thread.
    pub fn find_paths_batch(
        &self,
        queries: &[([f32; 3], [f32; 3])],
        limits: PathLimits,
    ) -> Vec<Option<Path>> {
        use rayon::prelude::*;
        queries
            .par_iter()
            .map(|&(from, to)| self.find_path_points(from, to, limits))
            .collect()
    }

    /// Deterministic parallel batch of node-to-node queries (rayon).
    ///
    /// Same determinism guarantee as [`NavGraph::find_paths_batch`].
    pub fn find_paths_nodes_batch(
        &self,
        queries: &[(NodeId, NodeId)],
        limits: PathLimits,
    ) -> Vec<PathResult> {
        use rayon::prelude::*;
        queries
            .par_iter()
            .map(|&(from, to)| self.find_path(from, to, limits))
            .collect()
    }
}

/// Rebuilds the node sequence of a finished search and its metrics.
fn build_path(
    graph: &NavGraph,
    ctx: &SearchContext,
    from: NodeId,
    to: NodeId,
    gen: u32,
    expansions: u32,
) -> Path {
    let cost = ctx.states[to as usize].g;
    let mut nodes = Vec::new();
    let mut current = to;
    loop {
        nodes.push(current);
        if current == from {
            break;
        }
        let state = ctx.states[current as usize];
        debug_assert_eq!(state.stamp & GEN_MASK, gen);
        if state.parent == INVALID_NODE {
            break;
        }
        current = state.parent;
    }
    nodes.reverse();
    let mut length = 0.0f32;
    for pair in nodes.windows(2) {
        length += dist(graph.node_position(pair[0]), graph.node_position(pair[1]));
    }
    Path {
        nodes,
        length,
        cost,
        expansions,
    }
}
