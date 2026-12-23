//! Built-in demo domains used by tests and the benchmark.
//!
//! * [`synthetic_domain`] — a 28-action / 8-goal "base raid" domain with
//!   locations, pickups, numeric resources and static + dynamic costs. Agents
//!   are generated deterministically with [`synthetic_agent`].
//! * [`stalker_domain`] — a 9-action / 4-goal "stalker" domain modelling
//!   patrol → detect enemy → combat → cover/reload/heal → resume.

use crate::domain::{ActionDef, ActionId, Context, Domain, ExecutorKind, GoalDef, GoalId};
use crate::state::{Condition, Effect, Fact, NumSlot, WorldState};

/// Runs a deterministic xorshift64 step on `state`.
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Shared setup for a simple native action.
fn action(name: &str, pre: Condition, eff: Effect, cost: f32) -> ActionDef {
    ActionDef::new(name)
        .pre(pre)
        .eff(eff)
        .cost(cost)
        .executor(ExecutorKind::Native)
}

/// Synthetic "base raid" domain: 28 actions, 8 goals.
pub mod synthetic {
    use super::*;

    /// Number of actions in [`super::synthetic_domain`].
    pub const ACTION_COUNT: usize = 28;
    /// Number of goals in [`super::synthetic_domain`].
    pub const GOAL_COUNT: usize = 8;

    // Location facts (exactly one is expected to be set in generated agents).
    /// At the start room.
    pub const F_START: Fact = 0;
    /// In the corridor.
    pub const F_CORRIDOR: Fact = 1;
    /// In the lab.
    pub const F_LAB: Fact = 2;
    /// In the armory.
    pub const F_ARMORY: Fact = 3;
    /// At the exit.
    pub const F_EXIT: Fact = 4;
    // World / inventory facts.
    /// Start door is unlocked.
    pub const F_DOOR_OPEN: Fact = 5;
    /// Has the corridor key.
    pub const F_HAS_KEY: Fact = 6;
    /// Has the armory keycard.
    pub const F_HAS_KEYCARD: Fact = 7;
    /// Has the multitool.
    pub const F_HAS_TOOL: Fact = 8;
    /// Armor item picked up.
    pub const F_ARMOR_TAKEN: Fact = 9;
    /// Armor is worn.
    pub const F_ARMOR_ON: Fact = 10;
    /// Ammo crate opened.
    pub const F_AMMO_TAKEN: Fact = 11;
    /// Medkit crate opened.
    pub const F_MEDKIT_TAKEN: Fact = 12;
    /// Generator running.
    pub const F_GENERATOR_ON: Fact = 13;
    /// Lab lights on.
    pub const F_LIGHTS_ON: Fact = 14;
    /// Lab terminal hacked.
    pub const F_TERMINAL_HACKED: Fact = 15;
    /// Weapon loaded.
    pub const F_GUN_LOADED: Fact = 16;
    /// Exit gate unlocked.
    pub const F_EXIT_GATE_OPEN: Fact = 17;

    // Numeric slots.
    /// Health points.
    pub const N_HP: NumSlot = 0;
    /// Ammo rounds.
    pub const N_AMMO: NumSlot = 1;
    /// Energy (used by sprint/rest/terminal).
    pub const N_ENERGY: NumSlot = 2;
    /// Medkits carried.
    pub const N_MEDKITS: NumSlot = 3;

