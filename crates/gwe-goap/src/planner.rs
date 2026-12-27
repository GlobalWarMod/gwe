//! Forward A* planner with resumable (time-sliced) searches and batch planning.
//!
//! # Algorithm
//!
//! The planner searches forward from the agent's [`WorldState`] towards a goal
//! condition over the implicit state graph: nodes are world states, edges are
//! applicable actions weighted by their (static or dynamic) cost.
//!
//! The heuristic is the number of unsatisfied conditions of the goal
//! (`Condition::unsatisfied_count`). For unit-cost actions that each satisfy at
//! most one goal condition it is admissible, so A* returns a minimum-cost plan.
//! With arbitrary costs/effects it is a fast satisficing heuristic: plans are
//! always valid when `Solved`, but not necessarily cost-optimal. Setting
//! [`PlanLimits::heuristic_weight`] to `0.0` degenerates the search to uniform
//! cost (Dijkstra), which is optimal for any non-negative costs.
//!
//! # Determinism and allocation
//!
//! Ties in the open list are broken by insertion sequence; actions are scanned
//! in registration order. A [`Planner`] keeps its arena, open heap and visited
//! map allocated between searches, so steady-state planning does not allocate
//! per node (only the returned plan `Vec`).
//!
//! # Time slicing
//!
//! [`Planner::plan_step`] expands at most `budget_nodes` nodes per call and
//! returns [`PlanStep::Partial`] while work remains; the next call continues
//! the same search until `Solved` / `Failed`. Partial state lives inside the
//! planner (per agent), so a tick can spend a small, bounded planning budget.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::time::Instant;

use crate::domain::{ActionId, Context, Domain, GoalId};
use crate::state::{Condition, FxBuildHasher, WorldState};

/// Default expansion cap for a single plan query.
pub const DEFAULT_MAX_EXPANSIONS: u32 = 4096;
/// Default depth cap for a single plan query.
pub const DEFAULT_MAX_DEPTH: u16 = 64;

/// Limits and tuning for a plan query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanLimits {
    /// Maximum number of node expansions before giving up (`ExpansionLimit`).
    pub max_expansions: u32,
    /// Maximum plan depth (actions in a plan); nodes at this depth are not expanded.
    pub max_depth: u16,
    /// Heuristic weight: `1.0` standard A*, `0.0` uniform cost (Dijkstra),
    /// `> 1.0` greedier search.
    pub heuristic_weight: f32,
    /// Cost comparison epsilon; paths whose cost is within `eps` are treated as equal.
    pub cost_eps: f32,
}

impl Default for PlanLimits {
    fn default() -> Self {
        Self {
            max_expansions: DEFAULT_MAX_EXPANSIONS,
            max_depth: DEFAULT_MAX_DEPTH,
            heuristic_weight: 1.0,
            cost_eps: 1e-6,
        }
    }
}

impl PlanLimits {
    /// Creates the default limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the expansion cap.
    pub fn max_expansions(mut self, max_expansions: u32) -> Self {
        self.max_expansions = max_expansions;
        self
    }

    /// Sets the depth cap.
    pub fn max_depth(mut self, max_depth: u16) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Sets the heuristic weight.
    pub fn heuristic_weight(mut self, heuristic_weight: f32) -> Self {
        self.heuristic_weight = heuristic_weight;
        self
    }
}

/// Terminal and intermediate results of [`Planner::plan_step`].
#[derive(Clone, Debug, PartialEq)]
pub enum PlanStep {
    /// A plan from the start state to the goal (`[ActionId]` in execution order).
    Solved(Vec<ActionId>),
    /// Search is not finished; call `plan_step` again to continue.
    Partial(PlanProgress),
    /// No plan can be produced within the limits.
    Failed(PlanFailure),
}

/// Progress of an unfinished time-sliced search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanProgress {
    /// Nodes expanded so far.
    pub expansions: u32,
    /// Successor nodes generated so far.
    pub generated: u32,
    /// Current open list size.
    pub open_nodes: usize,
}

/// Why a plan query failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanFailure {
    /// The requested goal id does not exist in the domain.
    UnknownGoal,
    /// The open list was exhausted; the goal is unreachable from the start state.
    Unreachable,
    /// The expansion limit was reached before a plan was found.
    ExpansionLimit,
    /// Every frontier node hit the depth limit before reaching the goal.
    DepthLimit,
}

/// Final result of a complete planning call.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanResult {
    /// A plan was found.
    Solved(Vec<ActionId>),
    /// Planning failed for the given reason.
    Failed(PlanFailure),
}

