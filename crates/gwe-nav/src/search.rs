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
use std::collections::{BinaryHeap, HashMap};

use crate::components::{mask_fingerprint, ProfileKey, SteepFilter, MASK_REACH_BUDGET};
use crate::filter::{NodeFilter, PreparedSteep, SteepThreshold};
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

/// Link policy of an A* query ([`NavGraph::find_path_with_options`] and the
/// `*_with_options` entry points).
///
/// [`PathOptions::default`] is neutral (`allow_steep = true`,
/// `steep_penalty = 1.0`): the search behaves exactly like the context-less
/// [`NavGraph::find_path`] and never evaluates steep geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathOptions {
    /// When `false`, steep links are not traversed at all (the path uses only
    /// non-steep links, or the destination becomes unreachable).
    pub allow_steep: bool,
    /// Cost multiplier of a steep link when `allow_steep` is `true`
    /// (`1.0` = no change, `4.0` = a steep link costs four times its length).
    /// Values below `1.0` or non-finite are clamped to `1.0`.
    pub steep_penalty: f32,
    /// Threshold that classifies a link as steep. [`SteepThreshold::DEFAULT`]
    /// uses the bitmask precomputed at parse time; any other threshold is
    /// evaluated from the link geometry on the fly.
    pub steep: SteepThreshold,
}

impl Default for PathOptions {
    fn default() -> Self {
        PathOptions {
            allow_steep: true,
            steep_penalty: 1.0,
            steep: SteepThreshold::DEFAULT,
        }
    }
}

impl PathOptions {
    /// Neutral options ([`PathOptions::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`PathOptions::allow_steep`].
    pub fn allow_steep(mut self, allow: bool) -> Self {
        self.allow_steep = allow;
        self
    }

    /// Sets [`PathOptions::steep_penalty`].
    pub fn steep_penalty(mut self, penalty: f32) -> Self {
        self.steep_penalty = penalty;
        self
    }

    /// Sets [`PathOptions::steep`].
    pub fn steep_threshold(mut self, threshold: SteepThreshold) -> Self {
        self.steep = threshold;
        self
    }

    /// Convenience: forbid steep links (`allow_steep = false`).
    pub fn forbid_steep(mut self) -> Self {
        self.allow_steep = false;
        self
    }

    /// Effective penalty clamped to `[1.0, ..)`; non-finite means `1.0`.
    #[inline]
    fn effective_penalty(&self) -> f32 {
        if self.steep_penalty.is_finite() && self.steep_penalty > 1.0 {
            self.steep_penalty
        } else {
            1.0
        }
    }

    /// `true` when the options cannot change the search result: every link is
    /// allowed and no link is penalised (the hot path skips steep checks).
    #[inline]
    fn is_neutral(&self) -> bool {
        self.allow_steep && self.effective_penalty() == 1.0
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
        self.nodes
            .iter()
            .map(|&id| graph.node_position(id))
            .collect()
    }

    /// Number of steep links on the path under `threshold`.
    ///
    /// With [`SteepThreshold::DEFAULT`] this uses the precomputed per-link
    /// flag; any other threshold is evaluated from the node positions.
    pub fn steep_link_count(&self, graph: &NavGraph, threshold: &SteepThreshold) -> usize {
        let default_threshold = *threshold == SteepThreshold::DEFAULT;
        self.nodes
            .windows(2)
            .filter(|w| {
                if default_threshold {
                    graph.is_link_steep(w[0], w[1])
                } else {
                    graph.is_link_steep_with(w[0], w[1], threshold)
                }
            })
            .count()
    }

