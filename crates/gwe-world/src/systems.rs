//! Demo simulation systems.
//!
//! Every system iterates its query either sequentially (`iter_mut`) or data-parallel
//! (`par_iter_mut`) on the Bevy compute task pool, depending on how many entities matched:
//! below [`PARALLEL_ENTITY_THRESHOLD`] the pooled dispatch costs more than the work itself.
//! Both paths touch only the current entity's data, hence the result does not depend on the
//! path taken nor on thread scheduling.

use bevy_ecs::prelude::*;

use crate::components::{Agent, AgentState, AiConfig, FixedDelta, Goal, HealthRegen, Position, Velocity};

/// Minimum number of matched entities for the demo systems to take the `par_iter_mut` path.
///
/// Measured with the ignored `bench_seq_vs_par_threshold` test in this module (release,
/// 4 096–65 536 agents, best of 5, `GWE_BENCH_THREADS=1` and `8`, the numbers below are
/// the 8-thread pool): the sequential loops cost 0.5–1.15 ns per agent
/// (`integrate_movement` 0.64–0.83, `ai_step` 1.0–1.15, `regenerate_health` 0.5–0.6 ns),
/// so 4 096 agents take 2.5–4.7 µs and 16 384 agents 9.2–17.2 µs, while one
/// `par_iter_mut` dispatch on the Bevy compute task pool costs 2–4.6 µs of wake-up/join
/// (at 1 worker thread — Bevy's pool then still has the calling thread — the same dispatch
/// costs 0.5–2.4 µs, so `ai_step` and `regenerate_health` break even around 4 096 already,
/// while `integrate_movement` never does). On the 8-thread pool the parallel path never
/// wins below ~16 384 entities: at 16 384 it is still ±30 % around the sequential loop
/// (integrate 11.2 vs 15.0 µs, ai_step 17.2 vs 15.8 µs, regen 9.2 vs 10.8 µs), at 32 768 it
/// is 30 % faster (integrate 25.9 → 17.6 µs, ai_step 33.3 → 22.5 µs) and at 65 536 26–50 %
/// faster.
/// 16 384 is the first size where the pool stops losing, so the demo bench (1 000–10 000
/// agents) now always runs sequentially — which removes the negative thread scaling of
/// `plans/51-perf-bench.md` §5.1 — and only huge crowds split across the pool.
pub const PARALLEL_ENTITY_THRESHOLD: usize = 16384;

/// Integrates velocity into position: `pos += vel * dt`.
pub fn integrate_movement(dt: Res<FixedDelta>, mut query: Query<(&mut Position, &Velocity)>) {
    let _z = gwe_profiler::zone!("sim/system/integrate_movement");
    let step = dt.0;
    // `QueryIter::len` is exact for this archetypal query and only sums per-archetype entity
    // counts, so the threshold check does not walk the entities.
    let mut iter = query.iter_mut();
    if iter.len() < PARALLEL_ENTITY_THRESHOLD {
        for (mut position, velocity) in &mut iter {
            position.0 += velocity.0 * step;
        }
    } else {
        drop(iter);
        query
            .par_iter_mut()
            .for_each_init(
                || gwe_profiler::tracy_zone!("worker/ecs/integrate"),
                move |_, (mut position, velocity)| position.0 += velocity.0 * step,
            );
    }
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
    let step = move |position: &Position, goal: &Goal, agent: &mut Agent| {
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
    };
    let mut iter = query.iter_mut();
    if iter.len() < PARALLEL_ENTITY_THRESHOLD {
        for (position, goal, mut agent) in &mut iter {
            step(position, goal, &mut agent);
        }
    } else {
        drop(iter);
        query
            .par_iter_mut()
            .for_each_init(
                || gwe_profiler::tracy_zone!("worker/ecs/ai"),
                move |_, (position, goal, mut agent)| step(position, goal, &mut agent),
            );
    }
}

