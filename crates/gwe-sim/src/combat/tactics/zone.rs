use super::*;
use gwe_configs::zone_tactics::{Mode, Policy};

impl WorldSim {
    /// Scheduled squads, confirmed pairs, rejected routes and committed flanks.
    pub fn zone_tactics_counts(&self) -> [u64; 4] {
        self.combat.zone_stats
    }

    pub(super) fn zone_combat(&self) -> Option<Policy> {
        self.combat.zone_policy.filter(|p| p.mode == Mode::Combat)
    }

    // No persistent slot references. A proposal is consumed on this thread
    // within the same tick, before any entity may change its generation.
    pub(super) fn zone_coordinate(
        &mut self,
        tick: u64,
        support: &BTreeMap<(u32, u32), u32>,
        reserved: &mut BTreeSet<NodeId>,
        flanks: &mut BTreeSet<(u32, u32)>,
        counters: &mut TickCounters,
    ) -> usize {
        let Some(p) = self.combat.zone_policy.filter(|p| p.mode != Mode::Off) else {
            return 0;
        };
        if support.is_empty() {
            return 0;
        }
        let _zone = gwe_profiler::zone!("combat/zone_tactics");
        // Stable phase across save/restore. Rotate oversubscribed phases.
        let mut due = Vec::new();
        for (&(squad, _), &gunner) in support {
            let fresh = self.agents[gunner as usize].combat.supporting_until
                == tick.saturating_add(self.combat.timing.cover_ticks);
            if (fresh || u64::from(squad) % p.interval == tick % p.interval)
                && due.last() != Some(&squad)
            {
                due.push(squad);
            }
        }
        if due.is_empty() {
            return 0;
        }
        let start = ((tick / p.interval).wrapping_add(tick)) as usize % due.len();
        due.rotate_left(start);
        due.truncate(p.squads.min(MAX_MANEUVER_ATTEMPTS));
        let mut attempts = 0;
        // Detached squads have no ALife roster. Gather all due slots in one pass.
        let mut detached: BTreeMap<u32, Vec<usize>> = due
            .iter()
            .copied()
            .filter(|&s| self.alife.as_ref().and_then(|b| b.world.squad(s)).is_none())
            .map(|s| (s, Vec::new()))
            .collect();
        if !detached.is_empty() {
            for (slot, agent) in self.agents.iter().enumerate() {
                if let Some(rows) = agent.squad.and_then(|id| detached.get_mut(&id)) {
                    if rows.len() < p.members && !agent.removed && agent.combat.alive {
                        rows.push(slot);
                    }
                }
            }
        }
        for squad in due {
            if reserved.len() >= MAX_MANEUVER_RESERVATIONS {
                break;
            }
            self.combat.zone_stats[0] += 1;
            // Members must independently confirm the same hostile. A squad
            // report alone never permits shooting through an obstacle.
            let mut candidates = Vec::new();
            let roster = self.alife.as_ref().and_then(|b| b.world.squad(squad));
            // Online ALife already indexes each member by generation. Only
            // detached travel groups require a scan, shared by all their members.
            let mut scanned = 0;
            let size = roster.map_or_else(|| detached[&squad].len(), |r| r.members.len());
            for index in 0..size {
                let i = if let Some(r) = roster {
                    let id = r.members[index] as usize;
                    let Some(&slot) = self.alife_member_slot.get(id) else {
                        continue;
                    };
                    let Some(agent) = self.agents.get(slot as usize) else {
                        continue;
                    };
                    if self.alife_member_generation.get(id) != Some(&agent.generation) {
                        continue;
                    }
                    slot as usize
                } else {
                    detached[&squad][index]
                };
                let a = &self.agents[i];
                if a.squad != Some(squad) {
                    continue;
                }
                scanned += 1;
                if scanned > p.members {
                    break;
                }
                if a.removed
                    || !a.combat.alive
                    || a.combat.maneuver.is_some()
                    || a.combat.retreating
                    || a.combat.ammo == 0
                    || self.combat_is_panicking(i)
                    || self.combat_is_healing(i)
                    || tick < a.combat.suppressed_until
                {
                    continue;
                }
                let Some(target) = a.combat.target else {
                    continue;
                };
                let Some(&leader) = support.get(&(squad, target)) else {
                    continue;
                };
                if i == leader as usize || flanks.contains(&(squad, target)) {
                    continue;
                }
                let Some(enemy) = self.agents.get(target as usize) else {
                    continue;
                };
                if enemy.removed || !enemy.combat.alive || !self.combat_hostile(i, target as usize)
                {
                    continue;
                }
                let own = self.combat_ecs_pos(i);
                let dist = (own - self.combat_ecs_pos(target as usize)).length_squared();
                if dist > p.engage.powi(2)
                    || (own - self.combat_ecs_pos(leader as usize)).length_squared()
                        > p.radius.powi(2)
                {
                    continue;
                }
                candidates.push((target, leader, dist, a.id, a.generation, i));
                if candidates.len() >= p.members.saturating_sub(1) {
                    break;
                }
            }
            if p.members < 2 {
                continue;
            }
            // Most shared target, then distance and stable actor identity.
            let Some(&(target, leader, _, _, _, i)) = candidates.iter().min_by_key(|c| {
                (
                    std::cmp::Reverse(candidates.iter().filter(|x| x.0 == c.0).count()),
                    c.2.to_bits(),
                    c.3,
                    c.4,
                )
            }) else {
                continue;
            };
            self.combat.zone_stats[1] += 1;
            if p.mode == Mode::Observe {
                continue;
            }
            attempts += 1;
            let deadline = tick.saturating_add(
                self.combat
                    .timing
                    .cover_ticks
                    .saturating_mul(MANEUVER_DEADLINE_FACTOR),
            );
            let Some(order) =
                self.combat_pick_maneuver(i, target, Some(leader), deadline, reserved, counters)
            else {
                self.combat.zone_stats[2] += 1;
                continue;
            };
            reserved.insert(order.node);
            flanks.insert((squad, target));
            self.agents[i].combat.cover_until_tick = 0;
            self.agents[i].combat.maneuver = Some(order);
            self.combat.zone_stats[3] += 1;
            #[cfg(test)]
            if let Some(metrics) = &mut self.combat.tactics_metrics {
                metrics.assigned += 1;
            }
        }
        attempts
    }
}
