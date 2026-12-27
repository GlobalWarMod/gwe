//! Adapter: canonical state of a live `WorldSim` (plan 93, D1 + D2).
//!
//! Captures everything reachable through the public API of `gwe-sim` (no
//! working crate was changed for this): per-agent positions, velocities,
//! goals, combat state, navigation order/ticket state, GOAP brain, planner
//! context and world view; world-level tick counters, workload, contact
//! report/totals, planner budgets, optional ALife/Lua bridge counters and the
//! physics character state of every capsule.
//!
//! Not reachable through the public API and therefore not captured (reported
//! as a limitation of D1/D2):
//! * per-agent RNG stream state (`WorldSim::agents[i].rng` is private);
//! * internal navigation queue details (`nav_ticket_next`, graph revision,
//!   per-request retry/timestamps) beyond the exposed ticket and backlog;
//! * player and inventory state (they live outside `gwe-sim`);
//! * script/Lua delivery cursor (only pending timer count is exposed);
//! * wall-clock diagnostics (phase times, ALife/contact step ms, `ms_total`).
//!
//! Presentation-only motion tracking (interpolation snapshots `prev`/`curr`,
//! model `yaw`, `motion.epoch`, `motion.corrections`, animation `path`) is
//! deliberately excluded: plan 93 §5 D2 item 3 puts it into the presentation
//! result, and a snapshot restore intentionally resets it. Gameplay-relevant
//! motion state (`actual_speed`, `move_intent`, `travel_speed`) is captured.

use crate::state::{AgentState, Field, Scalar, TickSnapshot};
use gwe_physics::{CharacterId, PhysicsWorld};
use gwe_sim::sim::{PhysCharacter, WorldSim};

/// Version of the captured field set. Bump whenever a field is added, renamed
/// or removed; the value is part of the hashed state.
pub const CAPTURE_SCHEMA: &str = "gwe-sim-capture-v1";

macro_rules! world_fields {
    ($snap:ident, $prefix:literal, $src:ident, $($name:ident),+ $(,)?) => {
        $( $snap.set_world(concat!($prefix, stringify!($name)), $src.$name); )+
    };
}

fn opt_f32(value: Option<f32>) -> Scalar {
    value.map_or(Scalar::Empty, Scalar::from)
}

fn opt_u32(value: Option<u32>) -> Scalar {
    value.map_or(Scalar::Empty, Scalar::U32)
}

fn push_xyz(out: &mut Vec<Field>, prefix: &str, value: Option<gwe_core::Vec3>) {
    match value {
        Some(v) => {
            out.push(Field::new(format!("{prefix}.x"), v.x));
            out.push(Field::new(format!("{prefix}.y"), v.y));
            out.push(Field::new(format!("{prefix}.z"), v.z));
        }
        None => {
            for axis in ["x", "y", "z"] {
                out.push(Field::new(format!("{prefix}.{axis}"), Scalar::Empty));
            }
        }
    }
}

