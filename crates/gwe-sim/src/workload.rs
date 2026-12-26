//! Per-tick workload counters of the world simulation (plan 53, M3).
//!
//! The review (plan 52 §2.2) showed that a 300-tick bench of 10 000 NPCs never
//! leaves the first GOAP pass: the default budget is 32 planning attempts per
//! tick, so the first pass over 1000 / 5000 / 10 000 agents needs at least
//! 32 / 157 / 313 ticks. Tick time alone does not say what the simulation
//! actually did, so [`WorldSim::tick`](crate::sim::WorldSim::tick) writes one
//! [`Workload`] snapshot per tick (plain integers, no atomics, no allocation)
//! and [`WorldSim::workload`](crate::sim::WorldSim::workload) returns it as a
//! `Copy` value.
//!
//! # Rules
//!
//! * **Identity** — every agent slot carries a stable gameplay `id` and a
//!   `generation` that is bumped by a respawn, so an identity is the pair
//!   `(id, generation)`. [`Workload::planned_ever`] is per identity of the
//!   current generation, [`Workload::unique_planned_ever`] counts distinct
//!   identities that ever got a planning attempt: a respawned NPC is a new
//!   identity and is counted again when it is planned.
//! * **Moved** — an agent counts as moved when its committed ECS `Position`
//!   changed by more than [`MOVE_EPSILON_M`] metres during the tick (the delta
//!   between the previous committed position and the position written by the
//!   commit phase, including a resnap correction). The `moving` walk flag alone
//!   never increments the counter: a blocked or zero-speed walker that did not
//!   change its position is not counted.
//! * **Waiting age** — `plan_backlog_age_max` / `nav_pending_age_max` are ticks
//!   since the oldest waiting agent was first observed waiting (planning) or
//!   since its path request was queued (navigation). `0` means nobody waits or
//!   the wait started this tick.
//! * **Stats reset** — [`WorldSim::reset_stats`](crate::sim::WorldSim::reset_stats)
//!   clears the timing/counter accumulators only. `planned_ever` and
//!   `unique_planned_ever` describe the world (like `tick`), so a warm-up does
//!   not rewind the first GOAP pass.

/// Position delta (metres) above which an agent counts as moved in a tick.
///
/// The capsule controller of a blocked walker can jitter by a fraction of a
/// millimetre; 1 cm separates real displacement from that noise and is an
/// order of magnitude below a walking step (3.5 m/s at 60 Hz = 5.8 cm).
pub const MOVE_EPSILON_M: f32 = 0.01;

/// Per-tick workload snapshot of the world simulation (plan 53, M3).
///
/// Written once per [`WorldSim::tick`](crate::sim::WorldSim::tick) into
/// `WorldSim::workload`; [`WorldSim::workload`](crate::sim::WorldSim::workload)
/// returns a copy. Every count is over live (not removed) agent slots and is
/// unique by the `(id, generation)` identity of the agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Workload {
    /// Tick number of the snapshot (the value of `WorldSim::tick` the tick ran at).
    pub tick: u64,
    // --- roster ---------------------------------------------------------------
    /// Agent slots in the world, removed (despawned) slots excluded.
    pub agents_total: u64,
    /// Live agents with `hp > 0` in the ECS and a live combat state.
    pub agents_alive: u64,
    /// Live agents online for the simulation: bound to an online ALife squad
    /// when ALife is enabled, every live agent when ALife is disabled (there is
    /// no offline layer then).
    pub agents_online: u64,
    /// Live agents whose physics character capsule exists in the physics world.
    pub active_bodies: u64,
    // --- GOAP / planning ------------------------------------------------------
    /// Live alive agents whose current generation got at least one real
    /// planning attempt (`plan_batch` participation; first-pass progress;
    /// cumulative, not reset by `reset_stats`). Dead or removed slots are not
    /// counted; external-order plans never mark an attempt (plan 62 M2).
    pub planned_ever: u64,
    /// Live agents with a valid (non-empty) current plan.
    pub with_plan: u64,
    /// Planning attempts submitted to `plan_batch` this tick (real
    /// participants classified by the pre/post brain state, plan 62 M2).
    pub plan_processed: u64,
    /// Real planning attempts this tick that produced a plan (`solved`).
    pub plan_solved: u64,
    /// Real planning attempts this tick that returned `PlanResult::Failed`
    /// (after 58/Q3 the failed attempt clears the goal; it is still a real
    /// attempt, plan 62 M2).
    pub plan_failed: u64,
    /// Dirty agents inspected this tick that had no available goal
    /// (`TickReport::no_goal`; not a planning attempt, plan 62 M2).
    pub plan_no_goal: u64,
    /// Live agents whose current goal/plan did not come from a planning
    /// attempt of the current generation (external order or restored state;
    /// never counted in `planned_ever`, plan 62 M2).
    pub plan_external: u64,
    /// Agreed set of live agents that are owed GOAP planning (stabilization
    /// denominator, plan 62 M2): alive, online, not `Tier::Offline`, not
    /// holding an external plan, dirty or holding a GOAP goal/plan. Agents
    /// without any available goal (`plan_no_goal`) and offline/dead slots are
    /// excluded.
    pub plan_eligible: u64,
    /// Dirty live agents still waiting for planning after this tick's planning phase.
    pub plan_backlog: u64,
    /// Ticks the oldest waiting agent has been dirty (`0` when nobody waits).
    pub plan_backlog_age_max: u64,
    // --- navigation queue -----------------------------------------------------
    /// Live agents waiting for a navigation path (`nav_pending`).
    pub nav_waiting: u64,
    /// Ticks since the oldest pending path request was queued (`0` when none).
    pub nav_pending_age_max: u64,
    /// A* path queries executed this tick.
    pub nav_processed: u64,
    // --- behaviour ------------------------------------------------------------
    /// Live agents in combat: real-combat target acquired or the `combat` GOAP goal.
    pub in_combat: u64,
    /// Live agents whose committed position changed by more than
    /// [`MOVE_EPSILON_M`] metres during this tick.
    pub moved: u64,
    // --- unique by (id, generation) -------------------------------------------
    /// Distinct `(id, generation)` identities among the live agents.
    pub unique_agents: u64,
    /// Distinct `(id, generation)` identities that ever got a real planning
    /// attempt since the world was built (accumulated generations; monotonic,
    /// not reset by `reset_stats`).
    pub unique_planned_ever: u64,
    // --- physics query participation (plan 55, M1) ---------------------------
    /// Character move requests actually submitted to `move_characters_batch`
    /// this tick (real participation, not just the capsule array presence).
    pub bodies_requested: u64,
    /// Outcomes whose capsule moved by more than [`MOVE_EPSILON_M`] metres.
    pub bodies_moved_physics: u64,
    /// Outcomes reported grounded after the move.
    pub bodies_grounded: u64,
    /// Collisions reported by the character controllers (sum over outcomes).
    pub bodies_collisions: u64,
    /// Outcomes with at least one reported collision.
    pub bodies_colliding: u64,
    /// ECS `Position` components written by the commit phase (dirty ECS rows).
    pub ecs_writes: u64,
}