    // Action ids (registration order).
    /// `pickup_key`
    pub const ACT_PICKUP_KEY: ActionId = 0;
    /// `unlock_door`
    pub const ACT_UNLOCK_DOOR: ActionId = 1;
    /// `move_start_to_corridor`
    pub const ACT_MOVE_START_TO_CORRIDOR: ActionId = 2;
    /// `move_corridor_to_start`
    pub const ACT_MOVE_CORRIDOR_TO_START: ActionId = 3;
    /// `pickup_keycard`
    pub const ACT_PICKUP_KEYCARD: ActionId = 4;
    /// `pickup_tool`
    pub const ACT_PICKUP_TOOL: ActionId = 5;
    /// `move_corridor_to_lab`
    pub const ACT_MOVE_CORRIDOR_TO_LAB: ActionId = 6;
    /// `move_lab_to_corridor`
    pub const ACT_MOVE_LAB_TO_CORRIDOR: ActionId = 7;
    /// `move_corridor_to_armory`
    pub const ACT_MOVE_CORRIDOR_TO_ARMORY: ActionId = 8;
    /// `move_armory_to_corridor`
    pub const ACT_MOVE_ARMORY_TO_CORRIDOR: ActionId = 9;
    /// `move_lab_to_exit`
    pub const ACT_MOVE_LAB_TO_EXIT: ActionId = 10;
    /// `move_exit_to_lab`
    pub const ACT_MOVE_EXIT_TO_LAB: ActionId = 11;
    /// `sprint_start_to_corridor`
    pub const ACT_SPRINT_START_TO_CORRIDOR: ActionId = 12;
    /// `sprint_corridor_to_lab`
    pub const ACT_SPRINT_CORRIDOR_TO_LAB: ActionId = 13;
    /// `pickup_armor`
    pub const ACT_PICKUP_ARMOR: ActionId = 14;
    /// `put_on_armor`
    pub const ACT_PUT_ON_ARMOR: ActionId = 15;
    /// `pickup_ammo`
    pub const ACT_PICKUP_AMMO: ActionId = 16;
    /// `pickup_medkit`
    pub const ACT_PICKUP_MEDKIT: ActionId = 17;
    /// `turn_on_generator`
    pub const ACT_TURN_ON_GENERATOR: ActionId = 18;
    /// `switch_lights`
    pub const ACT_SWITCH_LIGHTS: ActionId = 19;
    /// `hack_terminal`
    pub const ACT_HACK_TERMINAL: ActionId = 20;
    /// `rest`
    pub const ACT_REST: ActionId = 21;
    /// `meditate`
    pub const ACT_MEDITATE: ActionId = 22;
    /// `heal`
    pub const ACT_HEAL: ActionId = 23;
    /// `load_gun`
    pub const ACT_LOAD_GUN: ActionId = 24;
    /// `open_exit_gate`
    pub const ACT_OPEN_EXIT_GATE: ActionId = 25;
    /// `emergency_ration`
    pub const ACT_EMERGENCY_RATION: ActionId = 26;
    /// `sprint_corridor_to_armory`
    pub const ACT_SPRINT_CORRIDOR_TO_ARMORY: ActionId = 27;

    // Goal ids (registration order).
    /// Reach the exit.
    pub const GOAL_REACH_EXIT: GoalId = 0;
    /// Hack the lab terminal.
    pub const GOAL_HACK_TERMINAL: GoalId = 1;
    /// Restore generator and lights.
    pub const GOAL_RESTORE_POWER: GoalId = 2;
    /// Load the gun and wear armor.
    pub const GOAL_GEAR_UP: GoalId = 3;
    /// Health at least 80.
    pub const GOAL_HEALTHY: GoalId = 4;
    /// Have at least 60 rounds.
    pub const GOAL_FULL_AMMO: GoalId = 5;
    /// Open the exit gate.
    pub const GOAL_OPEN_EXIT: GoalId = 6;
    /// Be in the lab with terminal hacked and lights on.
    pub const GOAL_SECURE_LAB: GoalId = 7;

    /// Dynamic priority for [`GOAL_SECURE_LAB`]: grows with threat.
    fn secure_lab_priority(_ws: &WorldState, ctx: &Context) -> f32 {
        2.0 + ctx.threat
    }