impl PlanResult {
    /// Returns the plan slice if solved, `None` otherwise.
    pub fn plan(&self) -> Option<&[ActionId]> {
        match self {
            PlanResult::Solved(plan) => Some(plan),
            PlanResult::Failed(_) => None,
        }
    }

    /// Returns whether a plan was found.
    pub fn is_solved(&self) -> bool {
        matches!(self, PlanResult::Solved(_))
    }
}

#[derive(Clone, Copy, Debug)]
struct Node {
    state: WorldState,
    parent: u32,
    action: ActionId,
    g: f32,
    depth: u16,
}

const NO_PARENT: u32 = u32::MAX;

/// Open-list entry; ordered as a min-heap by `(f, seq)`.
#[derive(Clone, Copy, Debug)]
struct OpenEntry {
    f: f32,
    seq: u64,
    node: u32,
}

impl PartialEq for OpenEntry {
    fn eq(&self, other: &Self) -> bool {
        self.f.total_cmp(&other.f) == Ordering::Equal && self.seq == other.seq
    }
}

impl Eq for OpenEntry {}

impl Ord for OpenEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for OpenEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Admissible heuristic: number of unsatisfied goal conditions on `ws`.
#[inline]
pub fn heuristic(goal_condition: &Condition, ws: &WorldState) -> f32 {
    goal_condition.unsatisfied_count(ws) as f32
}

/// Stateful, resumable A* planner. One instance per agent (or per rayon job).
///
/// The planner reuses its arena, open heap and visited maps across searches.
pub struct Planner {
    arena: Vec<Node>,
    open: BinaryHeap<OpenEntry>,
    best_g: HashMap<WorldState, f32, FxBuildHasher>,
    /// Non-dominated `(depth, g)` frontiers used only when a non-default
    /// `max_depth` is active (plan 58, Q4): a cheaper deeper label must not
    /// shadow a shallower admissible one, while deeper-and-more-expensive
    /// labels are still pruned. The default search keeps `best_g` untouched.
    best_depth: HashMap<WorldState, Vec<(u16, f32)>, FxBuildHasher>,
    active_goal: Option<GoalId>,
    active_start: WorldState,
    active_ctx: Context,
    active_limits: PlanLimits,
    expansions: u32,
    generated: u32,
    seq: u64,
    depth_truncated: bool,
    finished: bool,
}

impl Default for Planner {
    fn default() -> Self {
        Self::new()
    }
}

impl Planner {
    /// Creates an idle planner.
    pub fn new() -> Self {
        Self {
            arena: Vec::new(),
            open: BinaryHeap::new(),
            best_g: HashMap::with_hasher(FxBuildHasher::default()),
            best_depth: HashMap::with_hasher(FxBuildHasher::default()),
            active_goal: None,
            active_start: WorldState::new(),
            active_ctx: Context::default(),
            active_limits: PlanLimits::default(),
            expansions: 0,
            generated: 0,
            seq: 0,
            depth_truncated: false,
            finished: true,
        }
    }

    /// Returns whether a search is in progress (has returned `Partial` and not
    /// yet reached a terminal state).
    #[inline]
    pub fn is_active(&self) -> bool {
        !self.finished && self.active_goal.is_some()
    }

    /// Expansions performed by the current/last search.
    #[inline]
    pub fn expansions(&self) -> u32 {
        self.expansions
    }

    /// Nodes generated by the current/last search.
    #[inline]
    pub fn generated(&self) -> u32 {
        self.generated
    }

    /// Clears the in-progress search but keeps buffer capacity.
    pub fn reset(&mut self) {
        self.arena.clear();
        self.open.clear();
        self.best_g.clear();
        self.best_depth.clear();
        self.active_goal = None;
        self.expansions = 0;
        self.generated = 0;
        self.depth_truncated = false;
        self.finished = true;
    }

    /// Initializes a fresh search; returns `Some(Solved)` when the start state
    /// already satisfies the goal.
    fn begin(
        &mut self,
        domain: &Domain,
        start: &WorldState,
        ctx: &Context,
        goal: GoalId,
        limits: &PlanLimits,
    ) -> Option<PlanStep> {
        self.arena.clear();
        self.open.clear();
        self.best_g.clear();
        self.best_depth.clear();
        self.active_goal = Some(goal);
        self.active_start = *start;
        self.active_ctx = *ctx;
        self.active_limits = *limits;
        self.expansions = 0;
        self.generated = 0;
        self.seq = 1;
        self.depth_truncated = false;
        self.finished = false;

        let condition = &domain
            .goal(goal)
            .expect("goal id validated by caller")
            .condition;
        if condition.is_satisfied(start) {
            self.finished = true;
            return Some(PlanStep::Solved(Vec::new()));
        }
        let h = heuristic(condition, start) * limits.heuristic_weight;
        self.arena.push(Node {
            state: *start,
            parent: NO_PARENT,
            action: 0,
            g: 0.0,
            depth: 0,
        });
        if limits.max_depth != DEFAULT_MAX_DEPTH {
            self.best_depth.entry(*start).or_default().push((0, 0.0));
        } else {
            self.best_g.insert(*start, 0.0);
        }
        self.open.push(OpenEntry {
            f: h,
            seq: 0,
            node: 0,
        });
        None
    }

