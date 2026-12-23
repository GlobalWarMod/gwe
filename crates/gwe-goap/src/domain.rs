//! Declarative action / goal definitions and the domain registry.

use crate::state::{Condition, Effect, Fact, NumSlot, WorldState, MAX_FACTS, MAX_NUM_VARS};

/// Identifier of an action inside a [`Domain`] (`0..actions().len()`).
pub type ActionId = u32;
/// Identifier of a goal inside a [`Domain`] (`0..goals().len()`).
pub type GoalId = u32;

/// Sentinel meaning "no action / no parent".
pub const NO_ACTION: ActionId = u32::MAX;

/// Read-only per-agent planning context (never mutated by the planner).
///
/// Inputs that live outside the [`WorldState`] — agent identity, threat level,
/// sensor data — are passed through this POD and consumed by dynamic cost and
/// priority functions.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Context {
    /// Opaque agent identifier (matches the ECS entity index in the engine).
    pub agent_id: u64,
    /// Threat level in `0.0..=1.0` (used by demo/bench cost functions).
    pub threat: f32,
    /// Free-form per-agent numeric parameters.
    pub params: [f32; 4],
}

impl Context {
    /// Creates a context with only an agent id.
    #[inline]
    pub fn new(agent_id: u64) -> Self {
        Self {
            agent_id,
            ..Self::default()
        }
    }
}

/// Dynamic cost function: `(state, context) -> cost`.
///
/// Evaluated on the state *before* the action is applied. Non-finite and
/// negative results are clamped to `0.0` by [`CostDef::eval`].
pub type CostFn = fn(&WorldState, &Context) -> f32;

/// Dynamic goal priority function: `(state, context) -> priority`.
pub type PriorityFn = fn(&WorldState, &Context) -> f32;

/// Cost of an action: a static float or a function of the state/context.
#[derive(Clone, Copy)]
pub enum CostDef {
    /// Constant cost.
    Static(f32),
    /// Procedural cost (distance, risk, ammo, ...).
    Dynamic(CostFn),
}

impl Default for CostDef {
    fn default() -> Self {
        CostDef::Static(1.0)
    }
}

impl std::fmt::Debug for CostDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CostDef::Static(c) => write!(f, "Static({c})"),
            CostDef::Dynamic(_) => write!(f, "Dynamic(fn)"),
        }
    }
}

impl CostDef {
    /// Evaluates the cost, clamping negative / non-finite values to `0.0`.
    #[inline]
    pub fn eval(&self, ws: &WorldState, ctx: &Context) -> f32 {
        let c = match self {
            CostDef::Static(c) => *c,
            CostDef::Dynamic(f) => f(ws, ctx),
        };
        if c.is_finite() && c > 0.0 {
            c
        } else {
            0.0
        }
    }
}

/// Goal priority: a static float or a utility function of the state/context.
#[derive(Clone, Copy)]
pub enum PriorityDef {
    /// Constant priority.
    Static(f32),
    /// Utility-based priority (e.g. `100.0` when hurt, `0.0` otherwise).
    Dynamic(PriorityFn),
}

impl Default for PriorityDef {
    fn default() -> Self {
        PriorityDef::Static(0.0)
    }
}

impl std::fmt::Debug for PriorityDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PriorityDef::Static(p) => write!(f, "Static({p})"),
            PriorityDef::Dynamic(_) => write!(f, "Dynamic(fn)"),
        }
    }
}

impl PriorityDef {
    /// Evaluates the priority; NaN is treated as `f32::NEG_INFINITY` so that a
    /// broken utility function never wins selection.
    #[inline]
    pub fn eval(&self, ws: &WorldState, ctx: &Context) -> f32 {
        let p = match self {
            PriorityDef::Static(p) => *p,
            PriorityDef::Dynamic(f) => f(ws, ctx),
        };
        if p.is_nan() {
            f32::NEG_INFINITY
        } else {
            p
        }
    }
}

/// How an action is executed by the engine.
///
/// `Native` means an engine primitive (movement, animation, weapon);
/// `Scripted` is a bridge to a future Lua action handler executed off the
/// planning hot path (see `plans/04-goap-ai.md` §11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutorKind {
    /// Native engine primitive.
    #[default]
    Native,
    /// Bridge to a script handler with the given script/bridge id.
    Scripted {
        /// Opaque script handler identifier registered by the script layer.
        script_id: u16,
    },
}

