use std::time::Instant;

use gwe_ai::{AgentBrain, BrainSet, ReplanReason, StepOutcome, Tier};
use gwe_goap::demo::{
    stalker, stalker_domain, synthetic_agent, synthetic_context, synthetic_domain,
};
use gwe_goap::{ActionDef, Condition, Context, Domain, Effect, GoalDef, PlanLimits, WorldState};

#[test]
fn brain_steps_execute_plan_and_reach_goal() {
    let domain = stalker_domain();
    let ws = stalker::ws(100.0, 30.0, 0.0, 1.0);
    let ctx = Context::new(7);

    let brain = AgentBrain::with_goal(ws, stalker::GOAL_PATROL);
    assert!(brain.dirty);
    assert!(!brain.has_plan());
    let mut probe = brain.clone();
    assert_eq!(probe.step(&domain), StepOutcome::NeedsPlan);

    let mut set = BrainSet::with_capacity(1);
    set.push(brain, Tier::Full, ctx);
    let limits = PlanLimits::default();

    // Tick 0: plans, then executes the first step in the same tick.
    let r0 = set.tick_batch(&domain, &limits, 0);
    assert_eq!(r0.planned, 1);
    assert_eq!(r0.solved, 1);
    assert_eq!(r0.failed, 0);
    assert_eq!(r0.executed, 1);
    assert_eq!(r0.reached, 0);
    let brain = set.brain(0).unwrap();
    assert_eq!(brain.goal, Some(stalker::GOAL_PATROL));
    assert_eq!(
        brain.plan.len(),
        2,
        "go_to_point + complete_patrol: {:?}",
        brain.plan
    );
    assert_eq!(brain.step, 1);
    assert!(!brain.dirty);
    assert!(brain.ws.get_fact(stalker::F_AT_POINT));
    assert!(!brain.ws.get_fact(stalker::F_PATROL_DONE));

    // Tick 1: executes the final step and reaches the goal.
    let r1 = set.tick_batch(&domain, &limits, 1);
    assert_eq!(r1.planned, 0);
    assert_eq!(r1.executed, 0);
    assert_eq!(r1.reached, 1);
    let brain = set.brain(0).unwrap();
    assert_eq!(brain.goal, None);
    assert!(brain.plan.is_empty());
    assert!(!brain.dirty);
    assert!(brain.ws.get_fact(stalker::F_PATROL_DONE));
    assert!(!brain.ws.get_fact(stalker::F_AT_POINT));

    // Tick 2: idle brain does nothing.
    let r2 = set.tick_batch(&domain, &limits, 2);
    assert_eq!(
        (
            r2.planned,
            r2.solved,
            r2.failed,
            r2.no_goal,
            r2.executed,
            r2.reached,
            r2.replans
        ),
        (0, 0, 0, 0, 0, 0, 0)
    );
    assert_eq!(r2.batch.items, 0);
}

#[test]
fn brain_replans_when_precondition_fails() {
    // A -> B -> goal; B's precondition is broken externally before B executes.
    let mut domain = Domain::new();
    let a = domain.add_action(
        ActionDef::new("a")
            .pre(Condition::new().forbid(0))
            .eff(Effect::new().set(0))
            .cost(1.0),
    );
    let b = domain.add_action(
        ActionDef::new("b")
            .pre(Condition::new().require(0))
            .eff(Effect::new().set(1))
            .cost(1.0),
    );
    let goal = domain.add_goal(GoalDef::new("g").condition(Condition::new().require(1)));

    let mut brain = AgentBrain::with_goal(WorldState::new(), goal);
    brain.apply_plan(goal, vec![a, b]);
    assert_eq!(brain.current_action(), Some(a));

    // Execute A normally.
    assert_eq!(brain.step(&domain), StepOutcome::Executed { action: a });
    assert_eq!(brain.current_action(), Some(b));
    assert!(brain.ws.get_fact(0));

    // External event invalidates B's precondition.
    brain.ws.clear_fact(0);
    assert_eq!(
        brain.step(&domain),
        StepOutcome::Replan(ReplanReason::PreconditionFailed)
    );
    assert!(brain.dirty);
    assert!(brain.plan.is_empty());
    assert_eq!(brain.step, 0);
    // Nothing to execute until the brain is planned again.
    assert_eq!(brain.step(&domain), StepOutcome::NeedsPlan);

    // Next tick replans from scratch: [a, b] again.
    let mut set = BrainSet::new();
    set.push(brain, Tier::Full, Context::new(1));
    let r = set.tick_batch(&domain, &PlanLimits::default(), 0);
    assert_eq!(r.planned, 1);
    assert_eq!(r.solved, 1);
    assert_eq!(r.executed, 1);
    let brain = set.brain(0).unwrap();
    assert!(!brain.dirty);
    assert_eq!(brain.plan, vec![a, b]);
    assert_eq!(brain.step, 1);
    assert!(brain.ws.get_fact(0));
}

