//! Plan 58, C1: native confirmation of timed combat actions.
//!
//! The native executor checks an action's precondition on the state *before*
//! the action, performs the real action once, syncs the actual outcome into
//! the brain's world state and confirms the cursor with `confirm_step` — no
//! precondition is re-validated on the post-action state and the nominal
//! effect never overwrites the real result.

use gwe_ai::{AgentBrain, BrainSet, ReplanReason, StepOutcome, Tier};
use gwe_goap::sim::npc;
use gwe_goap::{Context, WorldState};

fn combat_ws(ammo: f32, enemy_hp: f32) -> WorldState {
    let mut ws = npc::ws(100.0);
    ws.set_fact(npc::F_ALERT);
    ws.set_fact(npc::F_IN_COMBAT);
    ws.set_num(npc::N_AMMO, ammo);
    ws.set_num(npc::N_ENEMY_HP, enemy_hp);
    ws
}

fn combat_brain(ws: WorldState, plan: &[u32]) -> AgentBrain {
    let mut brain = AgentBrain::with_goal(ws, npc::GOAL_COMBAT);
    brain.apply_plan(npc::GOAL_COMBAT, plan.to_vec());
    brain
}

/// Last cartridge, the shot misses: the performed step is confirmed even
/// though the post-action state (`ammo == 0`) no longer satisfies the fire
/// precondition; the *next* step then genuinely fails its precondition.
#[test]
fn last_cartridge_miss_confirms_the_shot_then_replans_on_the_next_step() {
    let domain = npc::domain();
    let ws = combat_ws(1.0, 100.0);
    let mut brain = combat_brain(
        ws,
        &[
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FINISH_COMBAT,
        ],
    );
    // Pre-action applicability: ammo >= 1 and enemy_hp > 0.
    assert!(brain.current_step_applicable(&domain), "fire must be applicable before the shot");

    // Real shot: a miss consumes the last round, the enemy keeps 100 hp.
    brain.ws.set_num(npc::N_AMMO, 0.0);
    brain.ws.set_num(npc::N_ENEMY_HP, 100.0);

    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Executed { action: npc::ACT_FIRE },
        "the performed shot must be confirmed, not rejected"
    );
    assert!(!brain.dirty, "no replan on the confirmed step");
    assert_eq!(brain.current_action(), Some(npc::ACT_FIRE));
    // The nominal `FIRE_DAMAGE = 34` effect must not touch the actual result.
    assert_eq!(brain.ws.num(npc::N_ENEMY_HP), 100.0);
    assert_eq!(brain.ws.num(npc::N_AMMO), 0.0);

    // The following shot is genuinely inapplicable (empty magazine): its
    // precondition failure is legitimate and triggers the reload replan.
    assert!(!brain.current_step_applicable(&domain));
    assert_eq!(
        brain.step(&domain),
        StepOutcome::Replan(ReplanReason::PreconditionFailed)
    );
    assert!(brain.dirty);
    assert!(brain.plan.is_empty());
}

/// Last cartridge kills the target: the kill is confirmed, no false failure on
/// the fired step; the next fire step fails legitimately on the dead enemy.
#[test]
fn last_cartridge_kill_confirms_and_does_not_reapply_damage() {
    let domain = npc::domain();
    let ws = combat_ws(1.0, 10.0);
    let mut brain = combat_brain(
        ws,
        &[
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FINISH_COMBAT,
        ],
    );
    assert!(brain.current_step_applicable(&domain));

    // Real shot: the last round hits for 10 and kills the enemy.
    brain.ws.set_num(npc::N_AMMO, 0.0);
    brain.ws.set_num(npc::N_ENEMY_HP, 0.0);

    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Executed { action: npc::ACT_FIRE }
    );
    assert!(!brain.dirty);
    assert_eq!(brain.ws.num(npc::N_ENEMY_HP), 0.0);
    assert_eq!(brain.ws.num(npc::N_AMMO), 0.0, "ammo consumed exactly once");

    // Next planned shot cannot fire at a dead enemy.
    assert!(!brain.current_step_applicable(&domain));
    assert_eq!(
        brain.step(&domain),
        StepOutcome::Replan(ReplanReason::PreconditionFailed)
    );
}

