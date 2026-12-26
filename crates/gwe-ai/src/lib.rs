//! `gwe-ai` â€” minimal agent/brain layer on top of [`gwe_goap`].
//!
//! This crate has no ECS or engine dependencies: it owns the per-agent state
//! ([`AgentBrain`]), batches dirty agents into parallel GOAP planning via
//! [`gwe_goap::plan_batch`], and executes plan steps by applying action effects
//! to the agent's [`WorldState`]. It is the kernel of the future LOD AI:
//!
//! * [`Tier::Full`] (Tier 0, close/combat): plans and executes every tick;
//! * [`Tier::Reduced`] (Tier 1, mid bubble): plans/executes on strided ticks;
//! * [`Tier::Offline`] (Tier 2, outside the bubble): skipped by the online loop
//!   (handled later by an offline simulation tick over the world graph).
//!
//! ```text
//! sensors -> AgentBrain.ws (mark_dirty)          executor -> AgentBrain.step
//!              |                                        ^
//!              v                                        |
//!        BrainSet::tick_batch --plan_batch--> plans applied to brains
//! ```

pub mod registry;
pub mod scheme;

pub use registry::{AiRegistries, AiRegistryCounts, AiRegistryIssue};

use std::time::Instant;

use gwe_goap::{
    plan_batch, ActionId, BatchItem, BatchStats, Context, Domain, GoalId, GoalSelector, PlanLimits,
    PlanResult, WorldState,
};

/// Ticks between planning attempts for [`Tier::Reduced`].
pub const REDUCED_PLAN_INTERVAL: u64 = 4;
/// Ticks between execution steps for [`Tier::Reduced`].
pub const REDUCED_EXEC_INTERVAL: u64 = 2;

/// Simulation LOD tier of an agent (structure only; budgets are driven by the caller).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// Tier 0: full GOAP planning and execution every tick.
    Full = 0,
    /// Tier 1: plans every [`REDUCED_PLAN_INTERVAL`] ticks, executes every
    /// [`REDUCED_EXEC_INTERVAL`] ticks.
    Reduced = 1,
    /// Tier 2: skipped by the online loop (offline/ALife simulation is out of scope).
    Offline = 2,
}

impl Tier {
    /// Returns whether an agent of this tier may (re)plan on `tick`.
    #[inline]
    pub fn plans_on(self, tick: u64) -> bool {
        match self {
            Tier::Full => true,
            Tier::Reduced => tick % REDUCED_PLAN_INTERVAL == 0,
            Tier::Offline => false,
        }
    }

    /// Returns whether an agent of this tier may execute a plan step on `tick`.
    #[inline]
    pub fn executes_on(self, tick: u64) -> bool {
        match self {
            Tier::Full => true,
            Tier::Reduced => tick % REDUCED_EXEC_INTERVAL == 0,
            Tier::Offline => false,
        }
    }
}

/// Why the current plan was dropped and the agent needs to plan again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplanReason {
    /// The goal id stored in the brain does not exist in the domain.
    UnknownGoal,
    /// The plan references an action id that does not exist in the domain.
    UnknownAction,
    /// An action precondition failed against the current world state.
    PreconditionFailed,
    /// All plan steps executed but the goal condition is still not satisfied.
    GoalNotReached,
}

/// Result of executing one step of the current plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// A non-final step was applied; more steps remain.
    Executed {
        /// Action that was applied to the world state.
        action: ActionId,
    },
    /// The goal condition was reached (possibly by the final step); the brain
    /// is now idle (`goal = None`, empty plan).
    GoalReached,
    /// The brain has nothing to execute (idle or needs planning).
    NeedsPlan,
    /// The plan was dropped and the brain marked dirty for replanning.
    Replan(ReplanReason),
}