/// Regenerates health up to `max_hp`. Dead agents (`hp <= 0`) are not regenerated.
pub fn regenerate_health(
    dt: Res<FixedDelta>,
    regen: Res<HealthRegen>,
    mut query: Query<&mut Agent>,
) {
    let _z = gwe_profiler::zone!("sim/system/regenerate_health");
    let amount = regen.hp_per_second * dt.0;
    let step = move |agent: &mut Agent| {
        if agent.hp > 0.0 && agent.hp < agent.max_hp {
            agent.hp = (agent.hp + amount).min(agent.max_hp);
        }
    };
    let mut iter = query.iter_mut();
    if iter.len() < PARALLEL_ENTITY_THRESHOLD {
        for mut agent in &mut iter {
            step(&mut agent);
        }
    } else {
        drop(iter);
        query.par_iter_mut().for_each_init(
            || gwe_profiler::tracy_zone!("worker/ecs/regen"),
            move |_, mut agent| step(&mut agent),
        );
    }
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

    /// Reference implementation of the three demo systems using plain sequential queries.
    /// Mirrors the per-entity arithmetic of `integrate_movement`, `ai_step` and
    /// `regenerate_health` in the same order, without the parallel/sequential switch.
    fn reference_tick(world: &mut bevy_ecs::world::World) {
        let dt = world.resource::<FixedDelta>().0;
        let config = *world.resource::<AiConfig>();
        let amount = world.resource::<HealthRegen>().hp_per_second * dt;

        let mut movement = world.query::<(&mut Position, &Velocity)>();
        for (mut position, velocity) in movement.iter_mut(world) {
            position.0 += velocity.0 * dt;
        }
        let mut ai = world.query::<(&Position, &Goal, &mut Agent)>();
        for (position, goal, mut agent) in ai.iter_mut(world) {
            let next = if agent.hp <= agent.max_hp * config.flee_health_fraction {
                AgentState::Flee
            } else if position.0.distance(goal.0) <= config.combat_range {
                AgentState::Combat
            } else {
                AgentState::Patrol
            };
            if agent.state != next {
                agent.state = next;
            }
        }
        let mut regen = world.query::<&mut Agent>();
        for mut agent in regen.iter_mut(world) {
            if agent.hp > 0.0 && agent.hp < agent.max_hp {
                agent.hp = (agent.hp + amount).min(agent.max_hp);
            }
        }
    }

    /// Counts 1 (sequential path), threshold-1 (sequential) and threshold+1 (parallel path)
    /// must yield bit-identical results to the sequential reference for every demo system.
    #[test]
    fn seq_and_par_paths_match_the_sequential_reference() {
        let counts = [1usize, PARALLEL_ENTITY_THRESHOLD - 1, PARALLEL_ENTITY_THRESHOLD + 1];
        for count in counts {
            // `sys` runs the real systems (sequential below the threshold, parallel above it);
            // `reference` spawns the same agents but registers no systems.
            let mut sys = crate::demo::demo_world(count, 60);
            let mut reference = GameWorld::new();
            crate::demo::spawn_demo_agents(reference.world_mut(), count);
            for tick in 0..10 {
                sys.run_tick();
                reference.run_tick(); // updates `FixedDelta`, no systems registered
                reference_tick(reference.world_mut());
                assert_eq!(
                    crate::demo::snapshot(&mut sys),
                    crate::demo::snapshot(&mut reference),
                    "count={count} diverged at tick {tick}"
                );
            }
        }
    }

    /// Microbench for [`PARALLEL_ENTITY_THRESHOLD`] (ignored by default):
    /// `cargo test -p gwe-world --release -- --ignored --nocapture --exact bench_seq_vs_par_threshold`
    /// with `GWE_BENCH_THREADS=1|8` (unset = Bevy default = logical cores). Run it alone so that
    /// this process initializes the task pool with the requested thread count. Prints the best of
    /// [`BENCH_REPEATS`] runs per entity count for the sequential and the parallel loop.
    #[test]
    #[ignore = "microbench: run with --ignored --nocapture"]
    fn bench_seq_vs_par_threshold() {
        use std::time::Instant;
        const BENCH_REPEATS: usize = 5;
        const DT: f32 = 1.0 / 60.0;
        let threads = std::env::var("GWE_BENCH_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        crate::init_task_pool(threads);
        let counts = [4096usize, 8192, 16384, 32768, 65536];

        /// Prints the best of `BENCH_REPEATS` runs of `seq` and `par` on `world` (`n` agents).
        fn measure(
            name: &str,
            n: usize,
            world: &mut bevy_ecs::world::World,
            seq: impl Fn(&mut bevy_ecs::world::World),
            par: impl Fn(&mut bevy_ecs::world::World),
        ) {
            let (mut best_seq, mut best_par) = (f64::MAX, f64::MAX);
            for _ in 0..BENCH_REPEATS {
                let t = Instant::now();
                seq(world);
                best_seq = best_seq.min(t.elapsed().as_secs_f64() * 1e3);
                let t = Instant::now();
                par(world);
                best_par = best_par.min(t.elapsed().as_secs_f64() * 1e3);
            }
            println!("{name} n={n:6} seq={best_seq:.5} ms par={best_par:.5} ms");
        }

        for n in counts {
            // A fresh world per count: the loops below iterate every agent of the world.
            let mut gw = crate::demo::demo_world(n, 60);
            let cfg = *gw.world().resource::<AiConfig>();
            let world = gw.world_mut();
            measure(
                "integrate_movement",
                n,
                world,
                |w| {
                    let mut q = w.query::<(&mut Position, &Velocity)>();
                    for (mut position, velocity) in q.iter_mut(w) {
                        position.0 += velocity.0 * DT;
                    }
                },
                |w| {
                    let mut q = w.query::<(&mut Position, &Velocity)>();
                    q.par_iter_mut(w).for_each(|(mut position, velocity)| {
                        position.0 += velocity.0 * DT;
                    });
                },
            );
            measure(
                "ai_step",
                n,
                world,
                |w| {
                    let mut q = w.query::<(&Position, &Goal, &mut Agent)>();
                    for (position, goal, mut agent) in q.iter_mut(w) {
                        let next = if agent.hp <= agent.max_hp * cfg.flee_health_fraction {
                            AgentState::Flee
                        } else if position.0.distance(goal.0) <= cfg.combat_range {
                            AgentState::Combat
                        } else {
                            AgentState::Patrol
                        };
                        if agent.state != next {
                            agent.state = next;
                        }
                    }
                },
                |w| {
                    let mut q = w.query::<(&Position, &Goal, &mut Agent)>();
                    q.par_iter_mut(w).for_each(|(position, goal, mut agent)| {
                        let next = if agent.hp <= agent.max_hp * cfg.flee_health_fraction {
                            AgentState::Flee
                        } else if position.0.distance(goal.0) <= cfg.combat_range {
                            AgentState::Combat
                        } else {
                            AgentState::Patrol
                        };
                        if agent.state != next {
                            agent.state = next;
                        }
                    });
                },
            );
            measure(
                "regenerate_health",
                n,
                world,
                |w| {
                    let mut q = w.query::<&mut Agent>();
                    for mut agent in q.iter_mut(w) {
                        if agent.hp > 0.0 && agent.hp < agent.max_hp {
                            agent.hp = (agent.hp + 2.0 * DT).min(agent.max_hp);
                        }
                    }
                },
                |w| {
                    let mut q = w.query::<&mut Agent>();
                    q.par_iter_mut(w).for_each(|mut agent| {
                        if agent.hp > 0.0 && agent.hp < agent.max_hp {
                            agent.hp = (agent.hp + 2.0 * DT).min(agent.max_hp);
                        }
                    });
                },
            );
        }
    }
}