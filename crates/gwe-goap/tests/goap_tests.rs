use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use gwe_goap::demo::{
    stalker, stalker_domain, synthetic, synthetic_agent, synthetic_context, synthetic_domain,
};
use gwe_goap::{
    plan_batch, select_goal, simulate_plan, ActionDef, ActionId, BatchItem, Condition, Context,
    Domain, Effect, ExecError, ExecutorKind, GoalDef, GoalId, PlanFailure, PlanLimits, PlanResult,
    PlanStep, Planner, StubExecutor, WorldState,
};

/// Chain domain: fact `0` is set in the start state; `len` unit actions set
/// facts `1..=len` in order; goal 0 requires fact `len`.
fn chain_domain(len: u8) -> Domain {
    let mut d = Domain::new();
    for i in 0..len {
        d.add_action(
            ActionDef::new(format!("step_{i}"))
                .pre(Condition::new().require(i))
                .eff(Effect::new().set(i + 1))
                .cost(1.0),
        );
    }
    d.add_goal(GoalDef::new("chain_end").condition(Condition::new().require(len)));
    d
}

fn plan_full(
    domain: &Domain,
    ws: &WorldState,
    ctx: &Context,
    goal: GoalId,
    limits: &PlanLimits,
) -> PlanResult {
    Planner::new().plan(domain, ws, ctx, goal, limits)
}

/// Time-sliced planning with a fixed node budget per call.
fn plan_sliced(
    domain: &Domain,
    ws: &WorldState,
    ctx: &Context,
    goal: GoalId,
    limits: &PlanLimits,
    budget: u32,
) -> (PlanStep, usize) {
    let mut planner = Planner::new();
    let mut partials = 0;
    for _ in 0..1_000_000 {
        match planner.plan_step(domain, ws, ctx, goal, limits, budget) {
            PlanStep::Partial(_) => partials += 1,
            other => return (other, partials),
        }
    }
    panic!("time-sliced planning did not terminate");
}

fn step_matches_result(step: &PlanStep, result: &PlanResult) -> bool {
    match (step, result) {
        (PlanStep::Solved(a), PlanResult::Solved(b)) => a == b,
        (PlanStep::Failed(a), PlanResult::Failed(b)) => a == b,
        _ => false,
    }
}

#[test]
fn chain_plans_and_limits_are_respected() {
    let domain = chain_domain(4);
    let ws = WorldState::new().with_fact(0);
    let ctx = Context::default();
    let limits = PlanLimits::default();

    let mut planner = Planner::new();
    let result = planner.plan(&domain, &ws, &ctx, 0, &limits);
    assert_eq!(result, PlanResult::Solved(vec![0, 1, 2, 3]));
    // Four chain actions plus popping the final goal node.
    assert_eq!(planner.expansions(), 5);

    // Start state already satisfies the goal: empty plan, no expansions.
    let done = WorldState::new().with_fact(4);
    let result = planner.plan(&domain, &done, &ctx, 0, &limits);
    assert_eq!(result, PlanResult::Solved(Vec::new()));
    assert_eq!(planner.expansions(), 0);

    // Depth limit cuts the chain before the goal.
    let shallow = PlanLimits::default().max_depth(2);
    let mut planner = Planner::new();
    assert_eq!(
        planner.plan(&domain, &ws, &ctx, 0, &shallow),
        PlanResult::Failed(PlanFailure::DepthLimit)
    );
    assert!(planner.expansions() <= 3);

    // Expansion limit stops the search and is honoured exactly.
    let tight = PlanLimits::default().max_expansions(2);
    let mut planner = Planner::new();
    assert_eq!(
        planner.plan(&domain, &ws, &ctx, 0, &tight),
        PlanResult::Failed(PlanFailure::ExpansionLimit)
    );
    assert_eq!(planner.expansions(), 2);

    let zero = PlanLimits::default().max_expansions(0);
    let mut planner = Planner::new();
    assert_eq!(
        planner.plan(&domain, &ws, &ctx, 0, &zero),
        PlanResult::Failed(PlanFailure::ExpansionLimit)
    );
    assert_eq!(planner.expansions(), 0);

    // Unknown goal id is reported, not panicked.
    let mut planner = Planner::new();
    assert_eq!(
        planner.plan(&domain, &ws, &ctx, 7, &limits),
        PlanResult::Failed(PlanFailure::UnknownGoal)
    );
}