/// Per-agent AI state: current goal, plan cursor, world state and dirty flag.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentBrain {
    /// Goal currently planned for (or selected by the goal selector).
    pub goal: Option<GoalId>,
    /// Remaining/current plan (action ids in execution order).
    pub plan: Vec<ActionId>,
    /// Index of the next action to execute in [`AgentBrain::plan`].
    pub step: usize,
    /// The agent's own view of the world (updated by sensors and effects).
    pub ws: WorldState,
    /// Set when the brain needs (re)planning on the next eligible tick.
    pub dirty: bool,
}

impl AgentBrain {
    /// Creates an idle-planned brain with the given world state (`dirty = true`).
    pub fn new(ws: WorldState) -> Self {
        Self {
            goal: None,
            plan: Vec::new(),
            step: 0,
            ws,
            dirty: true,
        }
    }

    /// Creates a brain with an explicit goal (`dirty = true`).
    pub fn with_goal(ws: WorldState, goal: GoalId) -> Self {
        Self {
            goal: Some(goal),
            plan: Vec::new(),
            step: 0,
            ws,
            dirty: true,
        }
    }

    /// Sets a new goal and schedules replanning.
    pub fn set_goal(&mut self, goal: GoalId) {
        self.goal = Some(goal);
        self.mark_dirty();
    }

    /// Updates the world state from sensors and schedules replanning.
    pub fn set_ws(&mut self, ws: WorldState) {
        self.ws = ws;
        self.mark_dirty();
    }

    /// Marks the brain dirty and drops the current plan (event/interrupt).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.plan.clear();
        self.step = 0;
    }

    /// Returns whether there is an active plan.
    #[inline]
    pub fn has_plan(&self) -> bool {
        !self.plan.is_empty()
    }

    /// Returns the next action to execute, if any.
    #[inline]
    pub fn current_action(&self) -> Option<ActionId> {
        self.plan.get(self.step).copied()
    }

    /// Returns whether the brain's goal condition holds on its world state.
    pub fn goal_satisfied(&self, domain: &Domain) -> bool {
        match self.goal.and_then(|g| domain.goal(g)) {
            Some(goal) => goal.condition.is_satisfied(&self.ws),
            None => false,
        }
    }

    /// Installs a plan produced by the planner.
    pub fn apply_plan(&mut self, goal: GoalId, plan: Vec<ActionId>) {
        self.goal = Some(goal);
        self.plan = plan;
        self.step = 0;
        self.dirty = false;
    }

    /// Executes at most one step of the current plan, applying its effect to
    /// [`AgentBrain::ws`] after validating the precondition.
    ///
    /// A failed precondition drops the plan and marks the brain dirty
    /// (`StepOutcome::Replan`), so the next planning batch will rebuild it.
    pub fn step(&mut self, domain: &Domain) -> StepOutcome {
        let Some(goal_id) = self.goal else {
            return StepOutcome::NeedsPlan;
        };
        let Some(goal) = domain.goal(goal_id) else {
            self.goal = None;
            self.plan.clear();
            self.step = 0;
            self.dirty = true;
            return StepOutcome::Replan(ReplanReason::UnknownGoal);
        };
        if self.plan.is_empty() {
            if goal.condition.is_satisfied(&self.ws) {
                self.goal = None;
                self.step = 0;
                self.dirty = false;
                return StepOutcome::GoalReached;
            }
            return StepOutcome::NeedsPlan;
        }
        let Some(&action_id) = self.plan.get(self.step) else {
            // Cursor past the end (defensive; step() clears the plan on finish).
            self.plan.clear();
            self.step = 0;
            self.dirty = true;
            return StepOutcome::Replan(ReplanReason::GoalNotReached);
        };
        let Some(action) = domain.action(action_id) else {
            self.plan.clear();
            self.step = 0;
            self.dirty = true;
            return StepOutcome::Replan(ReplanReason::UnknownAction);
        };
        if !action.precondition.is_satisfied(&self.ws) {
            self.plan.clear();
            self.step = 0;
            self.dirty = true;
            return StepOutcome::Replan(ReplanReason::PreconditionFailed);
        }

        action.effect.apply(&mut self.ws);
        self.step += 1;

        if self.step >= self.plan.len() {
            self.plan.clear();
            self.step = 0;
            if goal.condition.is_satisfied(&self.ws) {
                self.goal = None;
                self.dirty = false;
                return StepOutcome::GoalReached;
            }
            self.dirty = true;
            return StepOutcome::Replan(ReplanReason::GoalNotReached);
        }
        StepOutcome::Executed { action: action_id }
    }
}