    /// Builds the synthetic "base raid" domain.
    pub fn domain() -> Domain {
        let mut d = Domain::new();

        // Key and start door.
        d.add_action(action(
            "pickup_key",
            Condition::new().require(F_START).forbid(F_HAS_KEY),
            Effect::new().set(F_HAS_KEY),
            0.5,
        ));
        d.add_action(action(
            "unlock_door",
            Condition::new().forbid(F_DOOR_OPEN).require(F_HAS_KEY),
            Effect::new().set(F_DOOR_OPEN),
            0.5,
        ));

        // Movement: start <-> corridor <-> lab <-> exit, corridor <-> armory.
        d.add_action(action(
            "move_start_to_corridor",
            Condition::new().require(F_START).require(F_DOOR_OPEN),
            Effect::new().clear(F_START).set(F_CORRIDOR),
            1.0,
        ));
        d.add_action(action(
            "move_corridor_to_start",
            Condition::new().require(F_CORRIDOR),
            Effect::new().clear(F_CORRIDOR).set(F_START),
            1.0,
        ));

        d.add_action(action(
            "pickup_keycard",
            Condition::new().require(F_CORRIDOR).forbid(F_HAS_KEYCARD),
            Effect::new().set(F_HAS_KEYCARD),
            0.5,
        ));
        d.add_action(action(
            "pickup_tool",
            Condition::new().require(F_CORRIDOR).forbid(F_HAS_TOOL),
            Effect::new().set(F_HAS_TOOL),
            0.5,
        ));

        d.add_action(action(
            "move_corridor_to_lab",
            Condition::new().require(F_CORRIDOR),
            Effect::new().clear(F_CORRIDOR).set(F_LAB),
            1.5,
        ));
        d.add_action(action(
            "move_lab_to_corridor",
            Condition::new().require(F_LAB),
            Effect::new().clear(F_LAB).set(F_CORRIDOR),
            1.5,
        ));

        d.add_action(action(
            "move_corridor_to_armory",
            Condition::new().require(F_CORRIDOR).require(F_HAS_KEYCARD),
            Effect::new().clear(F_CORRIDOR).set(F_ARMORY),
            1.2,
        ));
        d.add_action(action(
            "move_armory_to_corridor",
            Condition::new().require(F_ARMORY),
            Effect::new().clear(F_ARMORY).set(F_CORRIDOR),
            1.2,
        ));

        d.add_action(action(
            "move_lab_to_exit",
            Condition::new().require(F_LAB).require(F_EXIT_GATE_OPEN),
            Effect::new().clear(F_LAB).set(F_EXIT),
            1.5,
        ));
        d.add_action(action(
            "move_exit_to_lab",
            Condition::new().require(F_EXIT),
            Effect::new().clear(F_EXIT).set(F_LAB),
            1.5,
        ));

        // Sprint variants: cheaper but consume energy.
        d.add_action(action(
            "sprint_start_to_corridor",
            Condition::new()
                .require(F_START)
                .require(F_DOOR_OPEN)
                .num_ge(N_ENERGY, 30.0),
            Effect::new()
                .clear(F_START)
                .set(F_CORRIDOR)
                .add(N_ENERGY, -30.0),
            0.6,
        ));
        d.add_action(action(
            "sprint_corridor_to_lab",
            Condition::new().require(F_CORRIDOR).num_ge(N_ENERGY, 30.0),
            Effect::new()
                .clear(F_CORRIDOR)
                .set(F_LAB)
                .add(N_ENERGY, -30.0),
            0.9,
        ));

        // Armory pickups.
        d.add_action(action(
            "pickup_armor",
            Condition::new().require(F_ARMORY).forbid(F_ARMOR_TAKEN),
            Effect::new().set(F_ARMOR_TAKEN),
            1.0,
        ));
        d.add_action(action(
            "put_on_armor",
            Condition::new().require(F_ARMOR_TAKEN).forbid(F_ARMOR_ON),
            Effect::new().set(F_ARMOR_ON),
            0.5,
        ));
        d.add_action(action(
            "pickup_ammo",
            Condition::new().require(F_ARMORY).num_lt(N_AMMO, 60.0),
            Effect::new().set(F_AMMO_TAKEN).add(N_AMMO, 30.0),
            0.5,
        ));
        d.add_action(action(
            "pickup_medkit",
            Condition::new().require(F_CORRIDOR).forbid(F_MEDKIT_TAKEN),
            Effect::new().set(F_MEDKIT_TAKEN).add(N_MEDKITS, 1.0),
            0.5,
        ));

        // Lab utilities.
        d.add_action(action(
            "turn_on_generator",
            Condition::new().require(F_LAB).forbid(F_GENERATOR_ON),
            Effect::new().set(F_GENERATOR_ON),
            1.0,
        ));
        d.add_action(action(
            "switch_lights",
            Condition::new().require(F_GENERATOR_ON).forbid(F_LIGHTS_ON),
            Effect::new().set(F_LIGHTS_ON),
            0.3,
        ));
        d.add_action(action(
            "hack_terminal",
            Condition::new()
                .require(F_LAB)
                .require(F_HAS_TOOL)
                .require(F_GENERATOR_ON)
                .forbid(F_TERMINAL_HACKED)
                .num_ge(N_ENERGY, 20.0),
            Effect::new().set(F_TERMINAL_HACKED).add(N_ENERGY, -20.0),
            1.5,
        ));
        d.add_action(action(
            "rest",
            Condition::new().num_lt(N_ENERGY, 60.0),
            Effect::new().set_num(N_ENERGY, 100.0),
            2.0,
        ));
        d.add_action(action(
            "meditate",
            Condition::new().num_lt(N_ENERGY, 100.0),
            Effect::new().add(N_ENERGY, 25.0),
            1.5,
        ));
        d.add_action(action(
            "heal",
            Condition::new().num_lt(N_HP, 70.0).num_ge(N_MEDKITS, 1.0),
            Effect::new().add(N_HP, 50.0).add(N_MEDKITS, -1.0),
            1.0,
        ));
        d.add_action(action(
            "load_gun",
            Condition::new().forbid(F_GUN_LOADED).num_ge(N_AMMO, 10.0),
            Effect::new().set(F_GUN_LOADED).add(N_AMMO, -10.0),
            1.0,
        ));
        d.add_action(action(
            "open_exit_gate",
            Condition::new()
                .require(F_LAB)
                .require(F_TERMINAL_HACKED)
                .forbid(F_EXIT_GATE_OPEN),
            Effect::new().set(F_EXIT_GATE_OPEN),
            0.5,
        ));
        d.add_action(action(
            "emergency_ration",
            Condition::new().num_lt(N_HP, 80.0),
            Effect::new().add(N_HP, 10.0),
            3.0,
        ));
        d.add_action(action(
            "sprint_corridor_to_armory",
            Condition::new()
                .require(F_CORRIDOR)
                .require(F_HAS_KEYCARD)
                .num_ge(N_ENERGY, 30.0),
            Effect::new()
                .clear(F_CORRIDOR)
                .set(F_ARMORY)
                .add(N_ENERGY, -30.0),
            0.7,
        ));

        // Goals.
        d.add_goal(
            GoalDef::new("reach_exit")
                .condition(Condition::new().require(F_EXIT))
                .priority(10.0),
        );
        d.add_goal(
            GoalDef::new("hack_terminal")
                .condition(Condition::new().require(F_TERMINAL_HACKED))
                .priority(8.0),
        );
        d.add_goal(
            GoalDef::new("restore_power")
                .condition(
                    Condition::new()
                        .require(F_GENERATOR_ON)
                        .require(F_LIGHTS_ON),
                )
                .priority(7.0),
        );
        d.add_goal(
            GoalDef::new("gear_up")
                .condition(Condition::new().require(F_GUN_LOADED).require(F_ARMOR_ON))
                .priority(6.0),
        );
        d.add_goal(
            GoalDef::new("healthy")
                .condition(Condition::new().num_ge(N_HP, 80.0))
                .priority(5.0),
        );
        d.add_goal(
            GoalDef::new("full_ammo")
                .condition(Condition::new().num_ge(N_AMMO, 60.0))
                .priority(4.0),
        );
        d.add_goal(
            GoalDef::new("open_exit")
                .condition(Condition::new().require(F_EXIT_GATE_OPEN))
                .priority(3.0),
        );
        d.add_goal(
            GoalDef::new("secure_lab")
                .condition(
                    Condition::new()
                        .require(F_LAB)
                        .require(F_TERMINAL_HACKED)
                        .require(F_LIGHTS_ON),
                )
                .priority_fn(secure_lab_priority),
        );

        d
    }

