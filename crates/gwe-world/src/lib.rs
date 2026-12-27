//! GWE world: ECS-based simulation layer on top of `bevy_ecs`.
//!
//! [`GameWorld`] owns a `bevy_ecs::World`, a multi-threaded [`Schedule`] and a [`SimClock`] for
//! fixed-step simulation. Data lives in components (SoA archetypes), systems are plain functions
//! over queries, and there is no global mutable cache: every resource belongs to the world and is
//! accessed through it.
//!
//! The crate also ships a small demo gameplay slice ([`components`], [`systems`], [`demo`]) used
//! by `gwe-headless` to measure tick cost with 1000 agents.

pub mod components;
pub mod demo;
pub mod object_table;
pub mod registry;
pub mod replication;
pub mod snapshot;
pub mod systems;

use bevy_ecs::prelude::*;
use bevy_ecs::schedule::ScheduleLabel;
use bevy_ecs::system::ScheduleSystem;
use bevy_tasks::{ComputeTaskPool, TaskPoolBuilder};
use gwe_core::{SimClock, DEFAULT_TICK_HZ};

pub use components::{
    Agent, AgentState, FixedDelta, Goal, HealthRegen, Position, Target, Velocity, AiConfig,
};
pub use systems::{ai_step, integrate_movement, regenerate_health};
pub use object_table::{LegacyAssignment, ObjectTable, ObjectTableError};
pub use replication::{
    LifecycleBatch, RegistryEntry, ReplicationError, ReplicationRegistry,
};

pub use registry::{
    ComponentDef, ComponentKind, SimPhaseDef, SystemDef, WorldRegistries, WorldRegistryCounts,
    WorldRegistryError, WorldRegistryIssue,
};

/// Schedule label used internally by [`GameWorld`].
#[derive(ScheduleLabel, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Simulation;

/// Ordered system sets for the demo simulation.
///
/// The sets are chained in [`GameWorld::new`] (movement -> AI -> regen), which makes the tick
/// deterministic even when the schedule executes systems on multiple threads.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SimSet {
    /// Velocity integration.
    Movement,
    /// Agent state updates.
    Ai,
    /// Health regeneration.
    Regen,
}

/// Initializes the global Bevy compute task pool used by the multi-threaded schedule executor.
///
/// `threads == 0` uses Bevy's default (logical cores). Only the first call in a process has an
/// effect; later calls return the thread count of the already initialized pool.
pub fn init_task_pool(threads: usize) -> usize {
    let pool = ComputeTaskPool::get_or_init(|| {
        let mut builder = TaskPoolBuilder::new().thread_name("gwe-ecs".to_owned());
        if threads > 0 {
            builder = builder.num_threads(threads);
        }
        builder.build()
    });
    pool.thread_num()
}

/// Thread count of the initialized compute task pool, if any.
pub fn task_pool_threads() -> Option<usize> {
    ComputeTaskPool::try_get().map(|pool| pool.thread_num())
}

/// Fixed-step simulation world: ECS world + multi-threaded schedule + simulation clock.
pub struct GameWorld {
    world: World,
    schedule: Schedule,
    clock: SimClock,
    tick: u64,
}

impl Default for GameWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl GameWorld {
    /// Creates a 60 Hz world with the default ordered system sets.
    pub fn new() -> Self {
        Self::with_clock(SimClock::new(DEFAULT_TICK_HZ))
    }

    /// Creates a world driven by `clock` (its step becomes [`FixedDelta`]).
    ///
    /// Inserts the demo resources [`FixedDelta`], [`AiConfig`] and [`HealthRegen`] with defaults.
    pub fn with_clock(clock: SimClock) -> Self {
        let mut schedule = Schedule::new(Simulation);
        schedule.configure_sets((SimSet::Movement, SimSet::Ai, SimSet::Regen).chain());
        let mut world = World::new();
        world.insert_resource(FixedDelta(clock.step()));
        world.insert_resource(AiConfig::default());
        world.insert_resource(HealthRegen::default());
        world.insert_resource(ObjectTable::new());
        Self {
            world,
            schedule,
            clock,
            tick: 0,
        }
    }

    /// Shared access to the underlying ECS world.
    pub fn world(&self) -> &World {
        &self.world
    }

    /// Mutable access to the underlying ECS world (spawning, resources, queries).
    pub fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// Shared access to the gameplay object registry (`ObjectId <-> EntityId`, decision D26).
    pub fn object_registry(&self) -> &ObjectTable {
        self.world.resource::<ObjectTable>()
    }

