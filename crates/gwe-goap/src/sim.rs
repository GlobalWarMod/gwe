//! "NPC" navigation/combat domain used by the headless world-sim benchmark.
//!
//! Unlike [`crate::demo::stalker`] the actions here map one-to-one to the steps the
//! simulation executor performs in the world:
//!
//! * [`npc::ACT_CHOOSE_POINT`] — pick a walkable destination point;
//! * [`npc::ACT_GO_TO_POINT`] — walk to that point (native physics movement; the effect is
//!   applied when the character actually arrives);
//! * [`npc::ACT_HEAL`], [`npc::ACT_ENGAGE`], [`npc::ACT_FIRE`], [`npc::ACT_FINISH_COMBAT`],
//!   [`npc::ACT_RELOAD`], [`npc::ACT_CLOSE_DISTANCE`] — the combat actions. `ACT_ENGAGE` and
//!   `ACT_FINISH_COMBAT` complete at once; `ACT_FIRE`, `ACT_HEAL`, `ACT_RELOAD` and
//!   `ACT_CLOSE_DISTANCE` are multi-tick native actions timed by the world-sim executor when
//!   real combat (`--combat`) is enabled.
//!
//! Goals: patrol (`GOAL_PATROL`), combat (`GOAL_COMBAT`), heal (`GOAL_HEAL`).
//!
//! Plans stay short (1–6 actions) so that planning a single agent is cheap (a handful of
//! A* expansions) and a per-tick planning budget can spread a 1000-agent burst over many
//! ticks.

pub mod npc {
    use crate::domain::{ActionDef, ActionId, Context, Domain, GoalDef, GoalId};
    use crate::state::{Condition, Effect, Fact, NumSlot, WorldState};

    /// Number of actions registered by [`domain`].
    pub const ACTION_COUNT: usize = 8;
    /// Number of goals registered by [`domain`].
    pub const GOAL_COUNT: usize = 3;

    /// Agent has a destination point chosen.
    pub const F_HAS_POINT: Fact = 0;
    /// Agent stands on its destination point.
    pub const F_AT_POINT: Fact = 1;
    /// Health dropped below the heal threshold (set by the damage sensor).
    pub const F_LOW_HP: Fact = 2;
    /// Enemy spotted (set by the perception sensor).
    pub const F_ALERT: Fact = 3;
    /// Agent is inside the combat sequence.
    pub const F_IN_COMBAT: Fact = 4;
    /// Current enemy is dead (cleared when the combat cycle resets).
    pub const F_ENEMY_DEAD: Fact = 5;
    /// Enemy spotted but still beyond the current weapon range (set by combat sensors).
    pub const F_OUT_OF_RANGE: Fact = 6;

    /// Agent health (mirrors the ECS `Agent::hp`).
    pub const N_HP: NumSlot = 0;
    /// Distance to the current destination point in meters (dynamic cost input).
    pub const N_DIST: NumSlot = 1;
    /// Ammo in the magazine.
    pub const N_AMMO: NumSlot = 2;
    /// Health of the current enemy.
    pub const N_ENEMY_HP: NumSlot = 3;

    /// Pick a destination point.
    pub const ACT_CHOOSE_POINT: ActionId = 0;
    /// Walk to the destination point (multi-tick native movement).
    pub const ACT_GO_TO_POINT: ActionId = 1;
    /// Apply a medkit.
    pub const ACT_HEAL: ActionId = 2;
    /// Enter combat with the spotted enemy.
    pub const ACT_ENGAGE: ActionId = 3;
    /// One shot at the enemy.
    pub const ACT_FIRE: ActionId = 4;
    /// Close the combat sequence after the enemy died.
    pub const ACT_FINISH_COMBAT: ActionId = 5;
    /// Refill the magazine.
    pub const ACT_RELOAD: ActionId = 6;
    /// Close the distance to an enemy that is beyond weapon range.
    pub const ACT_CLOSE_DISTANCE: ActionId = 7;

    /// Kill the spotted enemy and leave combat.
    pub const GOAL_COMBAT: GoalId = 0;
    /// Reach at least 70 hp after taking damage.
    pub const GOAL_HEAL: GoalId = 1;
    /// Stand on a (newly chosen) destination point without a pending one.
    pub const GOAL_PATROL: GoalId = 2;

    /// Health below which an agent needs healing (`F_LOW_HP` trigger and `heal` precondition).
    pub const HEAL_THRESHOLD: f32 = 40.0;
    /// Health an agent must reach for the heal goal to be satisfied.
    pub const HEAL_GOAL_HP: f32 = 70.0;