    /// Whether any step of the path is a steep link under `threshold`.
    pub fn has_steep_link(&self, graph: &NavGraph, threshold: &SteepThreshold) -> bool {
        self.steep_link_count(graph, threshold) > 0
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
    /// Reused scratch of length-limited searches (`max_path_nodes != 0`): the
    /// search state is `(node, depth)`, so a cheap deep label can never shadow
    /// a shallower admissible path (plan 58, G4).
    depth: DepthScratch,
    /// Stack of the bounded masked-reachability search (plan 58, G2); grows to
    /// at most [`MASK_REACH_BUDGET`] entries once and is reused afterwards.
    mask_stack: Vec<NodeId>,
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

/// One label of a length-limited A*: the state is `(node, depth)`.
#[derive(Debug, Clone, Copy)]
struct DepthLabel {
    node: NodeId,
    depth: u32,
    g: f32,
    h: f32,
    parent: u32,
    // Next non-dominated label for this node in increasing depth order.
    next: u32,
    // Both expanded and superseded queue entries can be ignored on pop.
    closed: bool,
}

const NO_DEPTH_PARENT: u32 = u32::MAX;

/// Min-heap by (f, node, depth, label). Costs are nonnegative sums of
/// lengths and positive weighted distances. Their bit order matches
/// total_cmp, including overflow to positive infinity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DepthOpenEntry(std::cmp::Reverse<u128>);

impl DepthOpenEntry {
    #[inline]
    fn new(f: f32, node: NodeId, depth: u32, label: u32) -> Self {
        debug_assert!(f >= 0. && f.is_sign_positive());
        let priority = (u128::from(f.to_bits()) << 96)
            | (u128::from(node) << 64)
            | (u128::from(depth) << 32)
            | u128::from(label);
        Self(std::cmp::Reverse(priority))
    }

    #[inline]
    fn index(self) -> usize {
        let Self(std::cmp::Reverse(priority)) = self;
        priority as u32 as usize
    }
}

#[test]
fn depth_queue_preserves_cost_and_all_tie_breaks() {
    let mut keys = [
        (f32::INFINITY, 0, 0, 1),
        (f32::MAX, u32::MAX, 0, 2),
        (1., 0, u32::MAX, 3),
        (1., 0, 0, u32::MAX),
        (1., 0, 0, 4),
        (1., 1, 0, 5),
        (f32::from_bits(1), 0, 0, 6),
        (0., u32::MAX, u32::MAX, 7),
    ];
    let mut open = BinaryHeap::from(keys.map(|(f, n, d, i)| DepthOpenEntry::new(f, n, d, i)));
    keys.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| (a.1, a.2, a.3).cmp(&(b.1, b.2, b.3)))
    });
    for (_, _, _, i) in keys {
        assert_eq!(open.pop().unwrap().index(), i as usize);
    }
}

/// Reusable buffers of a length-limited search, kept in [`SearchContext`].
#[derive(Debug, Default)]
struct DepthScratch {
    labels: Vec<DepthLabel>,
    // Only used for lookup, never iteration. Heap ordering and label
    // allocation follow the link order, independently of the hash seed.
    heads: HashMap<NodeId, u32, foldhash::fast::RandomState>,
    // At most one MiB per worker for common levels. Large graphs retain
    // the sparse lookup, independent of the total level size.
    direct: Vec<u32>,
    open: BinaryHeap<DepthOpenEntry>,
}

impl DepthScratch {
    const DIRECT_LIMIT: usize = 1 << 18;

    fn start_heads(&mut self, n: usize, from: NodeId) {
        if n <= Self::DIRECT_LIMIT {
            // Old entries need no clearing: offer validates the index
            // against the labels allocated by this search.
            if self.direct.len() < n {
                self.direct.reserve_exact(n - self.direct.len());
                self.direct.resize(n, NO_DEPTH_PARENT);
            }
            self.direct[from as usize] = 0;
        } else {
            self.direct.clear();
            self.heads.clear();
            self.heads.insert(from, 0);
        }
    }