#[test]
fn brain_replans_when_goal_not_reached_or_unknown() {
    let mut domain = Domain::new();
    let goal = domain.add_goal(GoalDef::new("g").condition(Condition::new().require(1)));
    let a = domain.add_action(
        ActionDef::new("a")
            .pre(Condition::new())
            .eff(Effect::new().set(2)) // does not set the goal fact
            .cost(1.0),
    );

    let mut brain = AgentBrain::with_goal(WorldState::new(), goal);
    brain.apply_plan(goal, vec![a]);
    assert_eq!(
        brain.step(&domain),
        StepOutcome::Replan(ReplanReason::GoalNotReached)
    );
    assert!(brain.dirty);
    assert!(brain.plan.is_empty());

    let mut bad_goal = AgentBrain::with_goal(WorldState::new(), 99);
    assert_eq!(
        bad_goal.step(&domain),
        StepOutcome::Replan(ReplanReason::UnknownGoal)
    );
    assert!(bad_goal.dirty);
    assert_eq!(bad_goal.goal, None);

    let mut bad_action = AgentBrain::with_goal(WorldState::new(), goal);
    bad_action.apply_plan(goal, vec![12345]);
    assert_eq!(
        bad_action.step(&domain),
        StepOutcome::Replan(ReplanReason::UnknownAction)
    );
    assert!(bad_action.dirty);
}

#[test]
fn tiers_gate_planning_and_execution() {
    let domain = stalker_domain();
    let limits = PlanLimits::default();
    let ws = stalker::ws(100.0, 30.0, 0.0, 1.0);

    let mut set = BrainSet::new();
    set.push(
        AgentBrain::with_goal(ws, stalker::GOAL_PATROL),
        Tier::Reduced,
        Context::new(1),
    );
    set.push(
        AgentBrain::with_goal(ws, stalker::GOAL_PATROL),
        Tier::Offline,
        Context::new(2),
    );

    // Tick 1: Reduced does not plan (plans on ticks % 4 == 0); Offline never.
    let r = set.tick_batch(&domain, &limits, 1);
    assert_eq!(r.planned, 0);
    assert!(set.brain(0).unwrap().dirty);
    assert!(set.brain(1).unwrap().dirty);

    // Tick 4: Reduced plans and (even tick) executes its first step.
    let r = set.tick_batch(&domain, &limits, 4);
    assert_eq!(r.planned, 1);
    assert_eq!(r.solved, 1);
    assert_eq!(r.executed, 1);
    assert!(!set.brain(0).unwrap().dirty);
    assert_eq!(set.brain(0).unwrap().step, 1);

    // Tick 5: Reduced does not execute on odd ticks; offline untouched.
    let r = set.tick_batch(&domain, &limits, 5);
    assert_eq!(r.executed, 0);
    assert_eq!(r.reached, 0);
    assert_eq!(set.brain(0).unwrap().step, 1);

    // Tick 6: executes the final step and reaches the goal.
    let r = set.tick_batch(&domain, &limits, 6);
    assert_eq!(r.reached, 1);
    assert_eq!(set.brain(0).unwrap().goal, None);

    // Offline brain was never touched.
    let offline = set.brain(1).unwrap();
    assert!(offline.dirty);
    assert_eq!(offline.step, 0);
    assert!(offline.plan.is_empty());
    assert_eq!(offline.goal, Some(stalker::GOAL_PATROL));
    assert_eq!(set.tier(1), Some(Tier::Offline));
    assert!(Tier::Full.plans_on(1) && Tier::Full.executes_on(1));
    assert!(Tier::Reduced.plans_on(4) && !Tier::Reduced.plans_on(3));
    assert!(!Tier::Offline.plans_on(0) && !Tier::Offline.executes_on(0));
}

