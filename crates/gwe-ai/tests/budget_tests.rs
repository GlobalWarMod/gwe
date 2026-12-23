//! Planning-budget and tier-cooldown tests for `BrainSet`.

use gwe_ai::{AgentBrain, BrainSet, PlanBudget, Tier};
use gwe_goap::demo::{synthetic_agent, synthetic_context, synthetic_domain};
use gwe_goap::PlanLimits;

fn synthetic_set(n: usize, tier: Tier) -> BrainSet {
    let mut set = BrainSet::with_capacity(n);
    for i in 0..n as u64 {
        let (ws, goal) = synthetic_agent(i);
        set.push(AgentBrain::with_goal(ws, goal), tier, synthetic_context(i));
    }
    set
}

#[test]
fn count_budget_spreads_dirty_agents_over_ticks() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(100, Tier::Full);
    set.set_plan_budget(PlanBudget::per_tick(10));
    assert_eq!(set.plan_budget().max_plans_per_tick, 10);
    assert!(!set.plan_budget().is_unlimited());

    let mut planned_total = 0usize;
    for tick in 0..10u64 {
        let report = set.plan_tick(&domain, &limits, tick);
        assert!(
            report.planned <= 10,
            "tick {tick}: planned {} exceeds the budget",
            report.planned
        );
        assert_eq!(report.planned, 10, "tick {tick}: the budget should be used fully");
        assert_eq!(report.deferred, 100 - (tick as usize + 1) * 10);
        // Executing is driven by the host in this mode: nothing is executed here.
        assert_eq!(report.executed, 0);
        planned_total += report.planned;
    }
    assert_eq!(planned_total, 100);
    assert_eq!(set.plan_tick(&domain, &limits, 10).planned, 0, "nothing dirty is left");
    for i in 0..100 {
        assert!(!set.brain(i).unwrap().dirty, "brain {i} must be planned after 10 ticks");
    }
}

#[test]
fn budget_window_rotates_across_dirty_agents() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(30, Tier::Full);
    set.set_plan_budget(PlanBudget::per_tick(5));

    for tick in 0..6u64 {
        let report = set.plan_tick(&domain, &limits, tick);
        assert_eq!(report.planned, 5, "tick {tick}");
        assert_eq!(report.deferred, 30 - (tick as usize + 1) * 5);
    }
    for i in 0..30 {
        assert!(!set.brain(i).unwrap().dirty, "brain {i}");
    }
    // A single re-dirtied brain is planned on the next tick even though the
    // round-robin cursor points somewhere else in the (now short) candidate list.
    set.brain_mut(0).unwrap().mark_dirty();
    let report = set.plan_tick(&domain, &limits, 6);
    assert_eq!(report.planned, 1);
    assert!(!set.brain(0).unwrap().dirty);
}

#[test]
fn time_budget_plans_in_chunks() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(100, Tier::Full);
    set.set_plan_budget(PlanBudget {
        max_plans_per_tick: 0,
        time_budget_us: 1,
        chunk: 8,
    });

    let report = set.plan_tick(&domain, &limits, 0);
    assert!(report.planned >= 8, "at least one chunk must run: {}", report.planned);
    if report.planned < 100 {
        assert_eq!(report.planned % 8, 0, "chunks are submitted whole: {}", report.planned);
    }
    assert_eq!(report.planned + report.deferred, 100);

    // Whatever is left over is planned on the following ticks.
    let mut planned = report.planned;
    for tick in 1..100u64 {
        if planned == 100 {
            break;
        }
        planned += set.plan_tick(&domain, &limits, tick).planned;
    }
    assert_eq!(planned, 100, "all agents must be planned eventually");
}

#[test]
fn reduced_tier_is_gated_by_tick_counters() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = BrainSet::with_capacity(1);
    let (ws, goal) = synthetic_agent(0);
    set.push(AgentBrain::with_goal(ws, goal), Tier::Reduced, synthetic_context(0));
    assert_eq!(set.reduced_intervals(), (4, 2));

    let mut plan_ticks = Vec::new();
    for tick in 0..16u64 {
        set.brain_mut(0).unwrap().mark_dirty();
        let report = set.plan_tick(&domain, &limits, tick);
        if report.planned > 0 {
            plan_ticks.push(tick);
        }
    }
    assert_eq!(plan_ticks, vec![0, 4, 8, 12], "Reduced plans every 4 ticks");

    // Custom intervals are honoured as well.
    let mut set = BrainSet::with_capacity(1);
    let (ws, goal) = synthetic_agent(0);
    set.push(AgentBrain::with_goal(ws, goal), Tier::Reduced, synthetic_context(0));
    set.set_reduced_intervals(3, 1);
    assert_eq!(set.reduced_intervals(), (3, 1));
    let mut plan_ticks = Vec::new();
    for tick in 0..8u64 {
        set.brain_mut(0).unwrap().mark_dirty();
        if set.plan_tick(&domain, &limits, tick).planned > 0 {
            plan_ticks.push(tick);
        }
    }
    assert_eq!(plan_ticks, vec![0, 3, 6]);
}

#[test]
fn offline_agents_are_never_planned_or_executed() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(4, Tier::Offline);
    for tick in 0..200u64 {
        let report = set.tick_batch(&domain, &limits, tick);
        assert_eq!(report.planned, 0);
        assert_eq!(report.deferred, 0);
        assert_eq!(report.executed, 0);
        assert_eq!(report.batch.items, 0);
    }
    for i in 0..4 {
        let brain = set.brain(i).unwrap();
        assert!(brain.dirty, "offline brain {i} must stay untouched");
        assert_eq!(brain.step, 0);
        assert!(brain.plan.is_empty());
    }
}

#[test]
fn unlimited_budget_is_the_default_and_plans_everything_at_once() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(50, Tier::Full);
    assert!(set.plan_budget().is_unlimited());
    let report = set.tick_batch(&domain, &limits, 0);
    assert_eq!(report.planned, 50);
    assert_eq!(report.deferred, 0);
    assert_eq!(report.solved, 50);
}

#[test]
fn plan_tick_and_execute_tick_can_be_driven_separately() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(1, Tier::Full);

    let plan = set.plan_tick(&domain, &limits, 0);
    assert_eq!(plan.planned, 1);
    assert_eq!(plan.solved, 1);
    assert_eq!(plan.executed, 0, "plan_tick must not execute steps");
    assert_eq!(plan.reached, 0);
    let brain = set.brain(0).unwrap();
    assert!(brain.has_plan());
    assert_eq!(brain.step, 0);

    let exec = set.execute_tick(&domain, 0);
    assert_eq!(exec.executed, 1);
    assert_eq!(exec.planned, 0);
    assert_eq!(set.brain(0).unwrap().step, 1);
}