    /// Generates a deterministic world state and goal for an agent index/seed.
    pub fn agent(seed: u64) -> (WorldState, GoalId) {
        let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1234_5678_9abc_def1;
        s |= 1;
        let mut next = || xorshift(&mut s);

        let mut ws = WorldState::new();
        let locs = [F_START, F_CORRIDOR, F_LAB, F_ARMORY, F_EXIT];
        ws.set_fact(locs[(next() % locs.len() as u64) as usize]);
        ws.set_num(N_HP, 30.0 + (next() % 71) as f32);
        ws.set_num(N_AMMO, (next() % 81) as f32);
        ws.set_num(N_ENERGY, 20.0 + (next() % 81) as f32);
        ws.set_num(N_MEDKITS, 1.0 + (next() % 2) as f32);

        let flags = next();
        ws.set_fact_to(F_DOOR_OPEN, flags & 1 == 0);
        ws.set_fact_to(F_HAS_KEY, flags & 2 == 0);
        ws.set_fact_to(F_HAS_KEYCARD, flags & 4 == 0);
        ws.set_fact_to(F_HAS_TOOL, flags & 8 == 0);
        ws.set_fact_to(F_ARMOR_TAKEN, flags & 16 == 0);
        ws.set_fact_to(F_AMMO_TAKEN, flags & 32 == 0);
        ws.set_fact_to(F_MEDKIT_TAKEN, flags & 64 == 0);
        ws.set_fact_to(F_GENERATOR_ON, flags & 128 == 0);

        let goal = (next() % GOAL_COUNT as u64) as GoalId;
        (ws, goal)
    }