/// Canonical snapshot of `sim` at its current tick (`sim.tick`).
///
/// Takes `&mut WorldSim` only because the ECS `World::query` used to read the
/// physics characters requires a mutable borrow; the simulation state itself
/// is not modified.
pub fn capture(sim: &mut WorldSim) -> TickSnapshot {
    let mut snap = TickSnapshot::new(sim.tick);

    snap.set_world("capture.schema", Scalar::Text(CAPTURE_SCHEMA));
    snap.set_world("sim.agents", sim.agent_count() as u64);
    snap.set_world("sim.combat_enabled", sim.combat_enabled());
    snap.set_world("sim.nav_available", sim.nav_available());
    snap.set_world("sim.moving_count", sim.moving_count() as u64);
    snap.set_world("sim.agents_without_goal", sim.agents_without_goal() as u64);
    snap.set_world("sim.speed_source", Scalar::Text(sim.speed_source()));

    let counters = &sim.counters;
    world_fields!(
        snap, "counters.", counters,
        planned, solved, failed, deferred, deferred_sum, no_goal, planned_max, expansions,
        executed, reached, replans, starts, arrivals, stuck, moving_last, grounded, resnapped,
        samples, collisions, raycasts, ray_hits, alerts, wounds, heals, kills, move_errors,
        nav_requests, nav_queries, nav_solved, nav_failed, nav_fallback, nav_queries_max,
        nav_backlog, nav_backlog_sum, nav_path_nodes, nav_path_len_m, nav_expansions,
        nav_stuck_path, nav_stuck_wait, nav_stuck_plain, nav_reroutes, nav_path_steep, shots,
        hits, damage_total, deaths, combat_los, combat_los_blocked, retreats, scheme_eval,
        scheme_switches, scheme_arrivals, ecs_writes, nav_binds, nav_prep_deferred,
        nav_retry_wait, nav_fail_no_start, nav_fail_no_goal, nav_fail_disconnected,
        nav_fail_budget, nav_fail_blocked, nav_fail_cancelled,
    );

    let workload = sim.workload();
    world_fields!(
        snap, "workload.", workload,
        tick, agents_total, agents_alive, agents_online, active_bodies, planned_ever,
        with_plan, plan_processed, plan_solved, plan_failed, plan_no_goal, plan_external,
        plan_eligible, plan_backlog, plan_backlog_age_max, nav_waiting, nav_pending_age_max,
        nav_processed, in_combat, moved, unique_agents, unique_planned_ever, bodies_requested,
        bodies_moved_physics, bodies_grounded, bodies_collisions, bodies_colliding, ecs_writes,
    );

    let contacts = sim.last_contact_report();
    world_fields!(
        snap, "contacts.", contacts,
        active, moved, candidates, colliding, crossing, corrections, wall_rejected,
        ground_rejected, wall_checks, residual_pairs, max_pen_before, max_pen_after,
        iterations, long_moves, invalid_inputs, budget_rejected,
    );

    let totals = sim.contact_totals();
    world_fields!(
        snap, "contacts.total.", totals,
        candidates, colliding, crossing, corrections, wall_rejected, ground_rejected,
        wall_checks, residual_pairs, max_pen_before, max_pen_after, ticks_with_contacts,
        long_moves, invalid_inputs, budget_rejected,
    );

    let brains = &sim.brains;
    snap.set_world("brains.len", brains.len() as u64);
    let budget = brains.plan_budget();
    world_fields!(snap, "brains.budget.", budget, time_budget_us);
    snap.set_world("brains.budget.chunk", budget.chunk as u64);

    snap.set_world("brains.budget.max_plans_per_tick", budget.max_plans_per_tick as u64);
    let (plan_interval, exec_interval) = brains.reduced_intervals();
    snap.set_world("brains.reduced.plan_interval", plan_interval);
    snap.set_world("brains.reduced.exec_interval", exec_interval);

    match sim.alife() {
        Some(alife) => {
            snap.set_world("alife.present", true);
            snap.set_world("alife.steps", alife.steps);
            snap.set_world("alife.online_squads_last", alife.online_squads_last);
            snap.set_world("alife.online_agents_last", alife.online_agents_last);
            snap.set_world("alife.orders_issued", alife.orders_issued);
            snap.set_world("alife.bound_agents", alife.bound_agents);
            snap.set_world("alife.member_deficit", alife.member_deficit);
            snap.set_world("alife.member_deficit_total", alife.member_deficit_total);
            snap.set_world("alife.leader_substitutes", alife.leader_substitutes);
            snap.set_world("alife.bindings_lost", alife.bindings_lost);
            snap.set_world("alife.orders_skipped", alife.orders_skipped);
            snap.set_world("alife.offline_moves", alife.offline_moves);
            snap.set_world("alife.arrivals", alife.arrivals);
            snap.set_world("alife.jobs_changed", alife.jobs_changed);
            snap.set_world("alife.online_entered", alife.online_entered);
            snap.set_world("alife.online_left", alife.online_left);
            snap.set_world("alife.jobs_last", alife.jobs_last.to_vec());
            snap.set_world("alife.squad_bound", alife.squad_bound.clone());
            snap.set_world("alife.squad_attempts", alife.squad_attempts.clone());
            snap.set_world("alife.squad_orders", alife.squad_orders.clone());
        }
        None => {
            snap.set_world("alife.present", false);
        }
    }

    match sim.lua() {
        Some(lua) => {
            snap.set_world("lua.present", true);
            snap.set_world("lua.pending_timers", lua.pending_timers() as u64);
        }
        None => {
            snap.set_world("lua.present", false);
        }
    }

    // Physics capsule state of every character (position, vertical velocity,
    // grounded): the controller state the S1 divergence in plan 93 was about.
    let mut characters: Vec<(u32, gwe_physics::CharacterState)> = {
        let mut query = sim.world.query::<&PhysCharacter>();
        query
            .iter(&sim.world)
            .filter_map(|phys| {
                sim.physics
                    .character_state(CharacterId(phys.0))
                    .map(|state| (phys.0, state))
            })
            .collect()
    };
    characters.sort_by_key(|(character, _)| *character);
    for (character, state) in &characters {
        let prefix = format!("physics.char.{character}");
        snap.set_world(format!("{prefix}.x"), state.position.x);
        snap.set_world(format!("{prefix}.y"), state.position.y);
        snap.set_world(format!("{prefix}.z"), state.position.z);
        snap.set_world(format!("{prefix}.vertical_velocity"), state.vertical_velocity);
        snap.set_world(format!("{prefix}.grounded"), state.grounded);
    }

    for index in 0..sim.agent_count() {
        let Some(key) = sim.agent_identity(index) else {
            continue;
        };
        let mut fields: Vec<Field> = Vec::new();
        fields.push(Field::new("removed", sim.agent_removed(index)));
        push_xyz(&mut fields, "position", sim.agent_position(index));
        push_xyz(&mut fields, "velocity", sim.agent_velocity(index));
        push_xyz(&mut fields, "goal", sim.agent_goal(index));
        fields.push(Field::new("speed", opt_f32(sim.agent_speed(index))));
        fields.push(Field::new("travel_speed", opt_f32(sim.agent_travel_speed(index))));
        fields.push(Field::new("actual_speed", opt_f32(sim.agent_actual_speed(index))));
        fields.push(Field::new("move_intent", sim.agent_move_intent(index)));
        fields.push(Field::new("squad", sim.agent_squad(index)));

        let target = sim
            .agent_combat_target(index)
            .and_then(|target_index| sim.agent_identity(target_index));
        fields.push(Field::new(
            "combat.target.id",
            opt_u32(target.map(|key| key.0)),
        ));
        fields.push(Field::new(
            "combat.target.gen",
            opt_u32(target.map(|key| key.1)),
        ));
        fields.push(Field::new("combat.team", u32::from(sim.agent_team(index))));
        fields.push(Field::new("alive", sim.agent_alive(index)));
        fields.push(Field::new("hp", sim.agent_hp(index)));
        fields.push(Field::new("ammo", sim.agent_ammo(index)));
        fields.push(Field::new(
            "attitude",
            sim.agent_attitude(index).map(|attitude| attitude.as_str()),
        ));
        fields.push(Field::new("attitude_score", sim.agent_attitude_score(index)));

        fields.push(Field::new("nav.pending", sim.agent_nav_pending(index)));
        fields.push(Field::new("nav.ticket", sim.agent_nav_ticket(index)));
        let (search_failures, exec_failures) = sim.agent_nav_failures(index);
        fields.push(Field::new("nav.fail.search", search_failures));
        fields.push(Field::new("nav.fail.exec", exec_failures));
        fields.push(Field::new(
            "nav.path_nodes",
            sim.agent_path_nodes(index) as u32,
        ));
        fields.push(Field::new("nav.has_order", sim.agent_has_order(index)));
        fields.push(Field::new("nav.order_paused", sim.agent_order_paused(index)));
        fields.push(Field::new(
            "nav.order_failure",
            sim.agent_order_failure(index).map(|reason| reason as u32),
        ));

        fields.push(Field::new(
            "goap.tier",
            opt_u32(sim.brains.tier(index).map(|tier| tier as u32)),
        ));
        match sim.brains.brain(index) {
            Some(brain) => {
                fields.push(Field::new("goap.present", true));
                fields.push(Field::new("goap.dirty", brain.dirty));
                fields.push(Field::new("goap.goal", opt_u32(brain.goal)));
                fields.push(Field::new("goap.step", brain.step as u32));
                fields.push(Field::new("goap.plan", brain.plan.clone()));
                fields.push(Field::new(
                    "goap.ws.facts",
                    brain.ws.fact_words().to_vec(),
                ));
                fields.push(Field::new(
                    "goap.ws.nums",
                    Scalar::F32Seq(brain.ws.num_vals().iter().map(|v| v.to_bits()).collect()),
                ));
            }
            None => {
                fields.push(Field::new("goap.present", false));
            }
        }
        if let Some(ctx) = sim.brains.ctx(index) {
            fields.push(Field::new("goap.ctx.agent_id", ctx.agent_id));
            fields.push(Field::new("goap.ctx.threat", ctx.threat));
            fields.push(Field::new(
                "goap.ctx.params",
                Scalar::F32Seq(ctx.params.iter().map(|v| v.to_bits()).collect()),
            ));
        }

        snap.push_agent(AgentState { key, fields });
    }

    snap.canonicalize();
    snap
}