/// Declarative action definition.
///
/// `id` is assigned by [`Domain::add_action`]; build with [`ActionDef::new`]
/// and the chained setters.
#[derive(Clone, Debug)]
pub struct ActionDef {
    id: ActionId,
    /// Human-readable name (debug/profiling only, not used by the planner).
    pub name: String,
    /// Condition that must hold in the state before the action is applicable.
    pub precondition: Condition,
    /// State changes applied when the action executes.
    pub effect: Effect,
    /// Static or dynamic cost.
    pub cost: CostDef,
    /// Execution backend.
    pub executor: ExecutorKind,
    /// Free-form tag bits (domain/grouping/debug filters).
    pub tags: u32,
}

impl ActionDef {
    /// Creates an action with an always-true precondition, no effect, cost
    /// `1.0`, native executor and tags `0`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: NO_ACTION,
            name: name.into(),
            precondition: Condition::new(),
            effect: Effect::new(),
            cost: CostDef::Static(1.0),
            executor: ExecutorKind::Native,
            tags: 0,
        }
    }

    /// Sets the precondition.
    pub fn pre(mut self, precondition: Condition) -> Self {
        self.precondition = precondition;
        self
    }

    /// Sets the effect.
    pub fn eff(mut self, effect: Effect) -> Self {
        self.effect = effect;
        self
    }

    /// Sets a static cost.
    pub fn cost(mut self, cost: f32) -> Self {
        self.cost = CostDef::Static(cost);
        self
    }

    /// Sets a dynamic cost function.
    pub fn cost_fn(mut self, f: CostFn) -> Self {
        self.cost = CostDef::Dynamic(f);
        self
    }

    /// Sets the executor kind.
    pub fn executor(mut self, executor: ExecutorKind) -> Self {
        self.executor = executor;
        self
    }

    /// Sets the tag bits.
    pub fn tags(mut self, tags: u32) -> Self {
        self.tags = tags;
        self
    }

    /// Returns the id assigned by [`Domain::add_action`].
    #[inline]
    pub fn id(&self) -> ActionId {
        self.id
    }

    /// Evaluates the action cost on `(ws, ctx)`.
    #[inline]
    pub fn eval_cost(&self, ws: &WorldState, ctx: &Context) -> f32 {
        self.cost.eval(ws, ctx)
    }
}

/// Declarative goal definition: desired state, utility priority and whether it
/// should interrupt the current plan.
#[derive(Clone, Debug)]
pub struct GoalDef {
    id: GoalId,
    /// Human-readable name (debug/profiling only).
    pub name: String,
    /// Condition that holds when the goal is reached.
    pub condition: Condition,
    /// Static or utility-based priority.
    pub priority: PriorityDef,
    /// If true, the goal may preempt the current plan when selected.
    pub interrupt: bool,
}

impl GoalDef {
    /// Creates a goal with an always-satisfied condition, priority `0.0` and
    /// `interrupt = false`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: 0,
            name: name.into(),
            condition: Condition::new(),
            priority: PriorityDef::Static(0.0),
            interrupt: false,
        }
    }

    /// Sets the goal condition.
    pub fn condition(mut self, condition: Condition) -> Self {
        self.condition = condition;
        self
    }

    /// Sets a static priority.
    pub fn priority(mut self, priority: f32) -> Self {
        self.priority = PriorityDef::Static(priority);
        self
    }

    /// Sets a dynamic (utility) priority function.
    pub fn priority_fn(mut self, f: PriorityFn) -> Self {
        self.priority = PriorityDef::Dynamic(f);
        self
    }

    /// Sets the interrupt flag.
    pub fn interrupt(mut self, interrupt: bool) -> Self {
        self.interrupt = interrupt;
        self
    }

    /// Returns the id assigned by [`Domain::add_goal`].
    #[inline]
    pub fn id(&self) -> GoalId {
        self.id
    }

    /// Evaluates the goal priority on `(ws, ctx)`.
    #[inline]
    pub fn eval_priority(&self, ws: &WorldState, ctx: &Context) -> f32 {
        self.priority.eval(ws, ctx)
    }
}