/// Counters of one [`BrainSet::tick_batch`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TickReport {
    /// Agents submitted to the planning batch this tick.
    pub planned: usize,
    /// Agents for which a plan was found.
    pub solved: usize,
    /// Agents for which planning failed.
    pub failed: usize,
    /// Dirty agents skipped because no goal was available.
    pub no_goal: usize,
    /// Dirty online agents postponed to a later tick by the planning budget.
    pub deferred: usize,
    /// Plan steps executed this tick (non-final steps).
    pub executed: usize,
    /// Agents that reached their goal this tick.
    pub reached: usize,
    /// Agents that had to drop a plan and schedule replanning.
    pub replans: usize,
    /// Aggregate planner counters for this tick's batch.
    pub batch: BatchStats,
    /// Time spent inside `plan_batch` (nanoseconds).
    pub planning_ns: u64,
    /// Total tick time including gathering and execution (nanoseconds).
    pub elapsed_ns: u64,
}


/// Per-tick planning budget of a [`BrainSet`].
///
/// Zero values mean "unlimited", which is the default and reproduces the
/// all-dirty-agents-at-once behaviour of [`BrainSet::tick_batch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanBudget {
    /// Maximum number of agents submitted to planning per tick (`0` = unlimited).
    pub max_plans_per_tick: usize,
    /// Wall-clock planning budget of one tick in microseconds (`0` = unlimited).
    pub time_budget_us: u64,
    /// Number of agents per `plan_batch` chunk while a time budget is active.
    pub chunk: usize,
}

impl Default for PlanBudget {
    fn default() -> Self {
        Self {
            max_plans_per_tick: 0,
            time_budget_us: 0,
            chunk: 32,
        }
    }
}

impl PlanBudget {
    /// Budget limited only by the number of agents planned per tick.
    pub fn per_tick(max_plans_per_tick: usize) -> Self {
        Self {
            max_plans_per_tick,
            ..Self::default()
        }
    }

    /// Returns whether neither the count nor the time limit is set.
    pub fn is_unlimited(&self) -> bool {
        self.max_plans_per_tick == 0 && self.time_budget_us == 0
    }
}

/// SoA collection of agents (brains + per-agent tier and context).
///
/// Planning and execution can be driven together ([`BrainSet::tick_batch`]) or
/// separately ([`BrainSet::plan_tick`] + [`BrainSet::execute_tick`]) so that a
/// host with a native executor (physics movement, animation, ...) can decide
/// when a plan step completes.
#[derive(Clone, Debug)]
pub struct BrainSet {
    brains: Vec<AgentBrain>,
    tiers: Vec<Tier>,
    ctxs: Vec<Context>,
    /// Tick of the last planning attempt per agent (tier cooldown counters).
    plan_last_tick: Vec<u64>,
    /// Tick of the last plan step executed per agent (tier cooldown counters).
    exec_last_tick: Vec<u64>,
    /// Ticks between planning attempts for [`Tier::Reduced`].
    reduced_plan_interval: u64,
    /// Ticks between executed steps for [`Tier::Reduced`].
    reduced_exec_interval: u64,
    /// Per-tick planning budget.
    budget: PlanBudget,
    /// Round-robin start of the budgeted candidate window.
    cursor: usize,
    /// Reused per-tick scratch buffers of [`BrainSet::plan_tick`] (empty between
    /// calls; kept on the set so a steady-state tick allocates nothing).
    scratch_candidates: Vec<(usize, GoalId)>,
    scratch_no_goal: Vec<usize>,
    scratch_window: Vec<(usize, GoalId)>,
    scratch_items: Vec<BatchItem>,
}