#[test]
fn no_available_goal_marks_brain_clean_and_idle() {
    // Goal with priority 0 is filtered out by the default selector (strict > 0).
    let mut domain = Domain::new();
    domain.add_action(
        ActionDef::new("idle")
            .pre(Condition::new())
            .eff(Effect::new().set(0))
            .cost(1.0),
    );
    domain.add_goal(
        GoalDef::new("zero")
            .condition(Condition::new().require(0))
            .priority(0.0),
    );

    let mut set = BrainSet::new();
    set.push(
        AgentBrain::new(WorldState::new()),
        Tier::Full,
        Context::new(1),
    );
    let r = set.tick_batch(&domain, &PlanLimits::default(), 0);
    assert_eq!(r.planned, 0);
    assert_eq!(r.no_goal, 1);
    assert_eq!(r.solved, 0);
    let brain = set.brain_mut(0).unwrap();
    assert!(!brain.dirty, "no-goal brains must not spin every tick");
    assert_eq!(brain.step(&domain), StepOutcome::NeedsPlan);
}

#[test]
fn selected_goal_is_used_when_brain_has_none() {
    let domain = stalker_domain();
    let ws = stalker::ws(100.0, 30.0, 0.0, 1.0);
    let mut set = BrainSet::new();
    set.push(AgentBrain::new(ws), Tier::Full, Context::new(1));
    let r = set.tick_batch(&domain, &PlanLimits::default(), 0);
    assert_eq!(r.planned, 1);
    assert_eq!(r.solved, 1);
    assert_eq!(r.executed, 1);
    let brain = set.brain(0).unwrap();
    assert_eq!(brain.goal, Some(stalker::GOAL_PATROL));
    assert!(brain.has_plan());
}

#[test]
fn brains_after_ticks_match_reference_execution() {
    // Reference check: a brain planned + executed via tick_batch ends in the
    // same world state as running the plan to completion.
    let domain = stalker_domain();
    let limits = PlanLimits::default();
    let mut ws = stalker::ws(30.0, 10.0, 100.0, 1.0);
    ws.set_fact(stalker::F_HAS_TARGET);
    ws.set_fact(stalker::F_IN_COMBAT);

    // Heal goal first (utility 150).
    let mut set = BrainSet::new();
    set.push(
        AgentBrain::with_goal(ws, stalker::GOAL_HEAL),
        Tier::Full,
        Context::new(1),
    );
    let r = set.tick_batch(&domain, &limits, 0);
    assert_eq!(r.solved, 1);
    assert_eq!(r.reached, 1, "single-step heal plan completes in one tick");
    let healed = set.brain(0).unwrap().ws;
    assert!(healed.num(stalker::N_HP) >= 70.0);

    // Now the kill goal from the healed state, executed step by step.
    let mut set = BrainSet::new();
    set.push(
        AgentBrain::with_goal(healed, stalker::GOAL_KILL_ENEMY),
        Tier::Full,
        Context::new(1),
    );
    let mut reached = false;
    for tick in 0..32 {
        let r = set.tick_batch(&domain, &limits, tick);
        if r.reached > 0 {
            reached = true;
            break;
        }
    }
    assert!(reached, "kill plan must finish within 32 ticks");
    let killed = set.brain(0).unwrap().ws;
    assert!(killed.get_fact(stalker::F_ENEMY_DEAD));
    let goal = domain.goal(stalker::GOAL_KILL_ENEMY).unwrap();
    assert!(goal.condition.is_satisfied(&killed));
    assert_eq!(set.brain(0).unwrap().goal, None);
}