    /// At a fixed node every possible continuation has the same edge costs.
    /// A prefix using no more edges at no greater cost can take all the same
    /// continuations. Keep the remaining labels in increasing depth order
    /// (strictly decreasing cost), including already expanded prefixes.
    /// As in the uncapped weighted search, a settled prefix is final for
    /// the work it already covers. A shorter prefix must still be admitted:
    /// the extra remaining edges can be essential to reaching the goal.
    #[inline]
    fn offer(
        &mut self,
        node: NodeId,
        depth: u32,
        g: f32,
        parent: u32,
        weighted: bool,
        heuristic: impl FnOnce() -> f32,
    ) -> Option<(u32, f32)> {
        let head = if self.direct.is_empty() {
            self.heads.entry(node).or_insert(NO_DEPTH_PARENT)
        } else {
            let slot = &mut self.direct[node as usize];
            // Labels are append-only until the next search. An index that
            // already names this node must have been installed on its first
            // visit, even if a stale index happened to have the same value.
            if !self.labels.get(*slot as usize).is_some_and(|label| label.node == node) {
                *slot = NO_DEPTH_PARENT;
            }
            slot
        };
        let mut current = *head;
        let mut prev = NO_DEPTH_PARENT;
        while current != NO_DEPTH_PARENT {
            let other = self.labels[current as usize];
            if other.depth <= depth && (other.g <= g || (weighted && other.closed)) {
                return None;
            }
            if other.depth >= depth {
                break;
            }
            prev = current;
            current = other.next;
        }
        let h = if *head == NO_DEPTH_PARENT {
            heuristic()
        } else {
            self.labels[*head as usize].h
        };
        // Unlink dominated labels but keep their parent chains immutable.
        // Descendants in the heap may still refer to the old path.
        while current != NO_DEPTH_PARENT {
            let other = &mut self.labels[current as usize];
            if other.g < g {
                break;
            }
            other.closed = true;
            current = other.next;
        }
        let index = self.labels.len() as u32;
        self.labels.push(DepthLabel {
            node, depth, g, h, parent, next: current, closed: false,
        });
        if prev == NO_DEPTH_PARENT {
            *head = index;
        } else {
            self.labels[prev as usize].next = index;
        }
        Some((index, h))
    }
}

#[test]
fn depth_heads_ignore_stale_labels_across_graphs_and_search_sizes() {
    let mut dense = DepthScratch::default();
    let mut sparse = DepthScratch::default();
    let large = DepthScratch::DIRECT_LIMIT + 1;
    for (n, start) in [(12, 0), (12, 1), (6, 2), (25, 4), (large, 0), (12, 3)] {
        for (s, size) in [(&mut dense, n), (&mut sparse, DepthScratch::DIRECT_LIMIT + 1)] {
            s.labels.clear();
            s.labels.push(DepthLabel {
                node: start, depth: 0, g: 0., h: 1., parent: NO_DEPTH_PARENT,
                next: NO_DEPTH_PARENT, closed: false,
            });
            s.start_heads(size, start);
        }
        assert_eq!(dense.direct.is_empty(), n > DepthScratch::DIRECT_LIMIT);
        for (step, cost) in [4., 7., 2., 6., 1., 9., 3., 1., 0.5].into_iter().enumerate() {
            let node = (start + step as u32 + 1) % 6;
            for (depth, g) in [(4, cost), (2, cost + 1.), (4, cost), (5, cost * 0.5)] {
                let add = |s: &mut DepthScratch| s.offer(node, depth, g, 0, true, || node as f32);
                assert_eq!(add(&mut dense), add(&mut sparse));
            }
        }
        assert_eq!(dense.labels.len(), sparse.labels.len());
        for (a, b) in dense.labels.iter().zip(&sparse.labels) {
            assert_eq!((a.node, a.next, a.closed, a.h), (b.node, b.next, b.closed, b.h));
        }
    }
}

impl SearchContext {
    /// Creates an empty context; it grows to the graph size on the first query.
    pub fn new() -> Self {
        SearchContext {
            states: Vec::new(),
            open: BinaryHeap::new(),
            generation: 0,
            depth: DepthScratch::default(),
            mask_stack: Vec::new(),
        }
    }