    /// Runs up to `budget_nodes` node expansions of the search for `goal`.
    ///
    /// The first call (or a call after a terminal result, or with a different
    /// goal / start / context / limits) starts a new search. While the result
    /// is [`PlanStep::Partial`], subsequent calls with the same query continue
    /// where the previous call stopped. A budget of `0` performs no work.
    pub fn plan_step(
        &mut self,
        domain: &Domain,
        start: &WorldState,
        ctx: &Context,
        goal: GoalId,
        limits: &PlanLimits,
        budget_nodes: u32,
    ) -> PlanStep {
        let _z = gwe_profiler::zone!("goap/plan_step");
        if domain.goal(goal).is_none() {
            self.finished = true;
            self.active_goal = None;
            return PlanStep::Failed(PlanFailure::UnknownGoal);
        }

        let need_restart = self.finished
            || self.active_goal != Some(goal)
            || self.active_start != *start
            || self.active_ctx != *ctx
            || self.active_limits != *limits;
        if need_restart {
            if let Some(step) = self.begin(domain, start, ctx, goal, limits) {
                return step;
            }
        }

        let goal_condition = domain.goal(goal).expect("validated above").condition;
        let eps = self.active_limits.cost_eps;
        let max_expansions = self.active_limits.max_expansions;
        let max_depth = self.active_limits.max_depth;
        let weight = self.active_limits.heuristic_weight;
        let actions = domain.actions();

        let mut used = 0u32;
        while used < budget_nodes {
            if self.open.is_empty() {
                self.finished = true;
                let reason = if self.depth_truncated {
                    PlanFailure::DepthLimit
                } else {
                    PlanFailure::Unreachable
                };
                return PlanStep::Failed(reason);
            }
            if self.expansions >= max_expansions {
                self.finished = true;
                return PlanStep::Failed(PlanFailure::ExpansionLimit);
            }

            let entry = self.open.pop().expect("open is non-empty");
            let node = self.arena[entry.node as usize];

            // Skip stale entries: a strictly cheaper path to this state exists.
            if max_depth != DEFAULT_MAX_DEPTH {
                let current = self.best_depth.get(&node.state).is_some_and(|front| {
                    front
                        .iter()
                        .any(|&(depth, g)| depth == node.depth && g == node.g)
                });
                if !current {
                    continue;
                }
            } else if let Some(&best) = self.best_g.get(&node.state) {
                if node.g > best + eps {
                    continue;
                }
            }

            used += 1;
            self.expansions += 1;

            if goal_condition.is_satisfied(&node.state) {
                let plan = self.reconstruct(entry.node);
                self.finished = true;
                return PlanStep::Solved(plan);
            }

            if node.depth >= max_depth {
                self.depth_truncated = true;
                continue;
            }

            for action in actions {
                if !action.precondition.is_satisfied(&node.state) {
                    continue;
                }
                let cost = action.eval_cost(&node.state, &self.active_ctx);
                let g = node.g + cost;
                let state = action.effect.apply_copy(&node.state);
                let next_depth = node.depth + 1;
                if max_depth != DEFAULT_MAX_DEPTH {
                    // Keep a Pareto frontier of `(depth, g)` per state: skip a
                    // label dominated by a shallower/equal and no-more-expensive
                    // one, and drop labels the new one dominates.
                    let frontier = self.best_depth.entry(state).or_default();
                    if frontier
                        .iter()
                        .any(|&(depth, best)| depth <= next_depth && best <= g + eps)
                    {
                        continue;
                    }
                    frontier.retain(|&(depth, best)| !(next_depth <= depth && g <= best));
                    frontier.push((next_depth, g));
                } else {
                    if let Some(&best) = self.best_g.get(&state) {
                        if g + eps >= best {
                            continue;
                        }
                    }
                    self.best_g.insert(state, g);
                }
                let h = heuristic(&goal_condition, &state) * weight;
                let f = g + h;
                let idx = self.arena.len() as u32;
                self.arena.push(Node {
                    state,
                    parent: entry.node,
                    action: action.id(),
                    g,
                    depth: next_depth,
                });
                let seq = self.seq;
                self.seq = self.seq.wrapping_add(1);
                self.open.push(OpenEntry { f, seq, node: idx });
                self.generated += 1;
            }
        }

        PlanStep::Partial(PlanProgress {
            expansions: self.expansions,
            generated: self.generated,
            open_nodes: self.open.len(),
        })
    }