    /// Generates a deterministic context for an agent index/seed.
    pub fn context(seed: u64) -> Context {
        Context {
            agent_id: seed,
            threat: ((seed % 100) as f32) / 100.0,
            params: [(seed % 7) as f32, 0.0, 0.0, 0.0],
        }
    }
}

/// Builds the synthetic "base raid" domain.
pub fn synthetic_domain() -> Domain {
    synthetic::domain()
}

/// Generates a deterministic synthetic agent `(ws, goal)` for `seed`.
pub fn synthetic_agent(seed: u64) -> (WorldState, GoalId) {
    synthetic::agent(seed)
}

/// Generates a deterministic synthetic context for `seed`.
pub fn synthetic_context(seed: u64) -> Context {
    synthetic::context(seed)
}

/// "Stalker" demo domain: patrol → detect enemy → combat → cover/reload/heal → resume.
pub mod stalker {
    use super::*;

    /// Number of actions in [`super::stalker_domain`].
    pub const ACTION_COUNT: usize = 9;
    /// Number of goals in [`super::stalker_domain`].
    pub const GOAL_COUNT: usize = 4;

    /// Enemy/target is known (set by perception).
    pub const F_HAS_TARGET: Fact = 0;
    /// Currently in combat.
    pub const F_IN_COMBAT: Fact = 1;
    /// Currently in cover.
    pub const F_IN_COVER: Fact = 2;
    /// Enemy neutralized.
    pub const F_ENEMY_DEAD: Fact = 3;
    /// At the patrol waypoint.
    pub const F_AT_POINT: Fact = 4;
    /// Patrol cycle completed.
    pub const F_PATROL_DONE: Fact = 5;

    /// Own health.
    pub const N_HP: NumSlot = 0;
    /// Own ammo.
    pub const N_AMMO: NumSlot = 1;
    /// Enemy health (numeric model of the firefight).
    pub const N_ENEMY_HP: NumSlot = 2;
    /// Medkits carried.
    pub const N_MEDKITS: NumSlot = 3;

    /// `go_to_patrol_point`
    pub const ACT_GO_TO_POINT: ActionId = 0;
    /// `complete_patrol`
    pub const ACT_COMPLETE_PATROL: ActionId = 1;
    /// `enter_combat`
    pub const ACT_ENTER_COMBAT: ActionId = 2;
    /// `take_cover`
    pub const ACT_TAKE_COVER: ActionId = 3;
    /// `shoot_enemy`
    pub const ACT_SHOOT_ENEMY: ActionId = 4;
    /// `finish_enemy`
    pub const ACT_FINISH_ENEMY: ActionId = 5;
    /// `reload`
    pub const ACT_RELOAD: ActionId = 6;
    /// `heal`
    pub const ACT_HEAL: ActionId = 7;
    /// `resume_patrol`
    pub const ACT_RESUME_PATROL: ActionId = 8;