#[test]
fn unreachable_goal_fails() {
    let mut domain = chain_domain(2);
    // Goal requiring a fact no action ever sets (fact 40).
    let goal = domain.add_goal(GoalDef::new("impossible").condition(Condition::new().require(40)));
    let ws = WorldState::new().with_fact(0);
    let result = plan_full(
        &domain,
        &ws,
        &Context::default(),
        goal,
        &PlanLimits::default(),
    );
    assert_eq!(result, PlanResult::Failed(PlanFailure::Unreachable));
}

#[test]
fn zero_budget_returns_partial_without_work() {
    let domain = chain_domain(4);
    let ws = WorldState::new().with_fact(0);
    let ctx = Context::default();
    let limits = PlanLimits::default();
    let mut planner = Planner::new();
    match planner.plan_step(&domain, &ws, &ctx, 0, &limits, 0) {
        PlanStep::Partial(p) => {
            assert_eq!(p.expansions, 0);
            assert_eq!(p.generated, 0);
            assert_eq!(p.open_nodes, 1);
        }
        other => panic!("expected Partial, got {other:?}"),
    }
    assert!(planner.is_active());
    assert_eq!(
        planner.plan(&domain, &ws, &ctx, 0, &limits),
        PlanResult::Solved(vec![0, 1, 2, 3])
    );
    assert!(!planner.is_active());
}

#[test]
fn time_sliced_planning_matches_full_search() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut total_partials_b1 = 0usize;
    let mut compared = 0usize;

    for seed in 0..60u64 {
        let (ws, goal) = synthetic_agent(seed);
        let ctx = synthetic_context(seed);
        let full = plan_full(&domain, &ws, &ctx, goal, &limits);
        for budget in [1u32, 3, 7] {
            let (step, partials) = plan_sliced(&domain, &ws, &ctx, goal, &limits, budget);
            assert!(
                step_matches_result(&step, &full),
                "seed {seed} budget {budget}: sliced {step:?} != full {full:?}"
            );
            if budget == 1 {
                total_partials_b1 += partials;
            }
            compared += 1;
        }
    }
    assert!(compared > 0);
    assert!(
        total_partials_b1 > 0,
        "budget=1 should yield intermediate Partial results"
    );

    // Same check on the stalker demo domain scenarios.
    let sdomain = stalker_domain();
    let mut ws = stalker::ws(100.0, 30.0, 100.0, 1.0);
    ws.set_fact(stalker::F_HAS_TARGET);
    for goal in 0..stalker::GOAL_COUNT as GoalId {
        let ctx = Context::new(1);
        let full = plan_full(&sdomain, &ws, &ctx, goal, &limits);
        let (step, _) = plan_sliced(&sdomain, &ws, &ctx, goal, &limits, 1);
        assert!(
            step_matches_result(&step, &full),
            "stalker goal {goal}: {step:?} vs {full:?}"
        );
    }
}

#[test]
fn batch_parallel_is_deterministic_and_matches_sequential() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let n = 256u64;
    // Scrambled input order, unique ids 0..n.
    let items: Vec<BatchItem> = (0..n)
        .map(|i| (i * 97 + 13) % n)
        .map(|id| {
            let (ws, goal) = synthetic_agent(id);
            BatchItem {
                id,
                ws,
                ctx: synthetic_context(id),
                goal,
            }
        })
        .collect();

    let started = Instant::now();
    let out_mt_a = plan_batch(&domain, &items, &limits);
    let mt_elapsed = started.elapsed();
    let out_mt_b = plan_batch(&domain, &items, &limits);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let out_st = pool.install(|| plan_batch(&domain, &items, &limits));

    assert_eq!(
        out_mt_a.results, out_mt_b.results,
        "parallel batches must be reproducible"
    );
    assert_eq!(
        out_mt_a.results, out_st.results,
        "1-thread and N-thread batches must agree"
    );
    assert_eq!(out_mt_a.stats.solved, out_st.stats.solved);
    assert_eq!(out_mt_a.stats.failed, out_st.stats.failed);
    assert_eq!(
        out_mt_a.stats.total_expansions,
        out_st.stats.total_expansions
    );
    assert_eq!(out_mt_a.stats.items, n as usize);
    assert!(out_mt_a.stats.solved + out_mt_a.stats.failed == n as usize);

    // Results are sorted by input id.
    let ids: Vec<u64> = out_mt_a.results.iter().map(|r| r.id).collect();
    let expected: Vec<u64> = (0..n).collect();
    assert_eq!(ids, expected);

    // Every batch result equals a sequential per-agent Planner run.
    let mut planner = Planner::new();
    for item in &items {
        let pos = item.id as usize;
        let r = &out_mt_a.results[pos];
        assert_eq!(r.id, item.id);
        assert_eq!(r.goal, item.goal);
        let seq = planner.plan(&domain, &item.ws, &item.ctx, item.goal, &limits);
        assert_eq!(r.result, seq);
        assert_eq!(r.expansions, planner.expansions());
    }

    // Each and every solved plan is executable and reaches its goal.
    for r in &out_mt_a.results {
        if let PlanResult::Solved(plan) = &r.result {
            let item = items.iter().find(|it| it.id == r.id).unwrap();
            let end = simulate_plan(&domain, &item.ws, plan).expect("solved plan executes");
            assert!(domain.goal(r.goal).unwrap().condition.is_satisfied(&end));
        }
    }

    eprintln!(
        "batch test: {} items, solved {}, failed {}, expansions {}, mt={:?}",
        n,
        out_mt_a.stats.solved,
        out_mt_a.stats.failed,
        out_mt_a.stats.total_expansions,
        mt_elapsed
    );
}