    /// Creates a context pre-sized for a graph with `node_count` nodes (avoids
    /// the first-query allocation).
    pub fn with_node_count(node_count: usize) -> Self {
        let mut ctx = Self::new();
        ctx.prepare(node_count);
        ctx
    }

    /// Capacity of the context buffers, excluding allocator and hash table overhead.
    pub fn memory_bytes(&self) -> usize {
        self.states.capacity() * std::mem::size_of::<NodeState>()
            + self.open.capacity() * std::mem::size_of::<OpenEntry>()
            + self.depth.direct.capacity() * std::mem::size_of::<u32>()
            + self.depth.labels.capacity() * std::mem::size_of::<DepthLabel>()
            + self.depth.heads.capacity() * std::mem::size_of::<(NodeId, u32)>()
            + self.depth.open.capacity() * std::mem::size_of::<DepthOpenEntry>()
            + self.mask_stack.capacity() * std::mem::size_of::<NodeId>()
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

    /// A* path between two node ids with link options ([`PathOptions`]).
    pub fn find_path_with_options(
        &self,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        opts: &PathOptions,
    ) -> PathResult {
        with_thread_context(|ctx| self.search_with_options(ctx, from, to, limits, None, opts))
    }

    /// [`NavGraph::find_path_with_options`] with an explicit [`SearchContext`].
    pub fn find_path_in_with_options(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        opts: &PathOptions,
    ) -> PathResult {
        self.search_with_options(ctx, from, to, limits, None, opts)
    }

    /// [`NavGraph::find_path_with_options`] plus an access mask.
    pub fn find_path_masked_with_options(
        &self,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: &[bool],
        opts: &PathOptions,
    ) -> PathResult {
        with_thread_context(|ctx| {
            self.search_with_options(ctx, from, to, limits, Some(blocked), opts)
        })
    }

    /// A* path between two node ids with an explicit context and access mask
    /// ([`PathOptions::default`]: every link is allowed).
    pub fn search(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: Option<&[bool]>,
    ) -> PathResult {
        self.search_with_options(ctx, from, to, limits, blocked, &PathOptions::default())
    }

    /// A* path between two node ids with explicit context, access mask and
    /// link options ([`PathOptions`]).
    ///
    /// When the condensation DAG of the effective link policy proves that `to`
    /// is unreachable from `from` (no directed path exists at all), the query
    /// is rejected in `O(1)` before any expansion. Distinct strong components
    /// can still be reachable in one direction, so the check is directed
    /// reachability, not component equality. For `allow_steep = false` the
    /// reachability is computed on the graph without the steep links (cached
    /// per policy, plan 58 G2), and for an access mask a bounded search with a
    /// short failure cache proves the impossible pairs (plan 58 G2).
    pub fn search_with_options(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
    ) -> PathResult {
        // The neutral options take a separate monomorphisation in which every
        // steep check is compiled out (`OPTIONS == false`): the default path
        // runs the same code as the pre-options A*, only with the O(1)
        // reachability rejection added.
        if opts.is_neutral() {
            self.search_inner::<false>(ctx, from, to, limits, blocked, opts, |_, _| false)
        } else {
            self.search_inner::<true>(ctx, from, to, limits, blocked, opts, |_, _| false)
        }
    }

    /// Safe negative reachability check of a query with an access mask.
    ///
    /// `Some(false)` proves that no path exists under the effective link policy
    /// of `opts` and the mask, `Some(true)` that a path exists (the A* will
    /// find one), `None` when the check is inconclusive (invalid id, too many
    /// strong components for the precomputed bitsets, or the bounded masked
    /// search ran out of budget) — the A* then runs normally.
    ///
    /// The negative answer of the unmasked policy graph is sound for any mask
    /// (removing nodes cannot create a path). The masked case runs a bounded
    /// search (at most `MASK_REACH_BUDGET` nodes) and caches proven failures in
    /// a short ring keyed by the mask fingerprint, so a changed mask never
    /// reuses an old failure (plan 58, G2).
    pub fn can_reach_masked(
        &self,
        from: NodeId,
        to: NodeId,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
    ) -> Option<bool> {
        with_thread_context(|ctx| self.reach_check(ctx, from, to, blocked, opts))
    }

    /// [`NavGraph::can_reach_masked`] with an explicit [`SearchContext`].
    pub fn can_reach_masked_in(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
    ) -> Option<bool> {
        self.reach_check(ctx, from, to, blocked, opts)
    }

    /// Reachability check shared by the A* entry points and the public
    /// `can_reach_*` queries (plan 58, G2).
    pub(crate) fn reach_check(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
    ) -> Option<bool> {
        let n = self.node_count();
        if from as usize >= n || to as usize >= n {
            return None;
        }
        let key = ProfileKey::from_options(opts);
        let profile = self.can_reach_profile(key, from, to);
        // A negative answer of the unmasked policy graph is sound for any
        // mask: blocking nodes cannot create a path.
        if profile == Some(false) {
            return Some(false);
        }
        let Some(blocked) = blocked else {
            return profile;
        };
        if from == to {
            return Some(true);
        }
        let mask_hash = mask_fingerprint(blocked);
        if self.mask_failure_cached(from, to, mask_hash, key) {
            return Some(false);
        }
        let result = self.bounded_reach(ctx, from, to, blocked, key);
        if result == Some(false) {
            self.mask_failure_store(from, to, mask_hash, key);
        }
        result
    }

    /// Bounded reachability search over the allowed edges of `key` with the
    /// nodes blocked by `blocked` removed.
    ///
    /// `Some(true)` — a path was found, `Some(false)` — the reachable set was
    /// exhausted within the budget (a proof of unreachability), `None` — the
    /// budget ran out and the A* must decide. Uses the context stamps and stack
    /// (no allocation after the first query) and is deterministic (visit order
    /// does not change the answer).
    fn bounded_reach(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        blocked: &[bool],
        key: ProfileKey,
    ) -> Option<bool> {
        let n = self.node_count();
        let is_blocked = |id: NodeId| -> bool { blocked.get(id as usize).copied().unwrap_or(false) };
        if is_blocked(from) || is_blocked(to) {
            return Some(false);
        }
        if from == to {
            return Some(true);
        }
        ctx.prepare(n);
        let gen = ctx.next_generation();
        let filter = key.steep_filter();
        ctx.mask_stack.clear();
        ctx.mask_stack.push(from);
        ctx.states[from as usize].stamp = gen;
        let mut budget = MASK_REACH_BUDGET;
        while let Some(id) = ctx.mask_stack.pop() {
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let node = &self.nodes[id as usize];
            let degree = node.degree as usize;
            let steep_mask = match filter {
                Some(SteepFilter::DefaultMask) => node.steep_mask,
                _ => 0,
            };
            for (slot, &next) in node.links[..degree].iter().enumerate() {
                if is_blocked(next) {
                    continue;
                }
                if let Some(f) = filter {
                    let steep = match f {
                        SteepFilter::DefaultMask => (steep_mask >> slot) & 1 != 0,
                        SteepFilter::Prepared(prepared) => {
                            prepared.is_steep_pos(node.pos, self.nodes[next as usize].pos)
                        }
                    };
                    if steep {
                        continue;
                    }
                }
                if next == to {
                    return Some(true);
                }
                let state = &mut ctx.states[next as usize];
                if (state.stamp & GEN_MASK) == gen {
                    continue;
                }
                state.stamp = gen;
                ctx.mask_stack.push(next);
            }
        }
        Some(false)
    }

    fn search_inner<const OPTIONS: bool>(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
        closed: impl Fn(NodeId, NodeId) -> bool,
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

        // No directed path under the effective link policy (and access mask):
        // reject before the A* instead of exhausting the search space.
        if self.reach_check(ctx, from, to, blocked, opts) == Some(false) {
            return PathResult::Unreachable;
        }
        let weight = if limits.heuristic_weight.is_finite() && limits.heuristic_weight > 0.0 {
            limits.heuristic_weight
        } else {
            1.0
        };
        let max_expansions = limits.max_expansions;
        let max_depth = limits.max_path_nodes;
        if max_depth != 0 {
            // The node key alone would let a cheap deep label shadow a
            // shallower admissible one; search the `(node, depth)` state graph
            // instead (plan 58, G4).
            return self.search_depth_limited::<OPTIONS>(ctx, from, to, limits, blocked, opts, closed);
        }
        let allow_steep = opts.allow_steep;
        let penalty = opts.effective_penalty();
        let steep_prepared = PreparedSteep::new(&opts.steep);
        let steep_default = opts.steep == SteepThreshold::DEFAULT;
        ctx.prepare(n);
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
            let steep_mask = if OPTIONS && steep_default {
                self.node_steep_mask(id)
            } else {
                0
            };
            for (slot, &next) in self.links_slice(id).iter().enumerate() {
                if is_blocked(next) || closed(id, next) {
                    continue;
                }
                let next_state = ctx.states[next as usize];
                let next_gen = next_state.stamp & GEN_MASK;
                if next_gen == gen && (next_state.stamp & CLOSED_BIT) != 0 {
                    continue;
                }
                let next_pos = self.node_position(next);
                let edge = if !OPTIONS {
                    dist(pos, next_pos)
                } else {
                    let dx = next_pos[0] - pos[0];
                    let dy = next_pos[1] - pos[1];
                    let dz = next_pos[2] - pos[2];
                    let steep = if steep_default {
                        (steep_mask >> slot) & 1 != 0
                    } else {
                        steep_prepared.is_steep(dy.abs(), (dx * dx + dz * dz).sqrt())
                    };
                    if steep && !allow_steep {
                        continue;
                    }
                    let length = (dx * dx + dy * dy + dz * dz).sqrt();
                    if steep {
                        length * penalty
                    } else {
                        length
                    }
                };
                let cost = g + edge;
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

    /// A* over the `(node, depth)` state graph for a query with
    /// `PathLimits::max_path_nodes != 0` (plan 58, G4).
    ///
    /// Compare both cost and depth: a cheaper path that already used more
    /// edges cannot prune a shallower one that still fits the path length cap.
    #[allow(clippy::too_many_arguments)]
    fn search_depth_limited<const OPTIONS: bool>(
        &self,
        ctx: &mut SearchContext,
        from: NodeId,
        to: NodeId,
        limits: PathLimits,
        blocked: Option<&[bool]>,
        opts: &PathOptions,
        closed: impl Fn(NodeId, NodeId) -> bool,
    ) -> PathResult {
        let max_depth = limits.max_path_nodes;
        let max_expansions = limits.max_expansions;
        let weight = if limits.heuristic_weight.is_finite() && limits.heuristic_weight > 0.0 {
            limits.heuristic_weight
        } else {
            1.0
        };
        let allow_steep = opts.allow_steep;
        let penalty = opts.effective_penalty();
        let steep_prepared = PreparedSteep::new(&opts.steep);
        let steep_default = opts.steep == SteepThreshold::DEFAULT;
        let is_blocked = |id: NodeId| -> bool {
            match blocked {
                Some(mask) => mask.get(id as usize).copied().unwrap_or(false),
                None => false,
            }
        };
        let target = self.node_position(to);
        let start_h = dist(self.node_position(from), target);

        let scratch = &mut ctx.depth;
        scratch.labels.clear();
        scratch.open.clear();
        scratch.labels.push(DepthLabel {
            node: from,
            depth: 0,
            g: 0.0,
            h: start_h,
            parent: NO_DEPTH_PARENT,
            next: NO_DEPTH_PARENT,
            closed: false,
        });
        scratch.start_heads(self.node_count(), from);
        scratch
            .open
            .push(DepthOpenEntry::new(start_h * weight, from, 0, 0));

        let mut expansions = 0u32;
        let mut best_node = from;
        let mut best_dist = start_h;
        let mut depth_pruned = false;

        loop {
            let Some(entry) = scratch.open.pop() else {
                break;
            };
            let li = entry.index();
            let label = scratch.labels[li];
            if label.closed {
                continue;
            }
            if label.node == to {
                let path = build_depth_path(self, &scratch.labels, li, expansions);
                return PathResult::Found(path);
            }
            if max_expansions != 0 && expansions >= max_expansions {
                return PathResult::LimitReached {
                    expansions,
                    best_node,
                    best_dist,
                };
            }
            scratch.labels[li].closed = true;
            expansions += 1;
            if label.depth + 1 >= max_depth {
                // No child of this label fits into the path length budget.
                depth_pruned = true;
                continue;
            }
            let pos = self.node_position(label.node);
            let next_depth = label.depth + 1;
            let steep_mask = if OPTIONS && steep_default {
                self.node_steep_mask(label.node)
            } else {
                0
            };
            // The parent already reached itself two edges earlier at
            // no greater cost. A replacement label can only dominate it.
            let parent_node = scratch.labels.get(label.parent as usize)
                .map_or(INVALID_NODE, |parent| parent.node);
            for (slot, &next) in self.links_slice(label.node).iter().enumerate() {
                if is_blocked(next) || closed(label.node, next) || next == parent_node {
                    continue;
                }
                let next_pos = self.node_position(next);
                let edge = if !OPTIONS {
                    dist(pos, next_pos)
                } else {
                    let dx = next_pos[0] - pos[0];
                    let dy = next_pos[1] - pos[1];
                    let dz = next_pos[2] - pos[2];
                    let steep = if steep_default {
                        (steep_mask >> slot) & 1 != 0
                    } else {
                        steep_prepared.is_steep(dy.abs(), (dx * dx + dz * dz).sqrt())
                    };
                    if steep && !allow_steep {
                        continue;
                    }
                    let length = (dx * dx + dy * dy + dz * dz).sqrt();
                    if steep {
                        length * penalty
                    } else {
                        length
                    }
                };
                let cost = label.g + edge;
                let Some((index, h)) = scratch.offer(
                    next, next_depth, cost, li as u32, weight > 1.0, || dist(next_pos, target),
                ) else {
                    continue;
                };
                if h < best_dist {
                    best_dist = h;
                    best_node = next;
                }
                scratch.open.push(DepthOpenEntry::new(
                    cost + h * weight,
                    next,
                    next_depth,
                    index,
                ));
            }
        }
        if depth_pruned {
            PathResult::LimitReached {
                expansions,
                best_node,
                best_dist,
            }
        } else {
            PathResult::Unreachable
        }
    }

    /// Nearest nodes + A* for two world points.
    ///
    /// Both points are snapped with [`NavGraph::nearest_node`] using
    /// [`PathLimits::snap_distance`]; `None` when a point has no node in that
    /// radius or when the snapped nodes are not connected.
    pub fn find_path_points(
        &self,
        from: [f32; 3],
        to: [f32; 3],
        limits: PathLimits,
    ) -> Option<Path> {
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
        let _z = gwe_profiler::zone!("nav/batch/points");
        queries
            .par_iter()
            .map_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/nav/points"),
                |_, &(from, to)| self.find_path_points(from, to, limits),
            )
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
        let _z = gwe_profiler::zone!("nav/batch/nodes");
        queries
            .par_iter()
            .map_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/nav/nodes"),
                |_, &(from, to)| self.find_path(from, to, limits),
            )
            .collect()
    }

    /// Deterministic parallel batch of node-to-node queries with link options
    /// ([`PathOptions`]); same determinism and order guarantees as
    /// [`NavGraph::find_paths_nodes_batch`].
    pub fn find_paths_nodes_batch_with_options(
        &self,
        queries: &[(NodeId, NodeId)],
        limits: PathLimits,
        opts: &PathOptions,
    ) -> Vec<PathResult> {
        use rayon::prelude::*;
        let _z = gwe_profiler::zone!("nav/batch/nodes_options");
        queries
            .par_iter()
            .map_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/nav/nodes_options"),
                |_, &(from, to)| {
                    let _z = gwe_profiler::tracy_zone!("worker/nav/query");
                    self.find_path_with_options(from, to, limits, opts)
                },
            )
            .collect()
    }