impl Default for BrainSet {
    fn default() -> Self {
        Self {
            brains: Vec::new(),
            tiers: Vec::new(),
            ctxs: Vec::new(),
            plan_last_tick: Vec::new(),
            exec_last_tick: Vec::new(),
            reduced_plan_interval: REDUCED_PLAN_INTERVAL,
            reduced_exec_interval: REDUCED_EXEC_INTERVAL,
            budget: PlanBudget::default(),
            cursor: 0,
            scratch_candidates: Vec::new(),
            scratch_no_goal: Vec::new(),
            scratch_window: Vec::new(),
            scratch_items: Vec::new(),
        }
    }
}

impl BrainSet {
    /// Creates an empty brain set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty brain set with preallocated storage.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            brains: Vec::with_capacity(capacity),
            tiers: Vec::with_capacity(capacity),
            ctxs: Vec::with_capacity(capacity),
            plan_last_tick: vec![0; capacity],
            exec_last_tick: vec![0; capacity],
            scratch_candidates: Vec::with_capacity(capacity),
            scratch_no_goal: Vec::new(),
            scratch_window: Vec::new(),
            scratch_items: Vec::new(),
            ..Self::default()
        }
    }

    /// Adds an agent brain with its LOD tier and read-only planning context.
    pub fn push(&mut self, brain: AgentBrain, tier: Tier, ctx: Context) {
        self.brains.push(brain);
        self.tiers.push(tier);
        self.ctxs.push(ctx);
        // `with_capacity` preallocates the cooldown arrays.
        if self.plan_last_tick.len() < self.brains.len() {
            self.plan_last_tick.push(0);
            self.exec_last_tick.push(0);
        }
    }

    /// Number of agents.
    #[inline]
    pub fn len(&self) -> usize {
        self.brains.len()
    }

    /// Returns whether the set is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.brains.is_empty()
    }

    /// Sets the per-tick planning budget (see [`PlanBudget`]).
    pub fn set_plan_budget(&mut self, budget: PlanBudget) {
        self.budget = budget;
    }

    /// Returns the current per-tick planning budget.
    #[inline]
    pub fn plan_budget(&self) -> PlanBudget {
        self.budget
    }

    /// Sets the tick intervals used for [`Tier::Reduced`] planning/execution.
    ///
    /// `Tier::Offline` agents are never planned or executed regardless of the
    /// intervals (they are handled by the offline simulation).
    pub fn set_reduced_intervals(&mut self, plan_interval: u64, exec_interval: u64) {
        self.reduced_plan_interval = plan_interval.max(1);
        self.reduced_exec_interval = exec_interval.max(1);
    }

    /// Returns `(plan_interval, exec_interval)` of [`Tier::Reduced`].
    #[inline]
    pub fn reduced_intervals(&self) -> (u64, u64) {
        (self.reduced_plan_interval, self.reduced_exec_interval)
    }

    /// Tier cooldown check: whether the agent may (re)plan on `tick`.
    ///
    /// `Full` agents always may; `Offline` agents never do; `Reduced` agents
    /// count ticks since their last planning attempt.
    #[inline]
    fn plan_due(&self, index: usize, tier: Tier, tick: u64) -> bool {
        match tier {
            Tier::Full => true,
            Tier::Reduced => {
                tick == 0 || tick.saturating_sub(self.plan_last_tick[index]) >= self.reduced_plan_interval
            }
            Tier::Offline => false,
        }
    }

    /// Tier cooldown check: whether the agent may execute a step on `tick`.
    #[inline]
    fn exec_due(&self, index: usize, tier: Tier, tick: u64) -> bool {
        match tier {
            Tier::Full => true,
            Tier::Reduced => {
                tick == 0 || tick.saturating_sub(self.exec_last_tick[index]) >= self.reduced_exec_interval
            }
            Tier::Offline => false,
        }
    }

    /// Returns all brains in index order (index == agent id).
    #[inline]
    pub fn brains(&self) -> &[AgentBrain] {
        &self.brains
    }

    /// Returns all brains mutably (index == agent id).
    #[inline]
    pub fn brains_mut(&mut self) -> &mut [AgentBrain] {
        &mut self.brains
    }

    /// Returns the brain at `index`.
    #[inline]
    pub fn brain(&self, index: usize) -> Option<&AgentBrain> {
        self.brains.get(index)
    }

    /// Returns the brain at `index` mutably.
    #[inline]
    pub fn brain_mut(&mut self, index: usize) -> Option<&mut AgentBrain> {
        self.brains.get_mut(index)
    }

    /// Returns the tier of the agent at `index`.
    #[inline]
    pub fn tier(&self, index: usize) -> Option<Tier> {
        self.tiers.get(index).copied()
    }

    /// Changes the tier of the agent at `index`.
    pub fn set_tier(&mut self, index: usize, tier: Tier) -> bool {
        match self.tiers.get_mut(index) {
            Some(slot) => {
                *slot = tier;
                true
            }
            None => false,
        }
    }

    /// Returns the context of the agent at `index`.
    #[inline]
    pub fn ctx(&self, index: usize) -> Option<&Context> {
        self.ctxs.get(index)
    }

    /// Planning phase of a tick: gathers dirty online brains that are due
    /// (respecting the tier cooldown counters), applies the [`PlanBudget`] and
    /// expands the selected agents in deterministic parallel `plan_batch`
    /// chunks. Solved plans are installed on their brains.
    ///
    /// Brains without an available goal are marked clean and counted in
    /// [`TickReport::no_goal`]; dirty agents left over by the budget stay dirty
    /// and are counted in [`TickReport::deferred`].
    pub fn plan_tick(&mut self, domain: &Domain, limits: &PlanLimits, tick: u64) -> TickReport {
        let _z = gwe_profiler::zone!("ai/tick_batch");
        let started = Instant::now();
        let selector = GoalSelector::default();

        // Scratch buffers reused across ticks (empty between calls); the set keeps
        // them so a steady-state tick allocates nothing.
        let mut candidates = std::mem::take(&mut self.scratch_candidates);
        let mut no_goal = std::mem::take(&mut self.scratch_no_goal);
        let mut window = std::mem::take(&mut self.scratch_window);
        let mut items = std::mem::take(&mut self.scratch_items);
        candidates.clear();
        no_goal.clear();
        window.clear();

        for i in 0..self.brains.len() {
            let tier = self.tiers[i];
            if tier == Tier::Offline || !self.brains[i].dirty || !self.plan_due(i, tier, tick) {
                continue;
            }
            let ctx = self.ctxs[i];
            let goal = match self.brains[i].goal {
                Some(g) => g,
                None => match selector.select(domain, &self.brains[i].ws, &ctx) {
                    Some(candidate) => candidate.goal,
                    None => {
                        no_goal.push(i);
                        continue;
                    }
                },
            };
            candidates.push((i, goal));
        }
        // Agents without any available goal stay idle until an event marks
        // them dirty again; this avoids re-running goal selection every tick.
        for &i in &no_goal {
            self.brains[i].dirty = false;
        }

        // Count budget: take a rotating window so that every dirty agent is
        // eventually planned even when new dirty agents keep arriving.
        let total = candidates.len();
        let max = self.budget.max_plans_per_tick;
        let use_window = max > 0 && total > max;
        if use_window {
            let start = self.cursor % total;
            for k in 0..max {
                window.push(candidates[(start + k) % total]);
            }
            window.sort_unstable_by_key(|(i, _)| *i);
            self.cursor = (start + max) % total;
        }
        let selected: &[(usize, GoalId)] = if use_window { &window } else { &candidates };
        let mut deferred = total - selected.len();

        // Time budget: plan in chunks and stop once the budget is spent.
        let chunk = if self.budget.chunk == 0 { 32 } else { self.budget.chunk };
        let time_budget_ns = self.budget.time_budget_us.saturating_mul(1_000);
        let mut report = TickReport {
            no_goal: no_goal.len(),
            ..TickReport::default()
        };
        let warm = selected.len().min(chunk.max(1));
        if items.capacity() < warm {
            items.reserve(warm - items.len());
        }
        let mut index = 0usize;
        while index < selected.len() {
            let end = if time_budget_ns == 0 {
                selected.len()
            } else {
                (index + chunk).min(selected.len())
            };
            items.clear();
            for &(i, goal) in &selected[index..end] {
                items.push(BatchItem {
                    id: i as u64,
                    ws: self.brains[i].ws,
                    ctx: self.ctxs[i],
                    goal,
                });
                self.plan_last_tick[i] = tick;
            }
            let chunk_started = Instant::now();
            let output = plan_batch(domain, &items, limits);
            report.planning_ns += chunk_started.elapsed().as_nanos() as u64;
            report.planned += items.len();
            report.batch.items += output.stats.items;
            report.batch.solved += output.stats.solved;
            report.batch.failed += output.stats.failed;
            report.batch.total_expansions += output.stats.total_expansions;
            report.batch.elapsed_ns += output.stats.elapsed_ns;
            for result in output.results {
                let i = result.id as usize;
                let brain = &mut self.brains[i];
                match result.result {
                    PlanResult::Solved(plan) => {
                        brain.apply_plan(result.goal, plan);
                        report.solved += 1;
                    }
                    PlanResult::Failed(_) => {
                        brain.goal = Some(result.goal);
                        brain.plan.clear();
                        brain.step = 0;
                        brain.dirty = false;
                        report.failed += 1;
                    }
                }
            }
            index = end;
            if time_budget_ns > 0 && report.planning_ns >= time_budget_ns {
                break;
            }
        }
        deferred += selected.len() - index;
        report.deferred = deferred;
        report.elapsed_ns = started.elapsed().as_nanos() as u64;
        // Return the buffers to the set for the next tick.
        self.scratch_candidates = candidates;
        self.scratch_no_goal = no_goal;
        self.scratch_window = window;
        self.scratch_items = items;
        report
    }

    /// Execution phase of a tick: executes one plan step for every online,
    /// clean brain with a plan (respecting the tier cooldown counters).
    pub fn execute_tick(&mut self, domain: &Domain, tick: u64) -> TickReport {
        let _z = gwe_profiler::zone!("ai/execute_tick");
        let mut report = TickReport::default();
        self.execute_phase(domain, tick, &mut report);
        report
    }

    /// Shared execution loop of [`BrainSet::execute_tick`] and
    /// [`BrainSet::tick_batch`].
    fn execute_phase(&mut self, domain: &Domain, tick: u64, report: &mut TickReport) {
        for i in 0..self.brains.len() {
            let tier = self.tiers[i];
            if tier == Tier::Offline || self.brains[i].dirty || !self.exec_due(i, tier, tick) {
                continue;
            }
            let outcome = self.brains[i].step(domain);
            match outcome {
                StepOutcome::Executed { .. } => {
                    report.executed += 1;
                    self.exec_last_tick[i] = tick;
                }
                StepOutcome::GoalReached => {
                    report.reached += 1;
                    self.exec_last_tick[i] = tick;
                }
                StepOutcome::Replan(_) => {
                    report.replans += 1;
                    self.exec_last_tick[i] = tick;
                }
                StepOutcome::NeedsPlan => {}
            }
        }
    }

    /// Runs one simulation tick:
    ///
    /// 1. plans every dirty online brain that is due, within the configured
    ///    [`PlanBudget`] (see [`BrainSet::plan_tick`]);
    /// 2. executes one step for every online, non-dirty brain with a plan
    ///    (see [`BrainSet::execute_tick`]).
    ///
    /// Hosts with a native executor call `plan_tick` and apply the steps
    /// themselves instead.
    pub fn tick_batch(&mut self, domain: &Domain, limits: &PlanLimits, tick: u64) -> TickReport {
        let started = Instant::now();
        let mut report = self.plan_tick(domain, limits, tick);
        self.execute_phase(domain, tick, &mut report);
        report.elapsed_ns = started.elapsed().as_nanos() as u64;
        report
    }
}