#[test]
fn synthetic_domain_plans_are_valid() {
    let domain = synthetic_domain();
    let limits = PlanLimits::default();
    let mut planner = Planner::new();
    let mut solved = 0usize;
    let mut failed = 0usize;
    let mut limit_failures = 0usize;

    for seed in 0..200u64 {
        let (ws, goal) = synthetic_agent(seed);
        let ctx = synthetic_context(seed);
        match planner.plan(&domain, &ws, &ctx, goal, &limits) {
            PlanResult::Solved(plan) => {
                solved += 1;
                let end = simulate_plan(&domain, &ws, &plan)
                    .unwrap_or_else(|e| panic!("seed {seed}: solved plan not executable: {e:?}"));
                assert!(
                    domain.goal(goal).unwrap().condition.is_satisfied(&end),
                    "seed {seed}: plan did not reach goal {goal} (plan {plan:?})"
                );
            }
            PlanResult::Failed(reason) => {
                eprintln!("  failed seed {seed} goal {goal}: {reason:?} (hp {}, ammo {}, energy {}, medkits {})", ws.num(synthetic::N_HP), ws.num(synthetic::N_AMMO), ws.num(synthetic::N_ENERGY), ws.num(synthetic::N_MEDKITS));
                failed += 1;
                match reason {
                    PlanFailure::Unreachable => {}
                    PlanFailure::ExpansionLimit => {
                        limit_failures += 1;
                        assert_eq!(
                            planner.expansions(),
                            limits.max_expansions,
                            "seed {seed}: expansion limit must be honoured exactly"
                        );
                    }
                    other => panic!("seed {seed}: unexpected failure {other:?}"),
                }
            }
        }
    }
    eprintln!("synthetic 200: solved {solved}, failed {failed}, limit_failures {limit_failures}");
    assert!(
        solved >= 190,
        "expected almost all synthetic goals to be solvable, got {solved}/200"
    );
    assert_eq!(
        failed, limit_failures,
        "only expansion-limit failures are allowed"
    );
}

// ---- optimality against brute-force BFS on a small unit-cost domain ----

fn optimality_domain() -> Domain {
    let mut d = Domain::new();
    let add = |d: &mut Domain, name: &str, pre: Condition, eff: Effect| {
        d.add_action(ActionDef::new(name).pre(pre).eff(eff).cost(1.0));
    };
    add(&mut d, "get_1", Condition::new(), Effect::new().set(1));
    add(
        &mut d,
        "get_2",
        Condition::new().require(1),
        Effect::new().set(2),
    );
    add(
        &mut d,
        "get_3",
        Condition::new().require(1),
        Effect::new().set(3),
    );
    add(
        &mut d,
        "get_4_slow",
        Condition::new().require(2).require(3),
        Effect::new().set(4),
    );
    add(
        &mut d,
        "consume_4",
        Condition::new().require(4),
        Effect::new().clear(4).set(5),
    );
    add(
        &mut d,
        "get_4_fast",
        Condition::new().require(1),
        Effect::new().set(4),
    );
    add(
        &mut d,
        "drop_2",
        Condition::new().require(2),
        Effect::new().clear(2),
    );
    add(
        &mut d,
        "drop_1",
        Condition::new().require(3),
        Effect::new().clear(1),
    );
    add(
        &mut d,
        "get_6",
        Condition::new().require(5),
        Effect::new().set(6),
    );
    add(
        &mut d,
        "get_7",
        Condition::new().require(4),
        Effect::new().set(7),
    );

    d.add_goal(GoalDef::new("g_five").condition(Condition::new().require(5)));
    d.add_goal(GoalDef::new("g_six").condition(Condition::new().require(6)));
    d.add_goal(GoalDef::new("g_two_four").condition(Condition::new().require(2).require(4)));
    d.add_goal(
        GoalDef::new("g_three_five_seven")
            .condition(Condition::new().require(3).require(5).require(7)),
    );
    d.add_goal(GoalDef::new("g_four_without_one").condition(Condition::new().require(4).forbid(1)));
    d.add_goal(GoalDef::new("g_six_three").condition(Condition::new().require(6).require(3)));
    d
}