    /// Parallel A* with an immutable per-batch link exclusion predicate.
    /// Static reachability is only a negative precheck, never proof that a
    /// path survives temporary closures.
    pub fn find_paths_excluding_links(
        &self,
        queries: &[(NodeId, NodeId)],
        limits: PathLimits,
        opts: &PathOptions,
        closed: impl Fn(NodeId, NodeId) -> bool + Sync,
    ) -> Vec<PathResult> {
        use rayon::prelude::*;
        queries.par_iter().map(|&(from, to)| {
            with_thread_context(|ctx| {
                self.search_inner::<true>(ctx, from, to, limits, None, opts, &closed)
            })
        }).collect()
    }

    /// Deterministic parallel batch of point-to-point queries with a node
    /// filter (snapping both ends) and link options; one call per query is
    /// [`NavGraph::find_path_points_filtered`].
    pub fn find_paths_batch_with_options(
        &self,
        queries: &[([f32; 3], [f32; 3])],
        limits: PathLimits,
        filter: &NodeFilter,
        opts: &PathOptions,
    ) -> Vec<Option<Path>> {
        use rayon::prelude::*;
        let _z = gwe_profiler::zone!("nav/batch/points_filtered");
        queries
            .par_iter()
            .map_init(
                || gwe_profiler::tracy_zone!(rayon, "worker/nav/points_filtered"),
                |_, &(from, to)| self.find_path_points_filtered(from, to, limits, filter, opts),
            )
            .collect()
    }