    /// `kill_enemy`
    pub const GOAL_KILL_ENEMY: GoalId = 0;
    /// `heal_self`
    pub const GOAL_HEAL: GoalId = 1;
    /// `patrol`
    pub const GOAL_PATROL: GoalId = 2;
    /// `take_cover` (interrupt when hurt in combat)
    pub const GOAL_TAKE_COVER: GoalId = 3;

    /// Shooting is cheaper from cover (dynamic cost).
    fn shoot_cost(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.get_fact(F_IN_COVER) {
            0.8
        } else {
            1.5
        }
    }

    fn kill_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.get_fact(F_HAS_TARGET) && !ws.get_fact(F_ENEMY_DEAD) {
            100.0
        } else {
            0.0
        }
    }

    fn heal_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.num(N_HP) < 40.0 {
            150.0
        } else {
            0.0
        }
    }

    fn patrol_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if !ws.get_fact(F_HAS_TARGET) && !ws.get_fact(F_IN_COMBAT) {
            10.0
        } else {
            0.0
        }
    }

    fn cover_priority(ws: &WorldState, _ctx: &Context) -> f32 {
        if ws.get_fact(F_IN_COMBAT) && !ws.get_fact(F_IN_COVER) && ws.num(N_HP) < 60.0 {
            120.0
        } else {
            0.0
        }
    }

    /// Builds the "stalker" demo domain.
    pub fn domain() -> Domain {
        let mut d = Domain::new();

        d.add_action(action(
            "go_to_patrol_point",
            Condition::new().forbid(F_PATROL_DONE),
            Effect::new().set(F_AT_POINT),
            2.0,
        ));
        d.add_action(action(
            "complete_patrol",
            Condition::new().require(F_AT_POINT).forbid(F_PATROL_DONE),
            Effect::new().set(F_PATROL_DONE).clear(F_AT_POINT),
            1.0,
        ));
        d.add_action(action(
            "enter_combat",
            Condition::new().require(F_HAS_TARGET).forbid(F_IN_COMBAT),
            Effect::new().set(F_IN_COMBAT),
            0.5,
        ));
        d.add_action(action(
            "take_cover",
            Condition::new().require(F_IN_COMBAT).forbid(F_IN_COVER),
            Effect::new().set(F_IN_COVER),
            1.0,
        ));
        d.add_action(
            ActionDef::new("shoot_enemy")
                .pre(
                    Condition::new()
                        .require(F_IN_COMBAT)
                        .require(F_HAS_TARGET)
                        .forbid(F_ENEMY_DEAD)
                        .num_gt(N_ENEMY_HP, 0.0)
                        .num_ge(N_AMMO, 5.0),
                )
                .eff(Effect::new().add(N_ENEMY_HP, -34.0).add(N_AMMO, -5.0))
                .cost_fn(shoot_cost)
                .executor(ExecutorKind::Native),
        );
        d.add_action(action(
            "finish_enemy",
            Condition::new()
                .require(F_HAS_TARGET)
                .forbid(F_ENEMY_DEAD)
                .num_le(N_ENEMY_HP, 0.0),
            Effect::new()
                .set(F_ENEMY_DEAD)
                .clear(F_IN_COMBAT)
                .clear(F_IN_COVER)
                .clear(F_HAS_TARGET),
            0.5,
        ));
        d.add_action(action(
            "reload",
            Condition::new().num_lt(N_AMMO, 30.0),
            Effect::new().set_num(N_AMMO, 30.0),
            2.0,
        ));
        d.add_action(action(
            "heal",
            Condition::new().num_lt(N_HP, 40.0).num_ge(N_MEDKITS, 1.0),
            Effect::new().set_num(N_HP, 80.0).add(N_MEDKITS, -1.0),
            1.5,
        ));
        d.add_action(action(
            "resume_patrol",
            Condition::new()
                .require(F_ENEMY_DEAD)
                .forbid(F_IN_COMBAT)
                .forbid(F_PATROL_DONE),
            Effect::new()
                .set(F_PATROL_DONE)
                .clear(F_ENEMY_DEAD)
                .clear(F_HAS_TARGET)
                .clear(F_AT_POINT),
            1.0,
        ));

        d.add_goal(
            GoalDef::new("kill_enemy")
                .condition(
                    Condition::new()
                        .require(F_ENEMY_DEAD)
                        .forbid(F_IN_COMBAT)
                        .forbid(F_HAS_TARGET),
                )
                .priority_fn(kill_priority)
                .interrupt(true),
        );
        d.add_goal(
            GoalDef::new("heal_self")
                .condition(Condition::new().num_ge(N_HP, 70.0))
                .priority_fn(heal_priority)
                .interrupt(true),
        );
        d.add_goal(
            GoalDef::new("patrol")
                .condition(Condition::new().require(F_PATROL_DONE))
                .priority_fn(patrol_priority),
        );
        d.add_goal(
            GoalDef::new("take_cover")
                .condition(Condition::new().require(F_IN_COVER))
                .priority_fn(cover_priority)
                .interrupt(true),
        );

        d
    }

    /// Creates a stalker state with the given numeric variables and all facts clear.
    pub fn ws(hp: f32, ammo: f32, enemy_hp: f32, medkits: f32) -> WorldState {
        let mut ws = WorldState::new();
        ws.set_num(N_HP, hp);
        ws.set_num(N_AMMO, ammo);
        ws.set_num(N_ENEMY_HP, enemy_hp);
        ws.set_num(N_MEDKITS, medkits);
        ws
    }
}