/// Independent brute-force BFS (unit-cost) over all reachable states.
fn brute_force_optimal(domain: &Domain, start: &WorldState, goal: GoalId) -> Option<u32> {
    let cond = &domain.goal(goal).expect("goal exists").condition;
    for a in domain.actions() {
        assert_eq!(
            a.eval_cost(start, &Context::default()),
            1.0,
            "brute force assumes unit costs"
        );
    }
    if cond.is_satisfied(start) {
        return Some(0);
    }
    let mut dist: HashMap<WorldState, u32> = HashMap::new();
    let mut queue = VecDeque::new();
    dist.insert(*start, 0);
    queue.push_back(*start);
    while let Some(state) = queue.pop_front() {
        let d = dist[&state];
        for a in domain.actions() {
            if !a.precondition.is_satisfied(&state) {
                continue;
            }
            let next = a.effect.apply_copy(&state);
            if dist.contains_key(&next) {
                continue;
            }
            let nd = d + 1;
            if cond.is_satisfied(&next) {
                return Some(nd);
            }
            dist.insert(next, nd);
            queue.push_back(next);
        }
    }
    None
}

fn plan_cost(domain: &Domain, start: &WorldState, plan: &[ActionId], ctx: &Context) -> f32 {
    let mut ws = *start;
    let mut total = 0.0;
    for &id in plan {
        let a = domain.action(id).unwrap();
        assert!(a.precondition.is_satisfied(&ws));
        total += a.eval_cost(&ws, ctx);
        a.effect.apply(&mut ws);
    }
    total
}

#[test]
fn optimality_matches_brute_force_on_small_domain() {
    let domain = optimality_domain();
    let ctx = Context::default();
    let limits = PlanLimits::default();
    let starts = [
        WorldState::new(),
        WorldState::new().with_fact(1),
        WorldState::new().with_fact(4),
    ];

    let mut planner = Planner::new();
    for start in &starts {
        for goal in 0..domain.goals().len() as GoalId {
            let expected = brute_force_optimal(&domain, start, goal);
            let result = planner.plan(&domain, start, &ctx, goal, &limits);
            match (&result, expected) {
                (PlanResult::Solved(plan), Some(opt)) => {
                    let cost = plan_cost(&domain, start, plan, &ctx);
                    assert!(
                        (cost - opt as f32).abs() < 1e-4,
                        "goal {goal}: A* cost {cost} != optimal {opt} (plan {plan:?})"
                    );
                    let end = simulate_plan(&domain, start, plan).unwrap();
                    assert!(domain.goal(goal).unwrap().condition.is_satisfied(&end));
                }
                (PlanResult::Failed(reason), None) => {
                    assert_eq!(*reason, PlanFailure::Unreachable);
                }
                (result, expected) => {
                    panic!("goal {goal}: mismatch A*={result:?} brute={expected:?}")
                }
            }

            // Weight 0 = uniform cost (Dijkstra): optimal for any non-negative cost.
            let ucs = PlanLimits::default().heuristic_weight(0.0);
            let result = planner.plan(&domain, start, &ctx, goal, &ucs);
            match (result, expected) {
                (PlanResult::Solved(plan), Some(opt)) => {
                    assert_eq!(plan_cost(&domain, start, &plan, &ctx), opt as f32);
                }
                (PlanResult::Failed(PlanFailure::Unreachable), None) => {}
                (result, expected) => {
                    panic!("goal {goal}: UCS mismatch {result:?} brute={expected:?}")
                }
            }
        }
    }
}

// ---- stalker demo scenarios ----