    /// Point-to-point path with a node filter and link options.
    ///
    /// Both ends are snapped with [`NavGraph::nearest_node_filtered`] inside
    /// [`PathLimits::snap_distance`]; `filter` applies to both ends (e.g. a
    /// floor band keeps the destination on the same storey), `opts` governs
    /// steep links. `None` when an end has no accepted node in the snap radius
    /// or the snapped nodes are not connected.
    pub fn find_path_points_filtered(
        &self,
        from: [f32; 3],
        to: [f32; 3],
        limits: PathLimits,
        filter: &NodeFilter,
        opts: &PathOptions,
    ) -> Option<Path> {
        let start = self.nearest_node_filtered(from, limits.snap_distance, filter)?;
        let goal = self.nearest_node_filtered(to, limits.snap_distance, filter)?;
        self.find_path_with_options(start, goal, limits, opts)
            .path()
    }
}

/// Rebuilds the node sequence of a finished length-limited search.
fn build_depth_path(
    graph: &NavGraph,
    labels: &[DepthLabel],
    target_label: usize,
    expansions: u32,
) -> Path {
    let cost = labels[target_label].g;
    let mut nodes = Vec::new();
    let mut idx = target_label;
    loop {
        let label = labels[idx];
        nodes.push(label.node);
        if label.parent == NO_DEPTH_PARENT {
            break;
        }
        idx = label.parent as usize;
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
    // `depth` is the number of edges from the start, so the path has exactly
    // `depth + 1` nodes: one allocation, no Vec regrowth while backtracking.
    let capacity = ctx.states[to as usize].depth as usize + 1;
    let mut nodes = Vec::with_capacity(capacity);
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
