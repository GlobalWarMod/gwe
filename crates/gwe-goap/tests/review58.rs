//! Plan 58 Q4 regression: a depth-limited planner must not let a cheaper deep
//! label shadow a shallower admissible one.

use gwe_goap::{
    ActionDef, Condition, Context, Domain, Effect, GoalDef, PlanLimits, PlanResult, Planner,
    WorldState,
};

fn depth_limit_domain() -> Domain {
    let mut d = Domain::new();
    // S -> X costs 5, S -> A -> X costs 1 + 1, X -> G costs 1.
    d.add_action(
        ActionDef::new("s_to_x")
            .pre(Condition::new().require(0))
            .eff(Effect::new().clear(0).set(1))
            .cost(5.0),
    );
    d.add_action(
        ActionDef::new("s_to_a")
            .pre(Condition::new().require(0))
            .eff(Effect::new().clear(0).set(2))
            .cost(1.0),
    );
    d.add_action(
        ActionDef::new("a_to_x")
            .pre(Condition::new().require(2))
            .eff(Effect::new().clear(2).set(1))
            .cost(1.0),
    );
    d.add_action(
        ActionDef::new("x_to_g")
            .pre(Condition::new().require(1))
            .eff(Effect::new().clear(1).set(3))
            .cost(1.0),
    );
    d.add_goal(GoalDef::new("g").condition(Condition::new().require(3)));
    d
}

#[test]
fn depth_limit_keeps_the_admissible_shallower_plan() {
    let d = depth_limit_domain();
    let ws = WorldState::new().with_fact(0);
    let ctx = Context::default();
    let limits = PlanLimits::default().max_depth(2).heuristic_weight(0.0);
    let result = Planner::new().plan(&d, &ws, &ctx, 0, &limits);
    assert_eq!(
        result,
        PlanResult::Solved(vec![0, 3]),
        "S -> X (5) + X -> G (1) is admissible at depth 2"
    );
    // With one more level the cheaper S -> A -> X -> G (cost 3) wins.
    let deeper = PlanLimits::default().max_depth(3).heuristic_weight(0.0);
    let result = Planner::new().plan(&d, &ws, &ctx, 0, &deeper);
    assert_eq!(result, PlanResult::Solved(vec![1, 2, 3]));
    // Default (no practical depth cap) keeps the same cheap plan.
    let result = Planner::new().plan(&d, &ws, &ctx, 0, &PlanLimits::default());
    assert_eq!(result, PlanResult::Solved(vec![1, 2, 3]));
}