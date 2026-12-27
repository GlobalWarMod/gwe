//! Demo world assembly: deterministic agent spawning, system registration and snapshots.

use bevy_ecs::prelude::*;
use gwe_core::{EntityId, SimClock, Vec3};

use crate::components::{Agent, AgentState, Goal, Position, Target, Velocity};
use crate::systems::{ai_step, integrate_movement, regenerate_health};
use crate::{GameWorld, SimSet};

/// Registers the demo systems in fixed order: movement -> AI -> health regen.
pub fn register_demo_systems(world: &mut GameWorld) {
    world
        .add_system(integrate_movement.in_set(SimSet::Movement))
        .add_system(ai_step.in_set(SimSet::Ai))
        .add_system(regenerate_health.in_set(SimSet::Regen));
}

/// Creates a fixed-step world at `hz` with the demo systems and `agent_count` agents spawned.
pub fn demo_world(agent_count: usize, hz: u32) -> GameWorld {
    let mut world = GameWorld::with_clock(SimClock::new(hz));
    register_demo_systems(&mut world);
    spawn_demo_agents(world.world_mut(), agent_count);
    world
}

/// Deterministic SplitMix64 generator used for demo spawning.
#[derive(Clone, Copy, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0, 1)`.
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / (1u32 << 24) as f32
    }

    /// Uniform float in `[min, max)`.
    fn range(&mut self, min: f32, max: f32) -> f32 {
        min + (max - min) * self.next_f32()
    }

    /// Uniform point inside a cube of half-extent `half_extent`.
    fn vec3(&mut self, half_extent: f32) -> Vec3 {
        Vec3::new(
            self.range(-half_extent, half_extent),
            self.range(-half_extent, half_extent),
            self.range(-half_extent, half_extent),
        )
    }
}

/// Spawns `count` deterministic demo agents into `world`.
///
/// Each agent gets [`Position`], [`Velocity`], [`Goal`], [`Target`] and [`Agent`]. Positions are
/// spread over a 400 m box, velocities point in different directions, goals are offset by up to
/// 8 m so distance-driven state changes happen, and every 7th agent starts wounded (10 of 100 hp)
/// so the `Flee` branch stays active even after several seconds of regeneration.
///
/// The id counter and the generator live in a world resource (plan 79/I4), so a second call
/// continues the sequence (`spawn_demo_agents(world, 2)` after two agents yields ids 2 and 3)
/// instead of restarting both at zero and producing duplicate ids.
pub fn spawn_demo_agents(world: &mut World, count: usize) {
    if world.get_resource::<DemoAgentSpawner>().is_none() {
        world.insert_resource(DemoAgentSpawner::default());
    }
    // Copy the small state out so the world stays free for spawning, then write it back.
    let mut spawner = *world.resource::<DemoAgentSpawner>();
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let id = spawner.next_id;
        spawner.next_id += 1;
        let position = spawner.rng.vec3(200.0);
        let velocity = spawner.rng.vec3(6.0);
        let goal = position + spawner.rng.vec3(8.0);
        let max_hp = 100.0;
        let hp = if id % 7 == 3 { 10.0 } else { max_hp };
        rows.push((id, position, velocity, goal, max_hp, hp));
    }
    *world.resource_mut::<DemoAgentSpawner>() = spawner;
    for (id, position, velocity, goal, max_hp, hp) in rows {
        world.spawn((
            Position(position),
            Velocity(velocity),
            Goal(goal),
            Target(goal),
            Agent::new(EntityId::new(id), max_hp).with_hp(hp),
        ));
    }
}

/// World-resident demo-spawn state: the next free agent id and the SplitMix64 state.
#[derive(Resource, Clone, Copy, Debug)]
struct DemoAgentSpawner {
    next_id: u64,
    rng: Rng,
}

impl Default for DemoAgentSpawner {
    fn default() -> Self {
        Self {
            next_id: 0,
            rng: Rng::new(0x6C6F_6261_6C77_6172),
        }
    }
}

/// Comparable dump of one agent's simulation state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AgentSnapshot {
    /// Stable agent id.
    pub id: u64,
    /// World position.
    pub position: Vec3,
    /// Linear velocity.
    pub velocity: Vec3,
    /// Current health.
    pub hp: f32,
    /// Current AI state.
    pub state: AgentState,
}

/// Collects a deterministic snapshot of all agents, sorted by agent id.
pub fn snapshot(world: &mut GameWorld) -> Vec<AgentSnapshot> {
    let mut query = world.world_mut().query::<(&Agent, &Position, &Velocity)>();
    let mut rows: Vec<AgentSnapshot> = query
        .iter(world.world())
        .map(|(agent, position, velocity)| AgentSnapshot {
            id: agent.id.raw(),
            position: position.0,
            velocity: velocity.0,
            hp: agent.hp,
            state: agent.state,
        })
        .collect();
    rows.sort_by_key(|row| row.id);
    rows
}