/// Registry of actions and goals plus an effect index for reverse lookups.
///
/// Immutable during planning (`&Domain` is `Send + Sync`), so a single domain
/// can be shared by all worker threads.
#[derive(Clone, Debug, Default)]
pub struct Domain {
    actions: Vec<ActionDef>,
    goals: Vec<GoalDef>,
    fact_writers: Vec<Vec<ActionId>>,
    num_writers: Vec<Vec<ActionId>>,
}

impl Domain {
    /// Creates an empty domain.
    pub fn new() -> Self {
        Self {
            actions: Vec::new(),
            goals: Vec::new(),
            fact_writers: vec![Vec::new(); MAX_FACTS],
            num_writers: vec![Vec::new(); MAX_NUM_VARS],
        }
    }

    /// Registers an action; its [`ActionDef::id`] becomes the returned index.
    ///
    /// Also updates the effect index (`fact_writers` / `num_writers`).
    pub fn add_action(&mut self, mut action: ActionDef) -> ActionId {
        let id = self.actions.len() as ActionId;
        assert!(id != NO_ACTION, "too many actions in a domain");
        action.id = id;
        for fact in 0..MAX_FACTS {
            if action.effect.touches_fact(fact as Fact) {
                self.fact_writers[fact].push(id);
            }
        }
        for slot in 0..MAX_NUM_VARS {
            if action.effect.touches_num(slot as NumSlot) {
                self.num_writers[slot].push(id);
            }
        }
        self.actions.push(action);
        id
    }

    /// Registers a goal; its [`GoalDef::id`] becomes the returned index.
    pub fn add_goal(&mut self, mut goal: GoalDef) -> GoalId {
        let id = self.goals.len() as GoalId;
        goal.id = id;
        self.goals.push(goal);
        id
    }

    /// Returns all actions in registration order.
    #[inline]
    pub fn actions(&self) -> &[ActionDef] {
        &self.actions
    }

    /// Returns all goals in registration order.
    #[inline]
    pub fn goals(&self) -> &[GoalDef] {
        &self.goals
    }

    /// Looks up an action by id.
    #[inline]
    pub fn action(&self, id: ActionId) -> Option<&ActionDef> {
        self.actions.get(id as usize)
    }

    /// Looks up a goal by id.
    #[inline]
    pub fn goal(&self, id: GoalId) -> Option<&GoalDef> {
        self.goals.get(id as usize)
    }

    /// Returns the actions whose effects write (set or clear) the given fact.
    #[inline]
    pub fn actions_writing_fact(&self, fact: Fact) -> &[ActionId] {
        &self.fact_writers[fact as usize]
    }

    /// Returns the actions whose effects modify the given numeric slot.
    #[inline]
    pub fn actions_writing_num(&self, slot: NumSlot) -> &[ActionId] {
        &self.num_writers[slot as usize]
    }
}

/// Result of [`GoalSelector::select`]: the winning goal and its utility value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GoalCandidate {
    /// Selected goal id.
    pub goal: GoalId,
    /// Priority value that won the selection.
    pub priority: f32,
}

/// Deterministic utility-based goal selector.
///
/// Picks the unsatisfied goal (unless `include_satisfied` is set) with the
/// highest priority strictly greater than `min_priority`; ties are broken by
/// the lower [`GoalId`], so selection is fully deterministic.
#[derive(Clone, Copy, Debug)]
pub struct GoalSelector {
    /// Goals with `priority <= min_priority` are ignored (default `0.0`).
    pub min_priority: f32,
    /// If true, goals already satisfied by the state are also considered.
    pub include_satisfied: bool,
}

impl Default for GoalSelector {
    fn default() -> Self {
        Self {
            min_priority: 0.0,
            include_satisfied: false,
        }
    }
}