/// Kill with a full magazine: previously the post-shot `enemy_hp == 0` broke
/// `enemy_hp > 0` and caused a false `PreconditionFailed` replan.
#[test]
fn full_magazine_kill_has_no_false_precondition_failure() {
    let domain = npc::domain();
    let ws = combat_ws(30.0, 10.0);
    let mut brain = combat_brain(
        ws,
        &[
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FINISH_COMBAT,
        ],
    );
    assert!(brain.current_step_applicable(&domain));

    // Real hit for 15: 10 hp -> 0 (killed), one round spent.
    brain.ws.set_num(npc::N_AMMO, 29.0);
    brain.ws.set_num(npc::N_ENEMY_HP, 0.0);

    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Executed { action: npc::ACT_FIRE }
    );
    assert!(!brain.dirty, "a real kill must not report a false precondition failure");
    assert_eq!(brain.ws.num(npc::N_ENEMY_HP), 0.0);
    assert_eq!(brain.ws.num(npc::N_AMMO), 29.0, "nominal effect does not double-spend ammo");
}

/// Reload 0 -> 30: previously the WS was refilled to 30 *before* the check of
/// `ammo < 30`, failing every completed reload.
#[test]
fn reload_zero_to_thirty_is_confirmed_against_the_pre_action_magazine() {
    let domain = npc::domain();
    let ws = combat_ws(0.0, 50.0);
    let mut brain = combat_brain(
        ws,
        &[
            npc::ACT_RELOAD,
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FINISH_COMBAT,
        ],
    );
    assert!(
        brain.current_step_applicable(&domain),
        "reload is applicable on the pre-action state (ammo 0 < 30)"
    );

    // Real result: the magazine is refilled to 30.
    brain.ws.set_num(npc::N_AMMO, npc::MAGAZINE);

    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Executed { action: npc::ACT_RELOAD }
    );
    assert!(!brain.dirty, "a completed reload must not replan");
    assert_eq!(brain.current_action(), Some(npc::ACT_FIRE));
    assert_eq!(brain.ws.num(npc::N_AMMO), 30.0);
    // The following shot is applicable again (target alive, full magazine).
    assert!(brain.current_step_applicable(&domain));
}

/// The target dies by another shooter before the action: applicability is
/// checked on the pre-action state, fails legitimately and the nominal effect
/// is not applied (no ghost shot / damage).
#[test]
fn target_killed_by_another_shooter_fails_the_precondition_without_a_shot() {
    let domain = npc::domain();
    let ws = combat_ws(30.0, 10.0);
    let mut brain = combat_brain(
        ws,
        &[
            npc::ACT_FIRE,
            npc::ACT_FIRE,
            npc::ACT_FINISH_COMBAT,
        ],
    );
    assert!(brain.current_step_applicable(&domain));

    // Another shooter killed the target: the sensor synced `enemy_hp = 0`
    // before this agent's shot.
    brain.ws.set_num(npc::N_ENEMY_HP, 0.0);
    assert!(
        !brain.current_step_applicable(&domain),
        "fire is not applicable to a dead target"
    );

    assert_eq!(
        brain.step(&domain),
        StepOutcome::Replan(ReplanReason::PreconditionFailed)
    );
    assert!(brain.dirty);
    // No nominal shot effect ran: magazine and enemy hp stay untouched.
    assert_eq!(brain.ws.num(npc::N_AMMO), 30.0);
    assert_eq!(brain.ws.num(npc::N_ENEMY_HP), 0.0);
}