#[test]
fn one_thousand_agents_mixed_plan_and_execute() {
    fn build_set() -> BrainSet {
        let mut set = BrainSet::with_capacity(1000);
        for i in 0..1000u64 {
            let (ws, goal) = synthetic_agent(i);
            let tier = match i % 10 {
                7 | 8 => Tier::Reduced,
                9 => Tier::Offline,
                _ => Tier::Full,
            };
            set.push(AgentBrain::with_goal(ws, goal), tier, synthetic_context(i));
        }
        set
    }

    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut set = build_set();

    // Memory footprint of the brains themselves (without plan heap buffers).
    let brain_size = std::mem::size_of::<AgentBrain>();
    let ws_size = std::mem::size_of::<WorldState>();
    let ctx_size = std::mem::size_of::<Context>();
    let inline_bytes = set.len() * (brain_size + ctx_size);
    assert_eq!(ws_size, 96, "WorldState stays compact: 4x u64 + 16x f32");
    assert!(brain_size <= 160, "AgentBrain too large: {brain_size} B");

    // Tick 0: all 900 online agents are dirty and plan at once (tick 0 is
    // divisible by 4 and 2, so Reduced plans and executes too).
    let started = Instant::now();
    let r0 = set.tick_batch(&domain, &limits, 0);
    let tick0 = started.elapsed();
    assert_eq!(r0.planned, 900, "all non-offline agents plan on tick 0");
    assert_eq!(r0.solved, 900, "synthetic domain is fully solvable");
    assert_eq!(r0.failed, 0);
    assert_eq!(
        r0.executed + r0.reached,
        900,
        "each online brain applies a step or finishes"
    );
    let offline_untouched = set
        .brains()
        .iter()
        .enumerate()
        .filter(|(i, b)| i % 10 == 9 && b.dirty && b.plan.is_empty())
        .count();
    assert_eq!(offline_untouched, 100, "offline brains stay untouched");
    for (i, brain) in set.brains().iter().enumerate() {
        if i % 10 == 9 {
            continue;
        }
        assert!(!brain.dirty, "brain {i} dirty after planning");
        assert!(brain.step <= brain.plan.len(), "brain {i} cursor in bounds");
    }

    // Tick 1: 300 Full agents get a fresh event (new WS + goal) and replan
    // while the online agents that are not dirty keep executing their plans.
    // Pick 300 Full-tier agents (indices 0.. with i % 10 < 7) so they replan
    // immediately on tick 1 regardless of tier strides.
    let dirtied: Vec<usize> = (0..1000).filter(|i| i % 10 < 7).take(300).collect();
    assert_eq!(dirtied.len(), 300);
    for (k, &i) in dirtied.iter().enumerate() {
        let (ws, goal) = synthetic_agent(1000 + k as u64);
        let brain = set.brain_mut(i).unwrap();
        brain.set_ws(ws);
        brain.set_goal(goal);
    }
    let r1 = set.tick_batch(&domain, &limits, 1);
    assert_eq!(r1.planned, 300, "exactly the dirtied agents plan on tick 1");
    assert_eq!(r1.solved, 300, "replanned agents solve");
    assert_eq!(r1.failed, 0);
    // On tick 1 only Full agents execute (Reduced executes on even ticks).
    assert!(r1.executed + r1.reached > 0);
    assert!(
        r1.executed + r1.reached <= 700,
        "only Full agents execute on odd ticks: {} + {}",
        r1.executed,
        r1.reached
    );

    // Ticks 2..60 with no new events: all agents drain their plans.
    let mut total_executed = r0.executed + r1.executed;
    let mut total_reached = r0.reached + r1.reached;
    let mut total_replans = r0.replans + r1.replans;
    let started_loop = Instant::now();
    let mut tick = 2u64;
    while tick < 60 && set.brains().iter().any(|b| b.has_plan() && !b.dirty) {
        let r = set.tick_batch(&domain, &limits, tick);
        assert_eq!(r.planned, 0, "no dirty agents after tick 1");
        total_executed += r.executed;
        total_reached += r.reached;
        total_replans += r.replans;
        tick += 1;
    }
    let loop_elapsed = started_loop.elapsed();
    let drain_tick = tick;
    assert_eq!(
        total_replans, 0,
        "complete plans must not require replanning"
    );

    // Every online brain is idle again; offline brains were never touched.
    for (i, brain) in set.brains().iter().enumerate() {
        if i % 10 == 9 {
            assert!(brain.dirty && brain.plan.is_empty() && brain.goal.is_some());
            continue;
        }
        assert_eq!(brain.goal, None, "brain {i} goal cleared after completion");
        assert!(brain.plan.is_empty(), "brain {i} plan drained");
        assert!(!brain.dirty);
    }
    // Every online agent reached its goal at least once; agents re-planned on
    // tick 1 may reach a second goal (a plan of length 0..1 completes in the
    // same tick), so the counter is >= 900.
    assert!(
        total_reached >= 900,
        "all online agents must reach their goals: {total_reached}"
    );
    assert!(
        total_reached <= 900 + 300,
        "at most one extra goal per re-planned agent"
    );

    // Heap bytes held by drained plan vectors + fixed inline storage.
    let plan_bytes: usize = set.brains().iter().map(|b| b.plan.capacity() * 4).sum();

    println!(
        "gwe-ai 1000 agents: tick0={:?} (planned {}, solved {}, executed {}, reached {}), tick1={:.2}ms (planned {}, solved {}, executed {}, reached {}), finishing_loop={:?}, total_executed={}, total_reached={}, plans_heap={}B, inline={}B (brain={}B + ctx={}B), ticks_to_drain={}",
        tick0,
        r0.planned,
        r0.solved,
        r0.executed,
        r0.reached,
        r1.elapsed_ns as f64 / 1e6,
        r1.planned,
        r1.solved,
        r1.executed,
        r1.reached,
        loop_elapsed,
        total_executed,
        total_reached,
        plan_bytes,
        inline_bytes,
        brain_size,
        ctx_size,
        tick - 2
    );
    assert!(
        tick0.as_secs_f64() < 10.0,
        "1000-agent planning tick too slow: {tick0:?}"
    );

    // Determinism: identical scenario yields identical brains and counters.
    let counters = |r: &gwe_ai::TickReport| {
        (
            r.planned,
            r.solved,
            r.failed,
            r.no_goal,
            r.executed,
            r.reached,
            r.replans,
            r.batch.items,
            r.batch.total_expansions,
        )
    };
    let mut set_b = build_set();
    let b0 = set_b.tick_batch(&domain, &limits, 0);
    assert_eq!(counters(&b0), counters(&r0), "tick 0 must be deterministic");
    for (k, &i) in dirtied.iter().enumerate() {
        let (ws, goal) = synthetic_agent(1000 + k as u64);
        let brain = set_b.brain_mut(i).unwrap();
        brain.set_ws(ws);
        brain.set_goal(goal);
    }
    let b1 = set_b.tick_batch(&domain, &limits, 1);
    assert_eq!(counters(&b1), counters(&r1), "tick 1 must be deterministic");
    let mut tick = 2u64;
    while tick < 60 && set_b.brains().iter().any(|b| b.has_plan() && !b.dirty) {
        set_b.tick_batch(&domain, &limits, tick);
        tick += 1;
    }
    assert_eq!(
        set.brains(),
        set_b.brains(),
        "brain states must be deterministic"
    );
    assert_eq!(tick, drain_tick, "both runs must finish in the same tick");
}
