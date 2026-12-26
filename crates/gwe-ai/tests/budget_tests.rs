//! Planning-budget and tier-cooldown tests for `BrainSet`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gwe_ai::{AgentBrain, BrainSet, PlanBudget, Tier};
use gwe_goap::demo::{synthetic_agent, synthetic_context, synthetic_domain};
use gwe_goap::sim::npc;
use gwe_goap::{
    ActionDef, Condition, Context, Domain, Effect, GoalDef, PlanLimits, WorldState,
};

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
// --- plan 58, Q1: ring over permanent slots and starvation -------------------

#[test]
fn count_budget_ring_serves_the_next_slot_when_the_queue_changes() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(3, Tier::Full);
    set.set_plan_budget(PlanBudget::per_tick(1));

    // Tick 0: all three are dirty; slot 0 is served and the cursor moves to 1.
    let r0 = set.plan_tick(&domain, &limits, 0);
    assert_eq!(r0.planned, 1);
    assert_eq!(r0.deferred, 2);
    assert!(!set.brain(0).unwrap().dirty);
    assert!(set.brain(1).unwrap().dirty && set.brain(2).unwrap().dirty);

    // Tick 1: the ready queue is [1, 2]. The old candidate-array cursor indexed
    // the shortened list and served slot 2; the slot ring serves slot 1.
    let r1 = set.plan_tick(&domain, &limits, 1);
    assert_eq!(r1.planned, 1);
    assert_eq!(r1.deferred, 1);
    assert!(
        !set.brain(1).unwrap().dirty,
        "slot 1 must be served next (the old cursor served slot 2)"
    );
    assert!(set.brain(2).unwrap().dirty);

    let r2 = set.plan_tick(&domain, &limits, 2);
    assert_eq!(r2.planned, 1);
    assert_eq!(r2.deferred, 0);
    assert!(!set.brain(2).unwrap().dirty);
}

#[test]
fn count_budget_slot_ring_does_not_starve_under_repeated_remark() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = synthetic_set(3, Tier::Full);
    set.set_plan_budget(PlanBudget::per_tick(1));

    // Tick 0 serves slot 0 (queue [0,1,2] -> 0).
    assert_eq!(set.plan_tick(&domain, &limits, 0).planned, 1);
    assert!(!set.brain(0).unwrap().dirty);
    // Tick 1 sees the changed queue [1,2]: the old code served slot 2 and then
    // kept cycling 0/2 while slot 1 stayed dirty forever.
    let mut slot1_served = false;
    for tick in 1..=40u64 {
        if tick >= 2 && tick % 2 == 0 {
            set.brain_mut(0).unwrap().mark_dirty();
            set.brain_mut(2).unwrap().mark_dirty();
        }
        let r = set.plan_tick(&domain, &limits, tick);
        assert_eq!(r.planned, 1, "tick {tick}");
        if !set.brain(1).unwrap().dirty {
            slot1_served = true;
            break;
        }
    }
    assert!(slot1_served, "slot 1 starved under the old cursor");
}

#[test]
fn closed_wave_is_served_in_ceil_n_over_b_ticks() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    for (n, b) in [(3usize, 1usize), (7, 3), (96, 32), (100, 10)] {
        let mut set = synthetic_set(n, Tier::Full);
        set.set_plan_budget(PlanBudget::per_tick(b));
        let expected_ticks = n.div_ceil(b);
        let mut planned_total = 0usize;
        for tick in 0..expected_ticks as u64 {
            let left = n - planned_total;
            let r = set.plan_tick(&domain, &limits, tick);
            assert_eq!(r.planned, b.min(left), "n={n} b={b} tick={tick}");
            assert!(r.planned <= b);
            assert_eq!(r.deferred, n - planned_total - r.planned);
            planned_total += r.planned;
        }
        assert_eq!(planned_total, n, "closed wave n={n} b={b}");
        for i in 0..n {
            assert!(!set.brain(i).unwrap().dirty, "n={n} b={b} slot {i}");
        }
        assert_eq!(set.plan_tick(&domain, &limits, expected_ticks as u64).planned, 0);
    }
}

// --- plan 58, Q2: goal selection only for admitted agents -------------------

static SELECT_CALLS: AtomicUsize = AtomicUsize::new(0);

fn counting_priority(_ws: &WorldState, _ctx: &Context) -> f32 {
    SELECT_CALLS.fetch_add(1, Ordering::Relaxed);
    1.0
}

fn counting_domain() -> Domain {
    let mut d = Domain::new();
    d.add_action(
        ActionDef::new("done")
            .pre(Condition::new().forbid(0))
            .eff(Effect::new().set(0))
            .cost(1.0),
    );
    d.add_goal(
        GoalDef::new("only")
            .condition(Condition::new().require(0))
            .priority_fn(counting_priority),
    );
    d
}