    /// Plans to completion starting from a fresh search (any in-progress search
    /// is discarded). `self.expansions()` reports the expansions used.
    pub fn plan(
        &mut self,
        domain: &Domain,
        start: &WorldState,
        ctx: &Context,
        goal: GoalId,
        limits: &PlanLimits,
    ) -> PlanResult {
        self.finished = true;
        let budget = limits.max_expansions.max(1);
        loop {
            match self.plan_step(domain, start, ctx, goal, limits, budget) {
                PlanStep::Solved(plan) => return PlanResult::Solved(plan),
                PlanStep::Failed(reason) => return PlanResult::Failed(reason),
                PlanStep::Partial(_) => {
                    // The call used the full expansion budget; the next call
                    // reports ExpansionLimit (or solves on the last node).
                }
            }
        }
    }

    fn reconstruct(&self, mut idx: u32) -> Vec<ActionId> {
        let mut plan = Vec::new();
        loop {
            let node = &self.arena[idx as usize];
            if node.parent == NO_PARENT {
                break;
            }
            plan.push(node.action);
            idx = node.parent;
        }
        plan.reverse();
        plan
    }
}

/// One agent's planning request for [`plan_batch`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BatchItem {
    /// Caller-defined agent id; results are returned sorted by this id.
    pub id: u64,
    /// Copy of the agent's world state snapshot.
    pub ws: WorldState,
    /// Read-only per-agent context.
    pub ctx: Context,
    /// Goal to plan for.
    pub goal: GoalId,
}

/// Result for a single [`BatchItem`].
#[derive(Clone, Debug, PartialEq)]
pub struct BatchResult {
    /// Agent id copied from the request.
    pub id: u64,
    /// Goal the plan was computed for.
    pub goal: GoalId,
    /// Plan or failure reason.
    pub result: PlanResult,
    /// Nodes expanded for this agent.
    pub expansions: u32,
}

/// Aggregate counters for a [`plan_batch`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BatchStats {
    /// Number of processed items.
    pub items: usize,
    /// Items that produced a plan.
    pub solved: usize,
    /// Items that failed.
    pub failed: usize,
    /// Sum of expansions over all items.
    pub total_expansions: u64,
    /// Wall-clock time of the whole batch in nanoseconds.
    pub elapsed_ns: u64,
}

/// Output of [`plan_batch`]: per-agent results sorted by [`BatchItem::id`] and
/// aggregate statistics.
#[derive(Clone, Debug)]
pub struct BatchOutput {
    /// Results in ascending `id` order (ties keep input order).
    pub results: Vec<BatchResult>,
    /// Aggregate counters.
    pub stats: BatchStats,
}

/// Plans all items in parallel with rayon, deterministically.
///
/// Each item is planned independently with its own [`Planner`] (reused per
/// rayon job via `map_init`); `domain` and `limits` are shared read-only.
/// Results are sorted by `item.id`, so the output does not depend on thread
/// scheduling or the input order (ids should be unique).
pub fn plan_batch(domain: &Domain, items: &[BatchItem], limits: &PlanLimits) -> BatchOutput {
    use rayon::prelude::*;

    let _z = gwe_profiler::zone!("goap/plan_batch");
    let started = Instant::now();
    let mut results: Vec<BatchResult> = items
        .par_iter()
        .map_init(Planner::new, |planner, item| {
            let _task = gwe_profiler::tracy_zone!(rayon, "worker/goap/plan");
            let result = planner.plan(domain, &item.ws, &item.ctx, item.goal, limits);
            BatchResult {
                id: item.id,
                goal: item.goal,
                result,
                expansions: planner.expansions(),
            }
        })
        .collect();
    results.sort_by_key(|r| r.id);
    let elapsed_ns = started.elapsed().as_nanos() as u64;

    let mut stats = BatchStats {
        items: results.len(),
        elapsed_ns,
        ..BatchStats::default()
    };
    for r in &results {
        match r.result {
            PlanResult::Solved(_) => stats.solved += 1,
            PlanResult::Failed(_) => stats.failed += 1,
        }
        stats.total_expansions += r.expansions as u64;
    }
    BatchOutput { results, stats }
}