    /// Health restored by [`ACT_HEAL`].
    pub const HEAL_TO: f32 = 80.0;
    /// Damage per [`ACT_FIRE`] hit.
    pub const FIRE_DAMAGE: f32 = 34.0;
    /// Magazine size restored by [`ACT_RELOAD`].
    pub const MAGAZINE: f32 = 30.0;
    /// Hit points of a freshly spotted enemy.
    pub const ENEMY_HP: f32 = 100.0;

    /// Dynamic cost of walking to the point: grows with the distance to it.
    fn go_cost(ws: &WorldState, _ctx: &Context) -> f32 {
        let dist = ws.num(N_DIST);
        let dist = if dist.is_finite() && dist > 0.0 { dist } else { 0.0 };
        1.0 + (dist / 10.0).min(4.0)
    }

    /// Combat goal is only worth planning while an enemy is in sight.
    fn combat_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.get_fact(F_ALERT) && !ws.get_fact(F_ENEMY_DEAD) {
            60.0
        } else {
            0.0
        }
    }

    /// Healing interrupts everything.
    fn heal_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.get_fact(F_LOW_HP) {
            100.0
        } else {
            0.0
        }
    }

    /// Builds the NPC simulation domain.
    pub fn domain() -> Domain {
        let mut d = Domain::new();

        d.add_action(
            ActionDef::new("choose_point")
                .pre(Condition::new().forbid(F_HAS_POINT))
                .eff(Effect::new().set(F_HAS_POINT).clear(F_AT_POINT))
                .cost(0.5),
        );
        d.add_action(
            ActionDef::new("go_to_point")
                .pre(Condition::new().require(F_HAS_POINT).forbid(F_AT_POINT))
                .eff(Effect::new().set(F_AT_POINT).clear(F_HAS_POINT))
                .cost_fn(go_cost),
        );
        d.add_action(
            ActionDef::new("heal")
                .pre(
                    Condition::new()
                        .require(F_LOW_HP)
                        .num_lt(N_HP, HEAL_THRESHOLD),
                )
                .eff(Effect::new().clear(F_LOW_HP).set_num(N_HP, HEAL_TO))
                .cost(1.5),
        );
        d.add_action(
            ActionDef::new("engage")
                .pre(Condition::new().require(F_ALERT).forbid(F_IN_COMBAT))
                .eff(Effect::new().set(F_IN_COMBAT))
                .cost(1.0),
        );
        d.add_action(
            ActionDef::new("fire")
                .pre(
                    Condition::new()
                        .require(F_IN_COMBAT)
                        .num_gt(N_ENEMY_HP, 0.0)
                        .num_ge(N_AMMO, 1.0)
                        .forbid(F_OUT_OF_RANGE),
                )
                .eff(
                    Effect::new()
                        .add(N_ENEMY_HP, -FIRE_DAMAGE)
                        .add(N_AMMO, -1.0),
                )
                .cost(0.5),
        );
        d.add_action(
            ActionDef::new("finish_combat")
                .pre(
                    Condition::new()
                        .require(F_IN_COMBAT)
                        .num_le(N_ENEMY_HP, 0.0),
                )
                .eff(
                    Effect::new()
                        .set(F_ENEMY_DEAD)
                        .clear(F_IN_COMBAT)
                        .clear(F_ALERT),
                )
                .cost(0.5),
        );
        d.add_action(
            ActionDef::new("reload")
                .pre(Condition::new().num_lt(N_AMMO, MAGAZINE))
                .eff(Effect::new().set_num(N_AMMO, MAGAZINE))
                .cost(1.0),
        );
        d.add_action(
            ActionDef::new("close_distance")
                .pre(
                    Condition::new()
                        .require(F_IN_COMBAT)
                        .require(F_OUT_OF_RANGE),
                )
                .eff(Effect::new().clear(F_OUT_OF_RANGE))
                .cost(1.0),
        );

        d.add_goal(
            GoalDef::new("combat")
                .condition(
                    Condition::new()
                        .require(F_ENEMY_DEAD)
                        .forbid(F_ALERT)
                        .forbid(F_IN_COMBAT),
                )
                .priority_fn(combat_priority)
                .interrupt(true),
        );
        d.add_goal(
            GoalDef::new("heal")
                .condition(
                    Condition::new()
                        .forbid(F_LOW_HP)
                        .num_ge(N_HP, HEAL_GOAL_HP),
                )
                .priority_fn(heal_priority)
                .interrupt(true),
        );
        d.add_goal(
            GoalDef::new("patrol")
                .condition(
                    Condition::new()
                        .require(F_AT_POINT)
                        .forbid(F_HAS_POINT),
                )
                .priority(10.0),
        );

        d
    }

    /// Creates a fresh agent state: full health, full magazine, no facts set.
    pub fn ws(hp: f32) -> WorldState {
        let mut ws = WorldState::new();
        ws.set_num(N_HP, hp);
        ws.set_num(N_AMMO, MAGAZINE);
        ws.set_num(N_ENEMY_HP, 0.0);
        ws.set_num(N_DIST, 0.0);
        ws
    }
}