/// Actual outcome beats the nominal effect: a real hit of 15 leaves 85 hp
/// (not `100 - 34`), the cursor advances once and no damage is duplicated.
#[test]
fn actual_hit_damage_overrides_the_nominal_fire_effect_once() {
    let domain = npc::domain();
    let ws = combat_ws(30.0, 100.0);
    let mut brain = combat_brain(
        ws,
        &[npc::ACT_FIRE, npc::ACT_FIRE, npc::ACT_FINISH_COMBAT],
    );
    assert!(brain.current_step_applicable(&domain));
    let step_before = brain.step;

    // Real hit for 15: enemy 100 -> 85 hp, ammo 30 -> 29.
    brain.ws.set_num(npc::N_ENEMY_HP, 85.0);
    brain.ws.set_num(npc::N_AMMO, 29.0);

    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Executed { action: npc::ACT_FIRE }
    );
    assert_eq!(brain.step, step_before + 1, "cursor advances exactly once");
    assert_eq!(
        brain.ws.num(npc::N_ENEMY_HP),
        85.0,
        "nominal FIRE_DAMAGE must not be applied on top of the real hit"
    );
    assert_eq!(brain.ws.num(npc::N_AMMO), 29.0);
    assert!(!brain.dirty);
}

/// Confirmed heal: goal completion is judged on the real healed hp; reaching
/// the threshold finishes the goal, staying below it replans (GoalNotReached).
#[test]
fn confirmed_heal_judges_the_goal_on_the_actual_health() {
    let domain = npc::domain();

    let mut ws = npc::ws(30.0);
    ws.set_fact(npc::F_LOW_HP);
    ws.set_num(npc::N_HP, 30.0);
    let mut brain = AgentBrain::with_goal(ws, npc::GOAL_HEAL);
    brain.apply_plan(npc::GOAL_HEAL, vec![npc::ACT_HEAL]);
    assert!(brain.current_step_applicable(&domain));

    // Real regeneration stopped at 72 hp (not the nominal `HEAL_TO = 80`).
    brain.ws.set_num(npc::N_HP, 72.0);
    brain.ws.clear_fact(npc::F_LOW_HP);
    assert_eq!(brain.confirm_step(&domain), StepOutcome::GoalReached);
    assert_eq!(brain.goal, None);
    assert!(!brain.dirty);
    assert_eq!(brain.ws.num(npc::N_HP), 72.0);

    // A heal that ends below the goal health must replan instead.
    let mut ws = npc::ws(30.0);
    ws.set_fact(npc::F_LOW_HP);
    ws.set_num(npc::N_HP, 30.0);
    let mut brain = AgentBrain::with_goal(ws, npc::GOAL_HEAL);
    brain.apply_plan(npc::GOAL_HEAL, vec![npc::ACT_HEAL]);
    brain.ws.set_num(npc::N_HP, 60.0);
    brain.ws.clear_fact(npc::F_LOW_HP);
    assert_eq!(
        brain.confirm_step(&domain),
        StepOutcome::Replan(ReplanReason::GoalNotReached)
    );
    assert!(brain.dirty);
}

/// `TickReport` replan counters are split by cause (plan 58, C1).
#[test]
fn replan_counters_are_split_by_reason() {
    let domain = npc::domain();

    // 1) PreconditionFailed: fire with an empty magazine.
    let b_pre = combat_brain(combat_ws(0.0, 50.0), &[npc::ACT_FIRE]);

    // 2) GoalNotReached: engage completes the plan but the enemy is still alive.
    let mut ws = combat_ws(30.0, 50.0);
    ws.clear_fact(npc::F_IN_COMBAT);
    let b_goal = combat_brain(ws, &[npc::ACT_ENGAGE]);

    // 3) UnknownGoal.
    let mut b_unknown = AgentBrain::with_goal(WorldState::new(), 99);
    b_unknown.dirty = false;
    b_unknown.plan = vec![npc::ACT_FIRE];

    let mut set = BrainSet::new();
    set.push(b_pre, Tier::Full, Context::new(0));
    set.push(b_goal, Tier::Full, Context::new(1));
    set.push(b_unknown, Tier::Full, Context::new(2));
    let report = set.execute_tick(&domain, 0);
    assert_eq!(report.replans, 3);
    assert_eq!(report.replans_precondition, 1);
    assert_eq!(report.replans_goal_not_reached, 1);
    assert_eq!(report.replans_unknown, 1);
}
