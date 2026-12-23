//! Demo simulation systems.
//!
//! Every system iterates its query with `par_iter`/`par_iter_mut`, so entity processing is
//! data-parallel on the Bevy compute task pool. Systems only touch their own entities' data, hence
//! the result does not depend on thread scheduling.

use bevy_ecs::prelude::*;

use crate::components::{Agent, AgentState, AiConfig, FixedDelta, Goal, HealthRegen, Position, Velocity};

/// Integrates velocity into position: `pos += vel * dt`.
pub fn integrate_movement(dt: Res<FixedDelta>, mut query: Query<(&mut Position, &Velocity)>) {
    let _z = gwe_profiler::zone!("sim/system/integrate_movement");
    let step = dt.0;
    query
        .par_iter_mut()
        .for_each(move |(mut position, velocity)| {
            position.0 += velocity.0 * step;
        });
}

/// Demo AI stub: derives the agent state from health and distance to its [`Goal`].
///
/// * health fraction `<= flee_health_fraction` -> [`AgentState::Flee`];
/// * distance to goal `<= combat_range` -> [`AgentState::Combat`];
/// * otherwise -> [`AgentState::Patrol`].
pub fn ai_step(config: Res<AiConfig>, mut query: Query<(&Position, &Goal, &mut Agent)>) {
    let _z = gwe_profiler::zone!("sim/system/ai_step");
    let combat_range = config.combat_range;
    let flee_fraction = config.flee_health_fraction;
    query
        .par_iter_mut()
        .for_each(move |(position, goal, mut agent)| {
            let next = if agent.hp <= agent.max_hp * flee_fraction {
                AgentState::Flee
            } else if position.0.distance(goal.0) <= combat_range {
                AgentState::Combat
            } else {
                AgentState::Patrol
            };
            if agent.state != next {
                agent.state = next;
            }
        });
}