/// Compact bitset over agent slots (grow-only, reused across ticks: no
/// per-tick allocation).
#[derive(Clone, Debug, Default)]
pub(crate) struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    /// Allocates a bitset for `len` slots, all bits clear.
    pub(crate) fn new(len: usize) -> Self {
        Self {
            words: vec![0u64; len.div_ceil(64)],
        }
    }

    /// Clears every bit (keeps the allocation).
    #[inline]
    pub(crate) fn clear(&mut self) {
        for w in &mut self.words {
            *w = 0;
        }
    }

    /// Returns whether bit `index` is set (`false` out of range).
    #[inline]
    pub(crate) fn get(&self, index: usize) -> bool {
        match self.words.get(index >> 6) {
            Some(w) => (w >> (index & 63)) & 1 != 0,
            None => false,
        }
    }

    /// Sets bit `index`; returns `true` when the bit was clear before.
    #[inline]
    pub(crate) fn set(&mut self, index: usize) -> bool {
        match self.words.get_mut(index >> 6) {
            Some(w) => {
                let mask = 1u64 << (index & 63);
                let was = *w & mask != 0;
                *w |= mask;
                !was
            }
            None => false,
        }
    }

    /// Clears bit `index` (`false` when it was already clear / out of range).
    #[inline]
    pub(crate) fn clear_bit(&mut self, index: usize) -> bool {
        match self.words.get_mut(index >> 6) {
            Some(w) => {
                let mask = 1u64 << (index & 63);
                let was = *w & mask != 0;
                *w &= !mask;
                was
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitset_set_get_clear_round_trip() {
        let mut bits = BitSet::new(130);
        assert!(!bits.get(0));
        assert!(bits.set(0), "first set reports the transition");
        assert!(!bits.set(0), "second set is not a transition");
        assert!(bits.get(0));
        assert!(bits.set(64));
        assert!(bits.set(129));
        assert!(bits.get(64) && bits.get(129));
        assert!(!bits.get(130), "out of range reads false");
        assert!(!bits.set(1000), "out of range set is a no-op");
        bits.clear();
        assert!(!bits.get(0) && !bits.get(64) && !bits.get(129));
        assert!(bits.set(129), "set after clear is a transition again");
        assert!(bits.clear_bit(129));
        assert!(!bits.clear_bit(129));
        assert!(!bits.get(129));
    }

    #[test]
    fn workload_default_is_zero_and_copy() {
        let w = Workload::default();
        assert_eq!(w.tick, 0);
        assert_eq!(w.agents_total, 0);
        assert_eq!(w.unique_planned_ever, 0);
        let copy = w;
        assert_eq!(w, copy);
    }
}