fn stalker_plan(domain: &Domain, ws: &WorldState) -> (GoalId, Vec<ActionId>, WorldState) {
    let ctx = Context::new(1);
    let candidate = select_goal(domain, ws, &ctx).expect("a goal must be selected");
    let plan = match plan_full(domain, ws, &ctx, candidate.goal, &PlanLimits::default()) {
        PlanResult::Solved(plan) => plan,
        other => panic!("stalker goal {} failed: {other:?}", candidate.goal),
    };
    let end = simulate_plan(domain, ws, &plan).expect("stalker plan must execute");
    assert!(
        domain
            .goal(candidate.goal)
            .unwrap()
            .condition
            .is_satisfied(&end),
        "stalker goal {} not reached by plan {plan:?}",
        candidate.goal
    );
    (candidate.goal, plan, end)
}

#[test]
fn stalker_patrol_scenario() {
    let domain = stalker_domain();
    let ws = stalker::ws(100.0, 30.0, 0.0, 1.0);
    let ctx = Context::new(1);

    let selected = select_goal(&domain, &ws, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_PATROL);

    let (goal, plan, end) = stalker_plan(&domain, &ws);
    assert_eq!(goal, stalker::GOAL_PATROL);
    assert!(plan.contains(&stalker::ACT_GO_TO_POINT));
    assert!(plan.contains(&stalker::ACT_COMPLETE_PATROL));
    assert!(end.get_fact(stalker::F_PATROL_DONE));
    assert!(!end.get_fact(stalker::F_AT_POINT));
}

#[test]
fn stalker_combat_cover_reload_finish_and_resume() {
    let domain = stalker_domain();
    let ctx = Context::new(1);

    // Detected enemy, healthy, plenty of ammo.
    let mut ws = stalker::ws(100.0, 30.0, 100.0, 1.0);
    ws.set_fact(stalker::F_HAS_TARGET);
    let selected = select_goal(&domain, &ws, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_KILL_ENEMY);

    let (_, plan, after_kill) = stalker_plan(&domain, &ws);
    assert!(plan.contains(&stalker::ACT_ENTER_COMBAT), "plan {plan:?}");
    assert!(
        plan.contains(&stalker::ACT_TAKE_COVER),
        "shooting from cover is cheaper: {plan:?}"
    );
    assert_eq!(
        plan.iter()
            .filter(|&&a| a == stalker::ACT_SHOOT_ENEMY)
            .count(),
        3,
        "100 hp enemy needs three 34-damage hits: {plan:?}"
    );
    assert_eq!(*plan.last().unwrap(), stalker::ACT_FINISH_ENEMY);
    assert!(after_kill.get_fact(stalker::F_ENEMY_DEAD));
    assert!(!after_kill.get_fact(stalker::F_IN_COMBAT));
    assert!(!after_kill.get_fact(stalker::F_HAS_TARGET));
    assert!(after_kill.num(stalker::N_AMMO) <= 15.0, "ammo was consumed");

    // After the fight the selector picks patrol; the plan resumes the patrol.
    let selected = select_goal(&domain, &after_kill, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_PATROL);
    let (_, plan, after_resume) = stalker_plan(&domain, &after_kill);
    assert_eq!(plan, vec![stalker::ACT_RESUME_PATROL]);
    assert!(after_resume.get_fact(stalker::F_PATROL_DONE));
    assert!(!after_resume.get_fact(stalker::F_ENEMY_DEAD));
}

#[test]
fn stalker_wounded_in_combat_heals_then_kills_with_reload() {
    let domain = stalker_domain();
    let ctx = Context::new(2);

    // Low hp, low ammo, in the middle of a fight.
    let mut ws = stalker::ws(30.0, 10.0, 100.0, 1.0);
    ws.set_fact(stalker::F_HAS_TARGET);
    ws.set_fact(stalker::F_IN_COMBAT);

    // Heal has the highest utility.
    let selected = select_goal(&domain, &ws, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_HEAL);
    let (_, heal_plan, healed) = stalker_plan(&domain, &ws);
    assert_eq!(heal_plan, vec![stalker::ACT_HEAL]);
    assert!(healed.num(stalker::N_HP) >= 70.0);
    assert_eq!(healed.num(stalker::N_MEDKITS), 0.0);

    // Now kill the enemy: ammo 10 is not enough for three shots, so a reload is needed.
    let selected = select_goal(&domain, &healed, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_KILL_ENEMY);
    let (_, plan, after_kill) = stalker_plan(&domain, &healed);
    assert!(plan.contains(&stalker::ACT_RELOAD), "plan {plan:?}");
    assert_eq!(
        plan.iter()
            .filter(|&&a| a == stalker::ACT_SHOOT_ENEMY)
            .count(),
        3,
        "plan {plan:?}"
    );
    assert_eq!(*plan.last().unwrap(), stalker::ACT_FINISH_ENEMY);
    assert!(after_kill.get_fact(stalker::F_ENEMY_DEAD));
}