/// Builds the NPC simulation domain.
pub fn sim_domain() -> crate::domain::Domain {
    npc::domain()
}

#[cfg(test)]
mod tests {
    use super::npc;
    use crate::domain::{select_goal, GoalSelector};
    use crate::exec::{simulate_plan, ExecError};
    use crate::planner::{PlanResult, PlanLimits, Planner};

    #[test]
    fn domain_registers_expected_actions_and_goals() {
        let d = npc::domain();
        assert_eq!(d.actions().len(), npc::ACTION_COUNT);
        assert_eq!(d.goals().len(), npc::GOAL_COUNT);
        assert_eq!(d.action(npc::ACT_CHOOSE_POINT).unwrap().name, "choose_point");
        assert_eq!(d.action(npc::ACT_GO_TO_POINT).unwrap().name, "go_to_point");
        assert_eq!(d.action(npc::ACT_FINISH_COMBAT).unwrap().name, "finish_combat");
        assert_eq!(d.goal(npc::GOAL_PATROL).unwrap().name, "patrol");
    }

    #[test]
    fn patrol_plan_is_choose_then_walk() {
        let d = npc::domain();
        let ws = npc::ws(100.0);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_PATROL, &PlanLimits::default());
        assert_eq!(
            result,
            PlanResult::Solved(vec![npc::ACT_CHOOSE_POINT, npc::ACT_GO_TO_POINT])
        );
        assert!(
            planner.expansions() <= 8,
            "patrol plan must stay cheap: {} expansions",
            planner.expansions()
        );
        let goal = d.goal(npc::GOAL_PATROL).unwrap();
        let end = simulate_plan(&d, &ws, result.plan().unwrap()).unwrap();
        assert!(goal.condition.is_satisfied(&end));
    }

    #[test]
    fn interrupted_walk_plans_a_single_go_to_point() {
        let d = npc::domain();
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_HAS_POINT);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_PATROL, &PlanLimits::default());
        assert_eq!(result, PlanResult::Solved(vec![npc::ACT_GO_TO_POINT]));
        let end = simulate_plan(&d, &ws, result.plan().unwrap()).unwrap();
        assert!(end.get_fact(npc::F_AT_POINT) && !end.get_fact(npc::F_HAS_POINT));
    }

    #[test]
    fn combat_plan_kills_the_enemy_in_four_actions() {
        let d = npc::domain();
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
        ws.set_num(npc::N_AMMO, npc::MAGAZINE);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_COMBAT, &PlanLimits::default());
        let plan = match &result {
            PlanResult::Solved(p) => p.clone(),
            other => panic!("combat must be solvable, got {other:?}"),
        };
        assert_eq!(
            plan,
            vec![
                npc::ACT_ENGAGE,
                npc::ACT_FIRE,
                npc::ACT_FIRE,
                npc::ACT_FIRE,
                npc::ACT_FINISH_COMBAT
            ]
        );
        let end = simulate_plan(&d, &ws, &plan).unwrap();
        let goal = d.goal(npc::GOAL_COMBAT).unwrap();
        assert!(goal.condition.is_satisfied(&end));
        assert!(!end.get_fact(npc::F_ALERT));
        assert!(planner.expansions() <= 64, "expansions={}", planner.expansions());
    }

    #[test]
    fn heal_plan_restores_health() {
        let d = npc::domain();
        let mut ws = npc::ws(30.0);
        ws.set_fact(npc::F_LOW_HP);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_HEAL, &PlanLimits::default());
        assert_eq!(result, PlanResult::Solved(vec![npc::ACT_HEAL]));
        let end = simulate_plan(&d, &ws, result.plan().unwrap()).unwrap();
        assert_eq!(end.num(npc::N_HP), npc::HEAL_TO);
        assert!(d.goal(npc::GOAL_HEAL).unwrap().condition.is_satisfied(&end));
    }

    #[test]
    fn goal_selection_prefers_heal_then_combat_then_patrol() {
        let d = npc::domain();
        let ctx = Default::default();

        let ws = npc::ws(100.0);
        assert_eq!(select_goal(&d, &ws, &ctx).map(|c| c.goal), Some(npc::GOAL_PATROL));

        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
        assert_eq!(select_goal(&d, &ws, &ctx).map(|c| c.goal), Some(npc::GOAL_COMBAT));

        let mut ws = npc::ws(20.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_fact(npc::F_LOW_HP);
        ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
        assert_eq!(select_goal(&d, &ws, &ctx).map(|c| c.goal), Some(npc::GOAL_HEAL));
    }

    #[test]
    fn completed_goals_are_not_reselected() {
        let d = npc::domain();
        let ctx = Default::default();
        let selector = GoalSelector::default();

        // A finished patrol is satisfied: the host clears the facts for the next cycle.
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_AT_POINT);
        assert!(selector.select(&d, &ws, &ctx).is_none());

        // A dead enemy clears the combat priority.
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ENEMY_DEAD);
        assert_eq!(selector.select(&d, &ws, &ctx).map(|c| c.goal), Some(npc::GOAL_PATROL));
    }

    #[test]
    fn reload_is_used_when_the_magazine_is_empty() {
        let d = npc::domain();
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_fact(npc::F_IN_COMBAT);
        ws.set_num(npc::N_ENEMY_HP, 50.0);
        ws.set_num(npc::N_AMMO, 0.0);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_COMBAT, &PlanLimits::default());
        let plan = match &result {
            PlanResult::Solved(p) => p.clone(),
            other => panic!("combat with an empty magazine must still be solvable: {other:?}"),
        };
        assert!(plan.contains(&npc::ACT_RELOAD), "plan={plan:?}");
        let end = simulate_plan(&d, &ws, &plan).unwrap();
        assert!(end.get_fact(npc::F_ENEMY_DEAD));
    }

    #[test]
    fn unsatisfiable_goal_reports_a_failure() {
        let d = npc::domain();
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_LOW_HP);
        ws.set_num(npc::N_HP, 45.0);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_HEAL, &PlanLimits::default());
        assert_eq!(result, PlanResult::Failed(crate::planner::PlanFailure::Unreachable));
        // Documents the only failure path of the domain: a half-healed agent.
        assert!(matches!(
            simulate_plan(&d, &ws, &[npc::ACT_HEAL]),
            Err(ExecError::PreconditionFailed { .. })
        ));
    }

    #[test]
    fn combat_closes_distance_before_firing_when_out_of_range() {
        let d = npc::domain();
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_fact(npc::F_OUT_OF_RANGE);
        ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
        ws.set_num(npc::N_AMMO, npc::MAGAZINE);
        let mut planner = Planner::new();
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_COMBAT, &PlanLimits::default());
        assert_eq!(
            result,
            PlanResult::Solved(vec![
                npc::ACT_ENGAGE,
                npc::ACT_CLOSE_DISTANCE,
                npc::ACT_FIRE,
                npc::ACT_FIRE,
                npc::ACT_FIRE,
                npc::ACT_FINISH_COMBAT
            ])
        );
        let plan = result.plan().unwrap();
        let end = simulate_plan(&d, &ws, plan).unwrap();
        assert!(!end.get_fact(npc::F_OUT_OF_RANGE));
        assert!(end.get_fact(npc::F_ENEMY_DEAD));
        assert!(d.goal(npc::GOAL_COMBAT).unwrap().condition.is_satisfied(&end));
    }

    #[test]
    fn combat_fires_immediately_in_range_and_closes_in_combat() {
        let d = npc::domain();
        let mut planner = Planner::new();
        // Already in combat, target out of range: only the approach step is needed.
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_fact(npc::F_IN_COMBAT);
        ws.set_fact(npc::F_OUT_OF_RANGE);
        ws.set_num(npc::N_ENEMY_HP, 20.0);
        ws.set_num(npc::N_AMMO, npc::MAGAZINE);
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_COMBAT, &PlanLimits::default());
        assert_eq!(
            result,
            PlanResult::Solved(vec![
                npc::ACT_CLOSE_DISTANCE,
                npc::ACT_FIRE,
                npc::ACT_FINISH_COMBAT
            ])
        );
        // In range: no approach action in the plan.
        let mut ws = npc::ws(100.0);
        ws.set_fact(npc::F_ALERT);
        ws.set_num(npc::N_ENEMY_HP, 20.0);
        ws.set_num(npc::N_AMMO, npc::MAGAZINE);
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_COMBAT, &PlanLimits::default());
        assert_eq!(
            result,
            PlanResult::Solved(vec![
                npc::ACT_ENGAGE,
                npc::ACT_FIRE,
                npc::ACT_FINISH_COMBAT
            ])
        );
    }

    #[test]
    fn heal_threshold_and_goal_match_the_constants() {
        let d = npc::domain();
        let mut planner = Planner::new();
        let mut ws = npc::ws(npc::HEAL_THRESHOLD - 0.5);
        ws.set_fact(npc::F_LOW_HP);
        let result = planner.plan(&d, &ws, &Default::default(), npc::GOAL_HEAL, &PlanLimits::default());
        assert_eq!(result, PlanResult::Solved(vec![npc::ACT_HEAL]));
        let end = simulate_plan(&d, &ws, result.plan().unwrap()).unwrap();
        assert!(end.num(npc::N_HP) >= npc::HEAL_GOAL_HP);
    }
}