#[test]
fn goal_selection_runs_only_for_agents_admitted_by_the_budget() {
    SELECT_CALLS.store(0, Ordering::Relaxed);
    let domain = counting_domain();
    let limits = PlanLimits::default();
    let n = 1000usize;
    let b = 32usize;
    let mut set = BrainSet::with_capacity(n);
    for i in 0..n {
        set.push(
            AgentBrain::new(WorldState::new()),
            Tier::Full,
            Context::new(i as u64),
        );
    }
    set.set_plan_budget(PlanBudget::per_tick(b));

    let mut ticks = 0usize;
    while ticks < 200 && set.brains().iter().any(|brain| brain.dirty) {
        let r = set.plan_tick(&domain, &limits, ticks as u64);
        assert!(r.planned <= b, "tick {ticks}: planned {}", r.planned);
        ticks += 1;
    }
    assert_eq!(ticks, n.div_ceil(b));
    for i in 0..n {
        assert!(!set.brain(i).unwrap().dirty, "brain {i} not planned");
        assert!(set.brain(i).unwrap().has_plan());
    }
    let calls = SELECT_CALLS.load(Ordering::Relaxed);
    assert_eq!(
        calls, n,
        "goal selection must happen once per admitted agent, not for every dirty brain every tick"
    );
}

static SLOW_SELECT_CALLS: AtomicUsize = AtomicUsize::new(0);

fn slow_priority(_ws: &WorldState, _ctx: &Context) -> f32 {
    SLOW_SELECT_CALLS.fetch_add(1, Ordering::Relaxed);
    let until = Instant::now() + Duration::from_micros(500);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
    1.0
}

fn slow_domain() -> Domain {
    let mut d = Domain::new();
    d.add_action(
        ActionDef::new("done")
            .pre(Condition::new().forbid(0))
            .eff(Effect::new().set(0))
            .cost(1.0),
    );
    d.add_goal(
        GoalDef::new("only")
            .condition(Condition::new().require(0))
            .priority_fn(slow_priority),
    );
    d
}

#[test]
fn time_budget_counts_the_whole_phase_including_preparation() {
    SLOW_SELECT_CALLS.store(0, Ordering::Relaxed);
    let domain = slow_domain();
    let limits = PlanLimits::default();
    let n = 64usize;
    let chunk = 4usize;
    let mut set = BrainSet::with_capacity(n);
    for i in 0..n {
        set.push(
            AgentBrain::new(WorldState::new()),
            Tier::Full,
            Context::new(i as u64),
        );
    }
    set.set_plan_budget(PlanBudget {
        max_plans_per_tick: 0,
        time_budget_us: 100,
        chunk,
    });
    let report = set.plan_tick(&domain, &limits, 0);
    // The first chunk runs unconditionally, its preparation alone (4 x 500 us)
    // exceeds the 100 us deadline, so the phase must stop after that chunk.
    assert_eq!(report.planned, chunk);
    assert_eq!(SLOW_SELECT_CALLS.load(Ordering::Relaxed), chunk);
    assert_eq!(report.deferred, n - chunk);
    assert!(report.elapsed_ns >= 100_000);
    for i in chunk..n {
        assert!(set.brain(i).unwrap().dirty, "brain {i} must still be deferred");
    }
}

// --- plan 58, Q3: failed goal is rejected, selector regains control ---------

#[test]
fn failed_goal_is_rejected_and_selector_picks_an_enemy_when_it_appears() {
    let domain = npc::domain();
    let limits = PlanLimits::default();
    let mut set = BrainSet::with_capacity(1);
    // A script order `set_goal("combat")` in a world without an enemy.
    set.push(
        AgentBrain::with_goal(npc::ws(100.0), npc::GOAL_COMBAT),
        Tier::Full,
        Context::new(1),
    );

    let r0 = set.plan_tick(&domain, &limits, 0);
    assert_eq!(r0.planned, 1);
    assert_eq!(r0.failed, 1);
    assert_eq!(r0.solved, 0);
    {
        let brain = set.brain(0).unwrap();
        assert_eq!(brain.goal, None, "the impossible goal must be rejected");
        assert!(brain.plan.is_empty());
        assert!(!brain.dirty, "the rejected goal must not spin every tick");
    }

    // Idle guard of the host: 600 clean idle ticks trigger one replan, then the
    // goal selector chooses the normal alternative (patrol), not combat again.
    let mut idle = 1u32; // tick 0 commit observed the clean idle brain
    let mut patrol_tick = None;
    for tick in 1..=1200u64 {
        let r = set.plan_tick(&domain, &limits, tick);
        if r.planned > 0 {
            assert_eq!(
                set.brain(0).unwrap().goal,
                Some(npc::GOAL_PATROL),
                "tick {tick}: the selector must return to patrol, not retry combat"
            );
            assert_eq!(r.solved, 1);
            patrol_tick = Some(tick);
        }
        // Host idle guard runs in the commit phase, after planning.
        {
            let brain = set.brain(0).unwrap();
            if !brain.dirty && brain.goal.is_none() && brain.plan.is_empty() {
                idle += 1;
                if idle >= 600 {
                    idle = 0;
                    set.brain_mut(0).unwrap().mark_dirty();
                }
            } else {
                idle = 0;
            }
        }
    }
    assert_eq!(patrol_tick, Some(600));

    // The enemy appears at tick 1201: the selector now picks combat again.
    {
        let brain = set.brain_mut(0).unwrap();
        brain.ws.set_fact(npc::F_ALERT);
        brain.ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
        brain.goal = None;
        brain.mark_dirty();
    }
    let r = set.plan_tick(&domain, &limits, 1201);
    assert_eq!(r.planned, 1);
    assert_eq!(r.solved, 1);
    assert_eq!(r.failed, 0);
    assert_eq!(set.brain(0).unwrap().goal, Some(npc::GOAL_COMBAT));
    assert!(set.brain(0).unwrap().has_plan());
}