impl GoalSelector {
    /// Creates a selector with the default threshold (`min_priority = 0.0`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects the best goal for `(ws, ctx)`, or `None` if no goal qualifies.
    pub fn select(&self, domain: &Domain, ws: &WorldState, ctx: &Context) -> Option<GoalCandidate> {
        let mut best: Option<GoalCandidate> = None;
        for goal in domain.goals() {
            if !self.include_satisfied && goal.condition.is_satisfied(ws) {
                continue;
            }
            let priority = goal.eval_priority(ws, ctx);
            if !(priority > self.min_priority) {
                continue;
            }
            match best {
                Some(cur) if priority <= cur.priority => {}
                _ => {
                    best = Some(GoalCandidate {
                        goal: goal.id(),
                        priority,
                    })
                }
            }
        }
        best
    }
}

/// Convenience wrapper around [`GoalSelector::select`] with default settings.
pub fn select_goal(domain: &Domain, ws: &WorldState, ctx: &Context) -> Option<GoalCandidate> {
    GoalSelector::default().select(domain, ws, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priority_by_hp(_ws: &WorldState, _ctx: &Context) -> f32 {
        5.0
    }

    #[test]
    fn domain_ids_and_effect_index() {
        let mut domain = Domain::new();
        let a = domain.add_action(
            ActionDef::new("set1")
                .eff(Effect::new().set(1).clear(2).add(3, 1.0))
                .cost_fn(|_ws, _ctx| 2.0)
                .executor(ExecutorKind::Scripted { script_id: 7 })
                .tags(0b101),
        );
        let b = domain.add_action(ActionDef::new("nothing"));
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(domain.actions_writing_fact(1), &[a]);
        assert_eq!(domain.actions_writing_fact(2), &[a]);
        assert!(domain.actions_writing_fact(3).is_empty());
        assert_eq!(domain.actions_writing_num(3), &[a]);
        assert!(domain.actions_writing_num(4).is_empty());

        let ws = WorldState::new();
        let ctx = Context::new(1);
        assert_eq!(domain.action(a).unwrap().eval_cost(&ws, &ctx), 2.0);
        assert_eq!(
            domain.action(a).unwrap().executor,
            ExecutorKind::Scripted { script_id: 7 }
        );
        assert_eq!(domain.action(a).unwrap().tags, 0b101);
        assert!(domain.action(99).is_none());
    }

    #[test]
    fn selector_priority_and_tie_break() {
        let mut domain = Domain::new();
        let g_low = domain.add_goal(
            GoalDef::new("low")
                .condition(Condition::new().require(1))
                .priority(1.0),
        );
        let g_a = domain.add_goal(
            GoalDef::new("tie_a")
                .condition(Condition::new().require(2))
                .priority(10.0),
        );
        let g_b = domain.add_goal(
            GoalDef::new("tie_b")
                .condition(Condition::new().require(3))
                .priority_fn(priority_by_hp)
                .interrupt(true),
        );
        let g_neg = domain.add_goal(
            GoalDef::new("neg")
                .condition(Condition::new().require(4))
                .priority(-1.0),
        );

        let ws = WorldState::new();
        let ctx = Context::default();
        let sel = GoalSelector::default().select(&domain, &ws, &ctx).unwrap();
        assert_eq!(sel.goal, g_a, "tie broken by lower id");
        assert_eq!(sel.priority, 10.0);
        assert_ne!(sel.goal, g_low);
        assert_ne!(sel.goal, g_neg);
        assert_eq!(domain.goal(g_b).unwrap().eval_priority(&ws, &ctx), 5.0);

        // Satisfied goals are skipped by default.
        let ws2 = ws.with_fact(2);
        let sel = GoalSelector::default().select(&domain, &ws2, &ctx).unwrap();
        assert_eq!(sel.goal, g_b);

        // Raising the threshold hides low priorities.
        let only_high = GoalSelector {
            min_priority: 6.0,
            include_satisfied: false,
        };
        assert_eq!(only_high.select(&domain, &ws, &ctx).unwrap().goal, g_a);
        let only_very_high = GoalSelector {
            min_priority: 10.0,
            include_satisfied: false,
        };
        assert!(only_very_high.select(&domain, &ws, &ctx).is_none());

        // include_satisfied allows satisfied goals as candidates.
        let incl = GoalSelector {
            min_priority: 0.0,
            include_satisfied: true,
        };
        assert_eq!(incl.select(&domain, &ws2, &ctx).unwrap().goal, g_a);
    }
}
