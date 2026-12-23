//! `gwe-ai` — minimal agent/brain layer on top of [`gwe_goap`].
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

/// SoA collection of agents (brains + per-agent tier and context).
#[derive(Clone, Debug, Default)]
pub struct BrainSet {
    brains: Vec<AgentBrain>,
    tiers: Vec<Tier>,
    ctxs: Vec<Context>,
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
        }
    }

    /// Adds an agent brain with its LOD tier and read-only planning context.
    pub fn push(&mut self, brain: AgentBrain, tier: Tier, ctx: Context) {
        self.brains.push(brain);
        self.tiers.push(tier);
        self.ctxs.push(ctx);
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

    /// Runs one simulation tick:
    ///
    /// 1. gathers dirty online brains (respecting [`Tier::plans_on`]); brains
    ///    with `goal == None` pick one through the deterministic
    ///    [`GoalSelector`]; brains with no available goal are marked clean and
    ///    counted in [`TickReport::no_goal`];
    /// 2. plans all gathered agents in one deterministic parallel
    ///    [`plan_batch`] call and installs solved plans (failures clear the
    ///    plan and are counted in [`TickReport::failed`]);
    /// 3. executes one step for every online, non-dirty brain with a plan
    ///    (respecting [`Tier::executes_on`]), applying effects to the brain's
    ///    world state.
    pub fn tick_batch(&mut self, domain: &Domain, limits: &PlanLimits, tick: u64) -> TickReport {
        let _z = gwe_profiler::zone!("ai/tick_batch");
        let started = Instant::now();
        let selector = GoalSelector::default();

        let mut items: Vec<BatchItem> = Vec::new();
        let mut no_goal: Vec<usize> = Vec::new();
        for (i, brain) in self.brains.iter().enumerate() {
            let tier = self.tiers[i];
            if tier == Tier::Offline || !brain.dirty || !tier.plans_on(tick) {
                continue;
            }
            let ctx = self.ctxs[i];
            let goal = match brain.goal {
                Some(g) => g,
                None => match selector.select(domain, &brain.ws, &ctx) {
                    Some(candidate) => candidate.goal,
                    None => {
                        no_goal.push(i);
                        continue;
                    }
                },
            };
            items.push(BatchItem {
                id: i as u64,
                ws: brain.ws,
                ctx,
                goal,
            });
        }
        // Agents without any available goal stay idle until an event marks
        // them dirty again; this avoids re-running goal selection every tick.
        for &i in &no_goal {
            self.brains[i].dirty = false;
        }

        let planning_started = Instant::now();
        let output = plan_batch(domain, &items, limits);
        let planning_ns = planning_started.elapsed().as_nanos() as u64;

        let mut report = TickReport {
            planned: items.len(),
            no_goal: no_goal.len(),
            planning_ns,
            ..TickReport::default()
        };
        report.batch = output.stats;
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

        for i in 0..self.brains.len() {
            let tier = self.tiers[i];
            if tier == Tier::Offline || !tier.executes_on(tick) {
                continue;
            }
            let brain = &mut self.brains[i];
            if brain.dirty {
                continue;
            }
            match brain.step(domain) {
                StepOutcome::Executed { .. } => report.executed += 1,
                StepOutcome::GoalReached => report.reached += 1,
                StepOutcome::Replan(_) => report.replans += 1,
                StepOutcome::NeedsPlan => {}
            }
        }

        report.elapsed_ns = started.elapsed().as_nanos() as u64;
        report
    }
}