/// Counts agents per [`AgentState`] in the stable [`AgentState::ALL`] order.
pub fn state_counts(world: &mut GameWorld) -> [(AgentState, usize); 4] {
    let mut counts = [
        (AgentState::Idle, 0usize),
        (AgentState::Patrol, 0),
        (AgentState::Combat, 0),
        (AgentState::Flee, 0),
    ];
    let mut query = world.world_mut().query::<&Agent>();
    for agent in query.iter(world.world()) {
        let slot = match agent.state {
            AgentState::Idle => 0,
            AgentState::Patrol => 1,
            AgentState::Combat => 2,
            AgentState::Flee => 3,
        };
        counts[slot].1 += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GameWorld;

    #[test]
    fn demo_world_spawns_requested_agents_with_components() {
        let mut world = demo_world(100, 60);
        assert_eq!(world.tick_count(), 0);
        // Bevy keeps a few internal entities, so count spawned agents explicitly.
        assert_eq!(
            world
                .world()
                .iter_entities()
                .filter(|entity| entity.contains::<Agent>())
                .count(),
            100
        );
        let mut query = world.world_mut().query::<(&Agent, &Position, &Velocity, &Goal, &Target)>();
        let count = query.iter(world.world()).count();
        assert_eq!(count, 100);
    }

    #[test]
    fn demo_spawn_is_deterministic() {
        let mut a = demo_world(64, 60);
        let mut b = demo_world(64, 60);
        assert_eq!(snapshot(&mut a), snapshot(&mut b));
    }

    #[test]
    fn demo_spawn_uses_unique_ids_and_exercises_wounded_agents() {
        let mut world = demo_world(70, 60);
        let snap = snapshot(&mut world);
        let ids: Vec<u64> = snap.iter().map(|row| row.id).collect();
        let expected: Vec<u64> = (0..70).collect();
        assert_eq!(ids, expected);
        let wounded: Vec<u64> = snap
            .iter()
            .filter(|row| (row.hp - 10.0).abs() < 1e-6)
            .map(|row| row.id)
            .collect();
        // Every 7th agent starting at index 3 is wounded: 3, 10, 17, ..., 66.
        assert_eq!(wounded, vec![3, 10, 17, 24, 31, 38, 45, 52, 59, 66]);
    }

    #[test]
    fn demo_agents_move_and_change_state() {
        let mut world = demo_world(200, 60);
        let before = snapshot(&mut world);
        for _ in 0..60 {
            world.run_tick();
        }
        let after = snapshot(&mut world);
        assert_eq!(before.len(), after.len());
        let moved = before
            .iter()
            .zip(after.iter())
            .filter(|(b, a)| (b.position - a.position).length() > 0.1)
            .count();
        assert!(moved > 150, "expected most agents to move, moved={moved}");

        let counts = state_counts(&mut world);
        let total: usize = counts.iter().map(|(_, n)| *n).sum();
        assert_eq!(total, 200);
        // After the first AI step no agent stays Idle.
        assert_eq!(counts[0], (AgentState::Idle, 0));
        // Wounded agents flee.
        assert!(counts[3].1 >= 20, "fleeing={}", counts[3].1);
    }

    #[test]
    fn deterministic_ticks_across_two_worlds() {
        let mut a = demo_world(128, 60);
        let mut b = demo_world(128, 60);
        for tick in 0..50 {
            a.run_tick();
            b.run_tick();
            assert_eq!(snapshot(&mut a), snapshot(&mut b), "diverged at tick {tick}");
        }
    }

    #[test]
    fn demo_world_respects_custom_tick_rate() {
        let mut world = demo_world(1, 30);
        assert_eq!(world.clock().hz(), 30);
        assert!((world.world().resource::<crate::components::FixedDelta>().0 - 1.0 / 30.0).abs() < 1e-6);
        world.run_tick();
        assert_eq!(world.tick_count(), 1);
    }

    #[test]
    fn empty_demo_world_is_valid() {
        let mut world = GameWorld::new();
        register_demo_systems(&mut world);
        world.run_tick();
        assert_eq!(world.tick_count(), 1);
        assert!(snapshot(&mut world).is_empty());
        assert_eq!(state_counts(&mut world).iter().map(|(_, n)| *n).sum::<usize>(), 0);
    }

    /// Plan 79/I4: repeated `spawn_demo_agents` calls continue the id counter
    /// and the generator instead of restarting both at zero.
    #[test]
    fn repeated_demo_spawns_continue_ids_and_generator() {
        let mut world = demo_world(2, 60);
        // The review case: `spawn_demo_agents(2)` a second time used to yield [0,0,1,1].
        spawn_demo_agents(world.world_mut(), 2);
        let ids: Vec<u64> = snapshot(&mut world).iter().map(|row| row.id).collect();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        spawn_demo_agents(world.world_mut(), 3);
        let ids: Vec<u64> = snapshot(&mut world).iter().map(|row| row.id).collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(state_counts(&mut world).iter().map(|(_, n)| *n).sum::<usize>(), 7);

        // The continuation is deterministic: the same call sequence in another
        // world gives bit-identical rows, and the fresh block differs from a
        // restarted generator (it is the next sequence slice, not a repeat).
        let mut other = demo_world(2, 60);
        spawn_demo_agents(other.world_mut(), 2);
        spawn_demo_agents(other.world_mut(), 3);
        assert_eq!(snapshot(&mut world), snapshot(&mut other));
        let mut fresh = GameWorld::with_clock(gwe_core::SimClock::new(60));
        spawn_demo_agents(fresh.world_mut(), 2);
        let fresh_rows = snapshot(&mut fresh);
        let first_rows = snapshot(&mut demo_world(2, 60));
        assert_eq!(fresh_rows, first_rows, "the first block is unchanged");
        let repeated = snapshot(&mut world);
        let row2 = repeated.iter().find(|r| r.id == 2).unwrap();
        assert_ne!(
            row2.position, first_rows[0].position,
            "the continued block uses the next generator slice, not the seed block"
        );
    }
}