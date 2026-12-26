//! `gwe-goap` — data-oriented GOAP planning core for the GlobalWar Engine.
//!
//! The crate has no engine or ECS dependencies: it operates on a compact
//! copyable [`WorldState`], declarative [`ActionDef`]/[`GoalDef`] registrations
//! inside a [`Domain`], and a resumable forward A* [`Planner`].
//!
//! # Layers
//!
//! * [`WorldState`] — up to 256 boolean facts (`[u64; 4]`) and 16 numeric
//!   variables (`f32`), `Copy`, canonical hashing and [`WorldState::fingerprint`].
//! * [`Condition`] / [`Effect`] — bitmask preconditions with up to 4 numeric
//!   comparisons; effects with set/clear bits and up to 4 numeric ops.
//! * [`Domain`] — action/goal registry with an effect index
//!   ([`Domain::actions_writing_fact`], [`Domain::actions_writing_num`]).
//! * [`Planner`] — A* forward search with expansion/depth limits, time-sliced
//!   [`Planner::plan_step`] (resumable) and full [`Planner::plan`].
//! * [`plan_batch`] — deterministic parallel planning over many agents (rayon).
//! * [`GoalSelector`] — deterministic utility-based goal selection.
//! * [`simulate_plan`] / [`StubExecutor`] — reference executor applying effects.
//! * [`demo`] — synthetic benchmark domain and the "stalker" demo domain.
//! * [`sim`] — "npc" domain whose actions map to real simulation steps (walk to a point,
//!   fight, heal); used by the headless world-sim benchmark.
//!
//! # Example
//!
//! ```
//! use gwe_goap::{ActionDef, Condition, Context, Domain, Effect, GoalDef, PlanLimits, PlanResult, Planner, WorldState};
//!
//! let mut domain = Domain::new();
//! let get_key = domain.add_action(
//!     ActionDef::new("get_key")
//!         .pre(Condition::new().forbid(0))
//!         .eff(Effect::new().set(0))
//!         .cost(1.0),
//! );
//! let open_door = domain.add_action(
//!     ActionDef::new("open_door")
//!         .pre(Condition::new().require(0).forbid(1))
//!         .eff(Effect::new().set(1))
//!         .cost(1.0),
//! );
//! let goal = domain.add_goal(GoalDef::new("door_open").condition(Condition::new().require(1)));
//!
//! let mut planner = Planner::new();
//! let ws = WorldState::new();
//! let ctx = Context::default();
//! let result = planner.plan(&domain, &ws, &ctx, goal, &PlanLimits::default());
//! assert_eq!(result, PlanResult::Solved(vec![get_key, open_door]));
//! ```

pub mod demo;
pub mod domain;
pub mod exec;
pub mod planner;
pub mod registry;
pub mod sim;
pub mod state;

pub use domain::{
    select_goal, ActionDef, ActionId, Context, CostDef, CostFn, Domain, ExecutorKind,
    GoalCandidate, GoalDef, GoalId, GoalSelector, PriorityDef, PriorityFn, NO_ACTION,
};
pub use exec::{simulate_plan, ExecError, StubExecutor};
pub use planner::{
    heuristic, plan_batch, BatchItem, BatchOutput, BatchResult, BatchStats, PlanFailure,
    PlanLimits, PlanProgress, PlanResult, PlanStep, Planner, DEFAULT_MAX_DEPTH,
    DEFAULT_MAX_EXPANSIONS,
};
pub use state::{
    CmpOp, Condition, Effect, Fact, NumCond, NumEffect, NumOp, NumSlot, WorldState, FACT_WORDS,
    MAX_FACTS, MAX_NUM_CONDS, MAX_NUM_EFFECTS, MAX_NUM_VARS,
};