    /// Mutable access to the gameplay object registry.
    ///
    /// Returns Bevy's change-detection guard (`Mut`, derefs to `&mut ObjectTable`).
    pub fn object_registry_mut(&mut self) -> Mut<'_, ObjectTable> {
        self.world.resource_mut::<ObjectTable>()
    }

    /// Registers a system (or system config, e.g. `.in_set(SimSet::Movement).before(...)`) in the
    /// simulation schedule. Systems without ordering constraints run in parallel when their data
    /// access does not conflict.
    pub fn add_system<M>(&mut self, system: impl IntoScheduleConfigs<ScheduleSystem, M>) -> &mut Self {
        self.schedule.add_systems(system);
        self
    }

    /// Runs exactly one fixed simulation tick and returns the new tick count (1-based).
    pub fn run_tick(&mut self) -> u64 {
        let _z = gwe_profiler::zone!("sim/tick");
        let step = self.clock.step();
        self.world.resource_mut::<FixedDelta>().0 = step;
        self.schedule.run(&mut self.world);
        self.tick += 1;
        self.tick
    }

    /// Feeds real elapsed time `dt` (seconds) into the clock and runs every due fixed tick.
    ///
    /// Returns the number of ticks executed (bounded by the clock's `max_catchup`).
    pub fn step(&mut self, dt: f32) -> usize {
        let pending = {
            let ticks = self.clock.advance(dt);
            let n = ticks.len();
            for _ in ticks {}
            n
        };
        for _ in 0..pending {
            self.run_tick();
        }
        pending
    }

    /// Number of ticks executed so far.
    pub fn tick_count(&self) -> u64 {
        self.tick
    }

    /// Simulation clock.
    pub fn clock(&self) -> &SimClock {
        &self.clock
    }

    /// Interpolation alpha in `[0, 1)` for rendering between ticks.
    pub fn alpha(&self) -> f32 {
        self.clock.alpha()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Resource, Default)]
    struct Counter(u32);

    #[test]
    fn new_world_starts_empty_at_tick_zero() {
        let world = GameWorld::new();
        assert_eq!(world.tick_count(), 0);
        assert_eq!(world.clock().hz(), 60);
        assert_eq!(world.alpha(), 0.0);
        // Bevy keeps a few internal entities (observers/hooks), so count agent entities only.
        let agent_count = world
            .world()
            .iter_entities()
            .filter(|entity| entity.contains::<components::Agent>())
            .count();
        assert_eq!(agent_count, 0);
    }

    #[test]
    fn add_system_runs_custom_system_each_tick() {
        let mut gw = GameWorld::new();
        gw.world_mut().insert_resource(Counter::default());
        gw.add_system(|mut counter: ResMut<Counter>| {
            counter.0 += 1;
        });
        assert_eq!(gw.world().resource::<Counter>().0, 0);
        gw.run_tick();
        assert_eq!(gw.world().resource::<Counter>().0, 1);
        gw.run_tick();
        assert_eq!(gw.world().resource::<Counter>().0, 2);
        assert_eq!(gw.tick_count(), 2);
    }

    #[test]
    fn run_tick_sets_fixed_delta_resource() {
        let mut gw = GameWorld::with_clock(SimClock::new(30));
        assert!((gw.world().resource::<FixedDelta>().0 - 1.0 / 30.0).abs() < 1e-6);
        gw.run_tick();
        assert!((gw.world().resource::<FixedDelta>().0 - 1.0 / 30.0).abs() < 1e-6);
        assert_eq!(gw.clock().hz(), 30);
    }

    #[test]
    fn step_runs_due_ticks_from_clock() {
        let mut gw = GameWorld::new();
        assert_eq!(gw.step(1.0 / 30.0), 2);
        assert_eq!(gw.tick_count(), 2);
        assert_eq!(gw.step(1.0 / 240.0), 0);
        assert!((gw.alpha() - 0.25).abs() < 1e-3, "alpha={}", gw.alpha());
        assert_eq!(gw.step(1.0 / 240.0 * 3.0), 1);
        assert_eq!(gw.tick_count(), 3);
        assert!(gw.alpha() < 1e-3);
    }

    #[test]
    fn step_caps_catch_up() {
        let mut gw = GameWorld::new();
        assert_eq!(gw.step(5.0), DEFAULT_MAX_CATCHUP_TICKS);
        assert_eq!(gw.tick_count(), DEFAULT_MAX_CATCHUP_TICKS as u64);
        assert_eq!(gw.step(0.0), 0);
    }

    const DEFAULT_MAX_CATCHUP_TICKS: usize = 4;

    #[test]
    fn empty_world_ticks_are_safe() {
        let mut gw = GameWorld::new();
        for _ in 0..10 {
            gw.run_tick();
        }
        assert_eq!(gw.tick_count(), 10);
        assert_eq!(
            gw.world()
                .iter_entities()
                .filter(|entity| entity.contains::<components::Position>())
                .count(),
            0
        );
    }

    #[test]
    fn movement_is_parallel_and_deterministic_across_worlds() {
        let run = || {
            let mut gw = demo::demo_world(256, 60);
            for _ in 0..100 {
                gw.run_tick();
            }
            demo::snapshot(&mut gw)
        };
        let first = run();
        let second = run();
        assert_eq!(first.len(), 256);
        assert_eq!(first, second, "simulation must be deterministic");
        // Agents actually moved away from their spawn points.
        assert!(first.iter().any(|row| row.position.length() > 1.0));
    }

    #[test]
    fn object_registry_is_a_world_resource() {
        let mut gw = GameWorld::new();
        assert!(gw.object_registry().is_empty());
        let first = gw
            .object_registry_mut()
            .assign_legacy(gwe_core::EntityId::new(1), 77)
            .unwrap();
        assert_eq!(first.object_id, gwe_core::ObjectId::new(77));
        let collided = gw
            .object_registry_mut()
            .assign_legacy(gwe_core::EntityId::new(2), 77)
            .unwrap();
        assert!(collided.remapped);
        assert_eq!(
            gw.object_registry().entity(first.object_id),
            Some(gwe_core::EntityId::new(1))
        );
        assert_eq!(gw.object_registry().len(), 2);
        assert_eq!(
            gw.object_registry().resolve_legacy(gwe_core::ObjectId::new(77)),
            Some(collided.object_id)
        );
    }
}