/// Regenerates health up to `max_hp`. Dead agents (`hp <= 0`) are not regenerated.
pub fn regenerate_health(
    dt: Res<FixedDelta>,
    regen: Res<HealthRegen>,
    mut query: Query<&mut Agent>,
) {
    let _z = gwe_profiler::zone!("sim/system/regenerate_health");
    let amount = regen.hp_per_second * dt.0;
    query.par_iter_mut().for_each(move |mut agent| {
        if agent.hp > 0.0 && agent.hp < agent.max_hp {
            agent.hp = (agent.hp + amount).min(agent.max_hp);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GameWorld;
    use gwe_core::{EntityId, Vec3};

    fn agent_at(
        world: &mut GameWorld,
        position: Vec3,
        velocity: Vec3,
        goal: Vec3,
        hp: f32,
    ) -> bevy_ecs::entity::Entity {
        world.world_mut().spawn((
            Position(position),
            Velocity(velocity),
            Goal(goal),
            Agent::new(EntityId::new(0), 100.0).with_hp(hp),
        )).id()
    }

    fn agent_of(world: &GameWorld, entity: bevy_ecs::entity::Entity) -> Agent {
        world.world().get::<Agent>(entity).unwrap().clone()
    }

    fn position_of(world: &GameWorld, entity: bevy_ecs::entity::Entity) -> Vec3 {
        world.world().get::<Position>(entity).unwrap().0
    }

    #[test]
    fn movement_integrates_velocity() {
        let mut gw = GameWorld::new();
        let e = agent_at(&mut gw, Vec3::ZERO, Vec3::new(1.0, 2.0, -3.0), Vec3::new(100.0, 0.0, 0.0), 100.0);
        gw.add_system(integrate_movement.in_set(crate::SimSet::Movement));
        for _ in 0..60 {
            gw.run_tick();
        }
        let expected = Vec3::new(1.0, 2.0, -3.0);
        let actual = position_of(&gw, e);
        assert!((actual - expected).length() < 1e-3, "{actual:?} vs {expected:?}");
    }

    #[test]
    fn movement_uses_fixed_delta_from_clock() {
        let mut gw = GameWorld::with_clock(gwe_core::SimClock::new(30));
        let e = agent_at(&mut gw, Vec3::ZERO, Vec3::X, Vec3::new(100.0, 0.0, 0.0), 100.0);
        gw.add_system(integrate_movement);
        for _ in 0..30 {
            gw.run_tick();
        }
        // 30 ticks at 30 Hz = 1 second of simulated time.
        assert!((position_of(&gw, e) - Vec3::X).length() < 1e-4);
    }

    #[test]
    fn stationary_agent_stays_put() {
        let mut gw = GameWorld::new();
        let e = agent_at(&mut gw, Vec3::new(3.0, 4.0, 5.0), Vec3::ZERO, Vec3::ZERO, 100.0);
        gw.add_system(integrate_movement);
        for _ in 0..10 {
            gw.run_tick();
        }
        assert_eq!(position_of(&gw, e), Vec3::new(3.0, 4.0, 5.0));
    }

    #[test]
    fn health_regen_clamps_to_max_and_skips_dead() {
        let mut gw = GameWorld::new();
        let hurt = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 98.0);
        let almost_full = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 99.9);
        let dead = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 0.0);
        let full = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 100.0);
        gw.add_system(regenerate_health);

        // 60 ticks = 1 s -> +2 hp at the default 2 hp/s.
        for _ in 0..60 {
            gw.run_tick();
        }
        assert!((agent_of(&gw, hurt).hp - 100.0).abs() < 1e-3);
        assert_eq!(agent_of(&gw, almost_full).hp, 100.0);
        assert_eq!(agent_of(&gw, dead).hp, 0.0);
        assert_eq!(agent_of(&gw, full).hp, 100.0);
    }

    #[test]
    fn health_regen_accumulates_over_partial_time() {
        let mut gw = GameWorld::new();
        gw.world_mut().insert_resource(HealthRegen { hp_per_second: 60.0 });
        let e = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 50.0);
        gw.add_system(regenerate_health);
        for _ in 0..10 {
            gw.run_tick();
        }
        // 60 hp/s at 1/60 s per tick = 1 hp per tick.
        assert!((agent_of(&gw, e).hp - 60.0).abs() < 1e-3, "hp={}", agent_of(&gw, e).hp);
    }

    #[test]
    fn ai_switches_state_by_distance() {
        let mut gw = GameWorld::new();
        let far = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::new(100.0, 0.0, 0.0), 100.0);
        let near = agent_at(&mut gw, Vec3::new(3.0, 4.0, 0.0), Vec3::ZERO, Vec3::ZERO, 100.0);
        gw.add_system(ai_step);
        assert_eq!(agent_of(&gw, far).state, AgentState::Idle);
        gw.run_tick();
        assert_eq!(agent_of(&gw, far).state, AgentState::Patrol);
        assert_eq!(agent_of(&gw, near).state, AgentState::Combat);
    }

    #[test]
    fn ai_switches_to_flee_when_health_is_low() {
        let mut gw = GameWorld::new();
        // Close to the goal, but low health: flee must win.
        let low = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 20.0);
        let threshold = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 25.0);
        let healthy = agent_at(&mut gw, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, 26.0);
        gw.add_system(ai_step);
        gw.run_tick();
        assert_eq!(agent_of(&gw, low).state, AgentState::Flee);
        assert_eq!(agent_of(&gw, threshold).state, AgentState::Flee);
        assert_eq!(agent_of(&gw, healthy).state, AgentState::Combat);
    }

    #[test]
    fn ai_transitions_when_agent_walks_into_combat_range() {
        let mut gw = GameWorld::new();
        let e = agent_at(&mut gw, Vec3::ZERO, Vec3::new(10.0, 0.0, 0.0), Vec3::new(8.0, 0.0, 0.0), 100.0);
        gw.add_system(integrate_movement.in_set(crate::SimSet::Movement))
            .add_system(ai_step.in_set(crate::SimSet::Ai));
        gw.run_tick();
        // After one tick pos = 10/60 = 0.17, distance to goal 8 is 7.83 -> patrol.
        assert_eq!(agent_of(&gw, e).state, AgentState::Patrol);
        // After 18 ticks pos = 3.0, distance to goal 8 is 5.0 -> enters combat.
        for _ in 0..17 {
            gw.run_tick();
        }
        assert!((position_of(&gw, e).x - 3.0).abs() < 1e-3);
        assert_eq!(agent_of(&gw, e).state, AgentState::Combat);
        // Keep walking past the goal: distance grows again -> back to patrol.
        for _ in 0..72 {
            gw.run_tick();
        }
        assert!(position_of(&gw, e).x > 13.0, "x={}", position_of(&gw, e).x);
        assert_eq!(agent_of(&gw, e).state, AgentState::Patrol);
    }

    #[test]
    fn full_demo_chain_runs_in_order() {
        let mut gw = GameWorld::new();
        gw.add_system(integrate_movement.in_set(crate::SimSet::Movement))
            .add_system(ai_step.in_set(crate::SimSet::Ai))
            .add_system(regenerate_health.in_set(crate::SimSet::Regen));
        let e = agent_at(&mut gw, Vec3::ZERO, Vec3::new(60.0, 0.0, 0.0), Vec3::new(2.0, 0.0, 0.0), 50.0);
        gw.run_tick();
        // Movement ran first (pos = 1.0), then AI saw distance 1.0 <= 5.0 -> Combat, then regen +0.0333.
        assert!((position_of(&gw, e).x - 1.0).abs() < 1e-4);
        let agent = agent_of(&gw, e);
        assert_eq!(agent.state, AgentState::Combat);
        assert!((agent.hp - 50.0 - 2.0 / 60.0).abs() < 1e-4, "hp={}", agent.hp);
    }
}