/// Builds the "stalker" demo domain.
pub fn stalker_domain() -> Domain {
    stalker::domain()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::CostDef;

    #[test]
    fn demo_domain_shapes() {
        let d = synthetic_domain();
        assert_eq!(d.actions().len(), synthetic::ACTION_COUNT);
        assert_eq!(d.goals().len(), synthetic::GOAL_COUNT);
        assert_eq!(synthetic::ACTION_COUNT, 28);
        assert_eq!(synthetic::GOAL_COUNT, 8);
        // Every exported action id resolves to a distinct action.
        for id in 0..synthetic::ACTION_COUNT as ActionId {
            assert!(d.action(id).is_some(), "missing synthetic action {id}");
            assert_eq!(d.action(id).unwrap().id(), id);
        }
        assert_eq!(
            d.action(synthetic::ACT_PICKUP_KEY).unwrap().name,
            "pickup_key"
        );
        assert_eq!(
            d.action(synthetic::ACT_SPRINT_CORRIDOR_TO_ARMORY)
                .unwrap()
                .name,
            "sprint_corridor_to_armory"
        );

        let s = stalker_domain();
        assert_eq!(s.actions().len(), stalker::ACTION_COUNT);
        assert_eq!(s.goals().len(), stalker::GOAL_COUNT);
        assert_eq!(
            s.action(stalker::ACT_SHOOT_ENEMY).unwrap().name,
            "shoot_enemy"
        );
        assert_eq!(
            s.action(stalker::ACT_RESUME_PATROL).unwrap().name,
            "resume_patrol"
        );
        assert!(matches!(
            s.action(stalker::ACT_SHOOT_ENEMY).unwrap().cost,
            CostDef::Dynamic(_)
        ));
        assert!(matches!(
            s.action(stalker::ACT_RELOAD).unwrap().cost,
            CostDef::Static(_)
        ));
    }

    #[test]
    fn synthetic_agent_is_deterministic_and_varies() {
        let a = synthetic_agent(1);
        let b = synthetic_agent(1);
        assert_eq!(a.0, b.0);
        assert_eq!(a.1, b.1);
        let mut goals = std::collections::HashSet::new();
        for seed in 0..64u64 {
            let (ws, g) = synthetic_agent(seed);
            assert!(g < synthetic::GOAL_COUNT as GoalId);
            goals.insert(g);
            // Exactly one location fact is set.
            let locs = [
                synthetic::F_START,
                synthetic::F_CORRIDOR,
                synthetic::F_LAB,
                synthetic::F_ARMORY,
                synthetic::F_EXIT,
            ];
            assert_eq!(locs.iter().filter(|&&f| ws.get_fact(f)).count(), 1);
        }
        assert_eq!(
            goals.len(),
            synthetic::GOAL_COUNT,
            "all goals are generated"
        );
    }
}
