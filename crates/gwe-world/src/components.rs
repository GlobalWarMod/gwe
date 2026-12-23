//! Demo components and resources for the simulation slice.

use std::fmt;

use bevy_ecs::prelude::*;
use gwe_core::{EntityId, Vec3};

/// World-space position in meters.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct Position(pub Vec3);

/// Linear velocity in meters per second.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct Velocity(pub Vec3);

/// Stub navigation goal: where the agent is heading.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct Goal(pub Vec3);

/// Stub aim target: what the agent is looking at / shooting at.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct Target(pub Vec3);

/// High-level agent state driven by the demo AI stub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AgentState {
    /// No decision made yet (initial state before the first AI step).
    #[default]
    Idle,
    /// Moving towards the goal, no contact.
    Patrol,
    /// Goal is within combat range.
    Combat,
    /// Health is low.
    Flee,
}

impl AgentState {
    /// All states in a stable order (useful for summaries).
    pub const ALL: [AgentState; 4] = [
        AgentState::Idle,
        AgentState::Patrol,
        AgentState::Combat,
        AgentState::Flee,
    ];

    /// Human-readable state name.
    pub const fn as_str(self) -> &'static str {
        match self {
            AgentState::Idle => "idle",
            AgentState::Patrol => "patrol",
            AgentState::Combat => "combat",
            AgentState::Flee => "flee",
        }
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Agent data: stable id, health and current AI state.
#[derive(Component, Clone, Debug, PartialEq)]
pub struct Agent {
    /// Stable gameplay identifier.
    pub id: EntityId,
    /// Current health.
    pub hp: f32,
    /// Maximum health.
    pub max_hp: f32,
    /// Current AI state.
    pub state: AgentState,
}

impl Agent {
    /// Creates a full-health agent in the [`AgentState::Idle`] state.
    pub fn new(id: EntityId, max_hp: f32) -> Self {
        Self {
            id,
            hp: max_hp,
            max_hp,
            state: AgentState::Idle,
        }
    }

    /// Sets the initial health, clamped to `0..=max_hp`.
    pub fn with_hp(mut self, hp: f32) -> Self {
        self.hp = hp.clamp(0.0, self.max_hp);
        self
    }

    /// Health fraction in `0..=1`.
    pub fn health_fraction(&self) -> f32 {
        if self.max_hp <= 0.0 {
            0.0
        } else {
            (self.hp / self.max_hp).clamp(0.0, 1.0)
        }
    }
}

/// Fixed simulation step in seconds. Updated by [`crate::GameWorld::run_tick`].
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct FixedDelta(pub f32);

/// Tuning for the demo AI stub.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct AiConfig {
    /// Distance at which the agent switches to [`AgentState::Combat`].
    pub combat_range: f32,
    /// Health fraction below which the agent switches to [`AgentState::Flee`].
    pub flee_health_fraction: f32,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            combat_range: 5.0,
            flee_health_fraction: 0.25,
        }
    }
}

/// Health regeneration rate.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct HealthRegen {
    /// Hit points restored per second.
    pub hp_per_second: f32,
}

impl Default for HealthRegen {
    fn default() -> Self {
        Self { hp_per_second: 2.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_new_is_full_health_and_idle() {
        let agent = Agent::new(EntityId::new(7), 100.0);
        assert_eq!(agent.id.raw(), 7);
        assert_eq!(agent.hp, 100.0);
        assert_eq!(agent.state, AgentState::Idle);
        assert_eq!(agent.health_fraction(), 1.0);
    }

    #[test]
    fn with_hp_clamps_to_range() {
        let agent = Agent::new(EntityId::new(1), 100.0);
        assert_eq!(agent.clone().with_hp(25.0).hp, 25.0);
        assert_eq!(agent.clone().with_hp(-5.0).hp, 0.0);
        assert_eq!(agent.with_hp(500.0).hp, 100.0);
    }

    #[test]
    fn state_names_are_unique() {
        let names: Vec<&str> = AgentState::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(names, vec!["idle", "patrol", "combat", "flee"]);
        assert_eq!(AgentState::Combat.to_string(), "combat");
    }
}