#[test]
fn stalker_cover_goal_when_hurt_in_combat() {
    let domain = stalker_domain();
    let ctx = Context::new(3);
    // Hurt without a target: heal wins (150) over patrol (10); no goal is None here.
    let selected = select_goal(&domain, &stalker::ws(30.0, 30.0, 100.0, 0.0), &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_HEAL);
    // Hurt in combat without medkits: cover (120) wins over kill (100).

    let mut ws = stalker::ws(50.0, 30.0, 100.0, 0.0);
    ws.set_fact(stalker::F_HAS_TARGET);
    ws.set_fact(stalker::F_IN_COMBAT);
    let selected = select_goal(&domain, &ws, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_TAKE_COVER);
    let (_, plan, end) = stalker_plan(&domain, &ws);
    assert_eq!(plan, vec![stalker::ACT_TAKE_COVER]);
    assert!(end.get_fact(stalker::F_IN_COVER));
}

#[test]
fn stalker_unreachable_heal_fails() {
    let domain = stalker_domain();
    let ws = stalker::ws(30.0, 30.0, 0.0, 0.0);
    let ctx = Context::new(4);
    let selected = select_goal(&domain, &ws, &ctx).unwrap();
    assert_eq!(selected.goal, stalker::GOAL_HEAL);
    let result = plan_full(
        &domain,
        &ws,
        &ctx,
        stalker::GOAL_HEAL,
        &PlanLimits::default(),
    );
    assert_eq!(result, PlanResult::Failed(PlanFailure::Unreachable));
}

#[test]
fn stub_executor_applies_effects_and_logs_scripted_actions() {
    let mut domain = Domain::new();
    let native = domain.add_action(
        ActionDef::new("native_prep")
            .pre(Condition::new().forbid(0))
            .eff(Effect::new().set(0))
            .cost(1.0),
    );
    let scripted = domain.add_action(
        ActionDef::new("scripted_use")
            .pre(Condition::new().require(0))
            .eff(Effect::new().set(1))
            .cost(1.0)
            .executor(ExecutorKind::Scripted { script_id: 42 }),
    );
    let goal = domain.add_goal(GoalDef::new("done").condition(Condition::new().require(1)));

    let ws = WorldState::new();
    let plan = match plan_full(
        &domain,
        &ws,
        &Context::default(),
        goal,
        &PlanLimits::default(),
    ) {
        PlanResult::Solved(p) => p,
        other => panic!("expected solved, got {other:?}"),
    };
    assert_eq!(plan, vec![native, scripted]);

    let mut executor = StubExecutor::new();
    let end = executor.execute_plan(&domain, &ws, &plan).unwrap();
    assert!(domain.goal(goal).unwrap().condition.is_satisfied(&end));
    assert_eq!(executor.scripted_log(), &[(42, scripted)]);
    assert!(simulate_plan(&domain, &ws, &plan).is_ok());

    assert_eq!(
        simulate_plan(&domain, &ws, &[scripted]),
        Err(ExecError::PreconditionFailed {
            step: 0,
            action: scripted
        })
    );
    assert_eq!(
        simulate_plan(&domain, &ws, &[999]),
        Err(ExecError::UnknownAction {
            step: 0,
            action: 999
        })
    );
}

#[test]
fn domain_effect_index_finds_writers() {
    let domain = synthetic_domain();
    let writers = domain.actions_writing_fact(synthetic::F_TERMINAL_HACKED);
    assert!(writers.contains(&synthetic::ACT_HACK_TERMINAL));
    let num_writers = domain.actions_writing_num(synthetic::N_ENERGY);
    assert!(num_writers.contains(&synthetic::ACT_REST));
    assert!(num_writers.contains(&synthetic::ACT_MEDITATE));
    assert!(num_writers.contains(&synthetic::ACT_HACK_TERMINAL));
    assert!(num_writers.contains(&synthetic::ACT_SPRINT_CORRIDOR_TO_LAB));
}
