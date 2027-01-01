use super::*;
use gwe_configs::zone_tactics::{Mode, Policy};

#[derive(Clone, Copy, Debug)]
pub(in crate::sim::combat) struct Pair {
    pub(super) squad: u32,
    pub(super) support_generation: u32,
    pub(super) threat_generation: u32,
    pub(in crate::sim::combat) progress_tick: u64,
    pub(super) distance: f32,
}

impl WorldSim {
    /// Synchronize metadata from the authoritative NPC equipment owner.
    /// The owner reapplies its current equipment when restoring a world.
    pub fn set_npc_tactical_weapon(
        &mut self,
        slot: usize,
        generation: u32,
        weapon: Option<WeaponProfile>,
    ) -> bool {
        if self.agents.get(slot).is_none_or(|agent| agent.removed || agent.generation != generation) {
            return false;
        }
        if let Some(weapon) = weapon {
            self.combat.zone_weapons.insert(slot, (generation, weapon));
        } else {
            self.combat.zone_weapons.remove(&slot);
        }
        true
    }

    /// Scheduled squads, confirmed pairs, rejected routes and committed flanks.
    pub fn zone_tactics_counts(&self) -> [u64; 4] {
        self.combat.zone_stats
    }

    pub(in crate::sim::combat) fn zone_combat(&self) -> Option<Policy> {
        self.combat.zone_policy.filter(|p| p.coordinate && p.mode == Mode::Combat)
    }

    pub(super) fn zone_member_available(&self, slot: usize) -> bool {
        let a = &self.agents[slot];
        !a.combat.retreating
            && !(a.order.active && a.order.source == OrderSource::Lua)
            && a.pending_order.is_none_or(|order| order.source != OrderSource::Lua)
    }

    pub(super) fn zone_pair_valid(
        &self, slot: usize, order: Maneuver, pair: Pair, p: Policy,
    ) -> bool {
        let supporter = order.support.unwrap() as usize;
        let target = order.threat as usize;
        let mover = &self.agents[slot];
        let gunner = &self.agents[supporter];
        let target_pos = self.combat_ecs_pos(target);
        mover.squad == Some(pair.squad)
            && mover.combat.ammo > 0
            && gunner.generation == pair.support_generation
            && self.agents[target].generation == pair.threat_generation
            && self.zone_member_available(slot)
            && self.zone_member_available(supporter)
            && !self.combat_hostile(slot, supporter)
            && self.combat_hostile(supporter, target)
            && (self.combat_ecs_pos(supporter) - target_pos).length_squared()
                <= self.zone_fire_range(supporter, p).powi(2)
            && self.zone_equipped_weapon(slot).is_none_or(|weapon| {
                horizontal_distance(order.destination, target_pos)
                    <= p.equipped_fire_range(weapon, self.combat.weapons[slot].range)
            })
            && (self.combat_ecs_pos(slot) - self.combat_ecs_pos(supporter)).length_squared()
                <= p.radius.powi(2)
    }

    pub(super) fn zone_coordinate(
        &mut self,
        tick: u64,
        support: &BTreeMap<(u32, u32), u32>,
        reserved: &mut BTreeSet<NodeId>,
        flanks: &mut BTreeSet<(u32, u32)>,
        paired: &BTreeSet<usize>,
        replan: &BTreeSet<u32>,
        counters: &mut TickCounters,
    ) -> usize {
        let Some(p) = self.combat.zone_policy.filter(|p| p.coordinate && p.mode != Mode::Off) else {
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
                == tick.saturating_add(self.combat.timing.cover_ticks.min(p.contact_ticks));
            if (fresh || replan.contains(&squad) || u64::from(squad) % p.interval == tick % p.interval)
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
        due.sort_by_key(|squad| !replan.contains(squad));
        due.truncate(p.squads.min(MAX_MANEUVER_ATTEMPTS));
        let mut attempts = 0;
        let mut proposals = 0;
        // Detached squads have no ALife roster. Gather all due slots in one pass.
        let mut detached: BTreeMap<u32, Vec<usize>> = due
            .iter()
            .copied()
            .filter(|&s| self.alife.as_ref().and_then(|b| b.world.squad(s)).is_none())
            .map(|s| (s, Vec::new()))
            .collect();
        if !detached.is_empty() {
            // Rotate the scan, not the allocation. Each detached squad still
            // stores at most the configured number of candidates.
            let start = roster_start(self.agents.len(), p.members, tick / p.interval);
            let mut pending = detached.len();
            for slot in (start..self.agents.len()).chain(0..start) {
                let agent = &self.agents[slot];
                if let Some(rows) = agent.squad.and_then(|id| detached.get_mut(&id)) {
                    if rows.len() < p.members && !agent.removed && agent.combat.alive {
                        rows.push(slot);
                        if rows.len() == p.members {
                            pending -= 1;
                            if pending == 0 { break; }
                        }
                    }
                }
            }
        }
        for squad in due {
            if reserved.len() >= MAX_MANEUVER_RESERVATIONS || proposals >= MAX_MANEUVER_ATTEMPTS {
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
            let start = roster_start(size, p.members, tick / p.interval);
            for offset in 0..size {
                let index = (start + offset) % size;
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
                    || !self.zone_member_available(i)
                    || paired.contains(&i)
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
                if i == leader as usize
                    || !self.zone_member_available(leader as usize)
                    || self.combat_hostile(i, leader as usize)
                    || !self.combat_hostile(leader as usize, target as usize)
                    || flanks.contains(&(squad, target))
                {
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
                // A previous shot does not guarantee that the gunner can
                // still cover this target after either actor has moved.
                let threat = self.combat_ecs_pos(target as usize);
                let gunner = self.combat_ecs_pos(leader as usize);
                let range = self.zone_fire_range(leader as usize, p);
                if (gunner - threat).length_squared() > range * range {
                    continue;
                }
                let dist = (own - threat).length_squared();
                if dist > p.engage.powi(2)
                    || (own - gunner).length_squared()
                        > p.radius.powi(2)
                {
                    continue;
                }
                // Move a shooter with an obstructed lane before interrupting
                // another squad member who can already engage the target.
                let blocked = a.combat.lane_step.is_some_and(|step| {
                    step.target == target as usize && tick.saturating_sub(step.tick) <= 1
                });
                candidates.push((target, leader, !blocked, dist, a.id, a.generation, i));
                if candidates.len() >= p.members.saturating_sub(1) {
                    break;
                }
            }
            if p.members < 2 {
                continue;
            }
            let mut committed = flanks.range((squad, 0)..=(squad, u32::MAX)).count();
            while committed < p.pairs {
                if proposals >= MAX_MANEUVER_ATTEMPTS || reserved.len() >= MAX_MANEUVER_RESERVATIONS
                {
                    break;
                }
                let Some((target, leader, i)) = best_pair(&candidates) else {
                    break;
                };
                proposals += 1;
                self.combat.zone_stats[1] += 1;
                if p.mode == Mode::Observe {
                    consume_pair(&mut candidates, target, leader, i);
                    committed += 1;
                    continue;
                }
                attempts += 1;
                let deadline = tick.saturating_add(
                    self.combat
                        .timing
                        .cover_ticks
                        .saturating_mul(MANEUVER_DEADLINE_FACTOR)
                        .min(p.role_ttl),
                );
                let retry = self.agents[i].combat.zone_retry
                    .filter(|&(_, until)| tick < until)
                    .map(|(node, _)| {
                        let mut excluded = reserved.clone();
                        excluded.insert(node);
                        excluded
                    });
                let Some(mut order) = self.combat_pick_maneuver(
                    i,
                    target,
                    Some(leader),
                    deadline,
                    retry.as_ref().unwrap_or(reserved),
                    counters,
                ) else {
                    // A blocked route disqualifies this candidate only. Retry
                    // another member under the same global attempt budget.
                    candidates.retain(|row| row.6 != i);
                    self.combat.zone_stats[2] += 1;
                    continue;
                };
                order.pair = Some(Pair {
                    squad,
                    support_generation: self.agents[leader as usize].generation,
                    threat_generation: self.agents[target as usize].generation,
                    progress_tick: tick,
                    distance: horizontal_distance(self.combat_ecs_pos(i), order.next_position()),
                });
                consume_pair(&mut candidates, target, leader, i);
                committed += 1;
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
        }
        attempts
    }
}

// Target, supporter, free lane, squared distance, stable id, generation, slot.
type Candidate = (u32, u32, bool, f32, u32, u32, usize);

fn best_pair(rows: &[Candidate]) -> Option<(u32, u32, usize)> {
    let &(target, leader, _, _, _, _, slot) = rows.iter().min_by_key(|c| {
        (
            std::cmp::Reverse(rows.iter().filter(|x| x.0 == c.0).count()),
            c.2,
            c.3.to_bits(),
            c.4,
            c.5,
        )
    })?;
    Some((target, leader, slot))
}

fn consume_pair(rows: &mut Vec<Candidate>, target: u32, leader: u32, slot: usize) {
    // One order per enemy. Neither partner may be reassigned in this round.
    rows.retain(|c| {
        c.0 != target
            && c.1 != leader
            && c.1 as usize != slot
            && c.6 != leader as usize
            && c.6 != slot
    });
}

#[test]
fn independent_pairs_prefer_shared_contact_then_stable_id() {
    let mut rows = vec![
        (3, 1, true, 1., 4, 1, 4),
        (5, 2, true, 9., 8, 1, 8),
        (5, 2, true, 9., 7, 1, 7),
        (6, 7, true, 16., 9, 1, 9),
    ];
    assert_eq!(best_pair(&rows), Some((5, 2, 7)));
    // A blocked member should be the one to move, without overriding
    // the common-target priority or changing the supporter's role.
    rows[1].2 = false;
    assert_eq!(best_pair(&rows), Some((5, 2, 8)));
    rows[1].2 = true;
    let mut retry = rows.clone();
    retry.retain(|c| c.6 != 7);
    assert_eq!(best_pair(&retry), Some((3, 1, 4)));
    consume_pair(&mut rows, 5, 2, 7);
    assert_eq!(best_pair(&rows), Some((3, 1, 4)));
    consume_pair(&mut rows, 3, 1, 4);
    assert_eq!(best_pair(&rows), None);
}


// Keep small squads in stable order. Slide by one to avoid an alias between
// the squad size and the member budget after a snapshot restore.
fn roster_start(size: usize, budget: usize, cycle: u64) -> usize {
    if size <= budget { 0 } else { (cycle % size as u64) as usize }
}

#[test]
fn oversized_roster_visits_every_member() {
    assert_eq!(roster_start(0, 4, 17), 0);
    assert_eq!(roster_start(4, 4, 17), 0);
    let mut visits = [0; 12];
    for cycle in 0..12 {
        let start = roster_start(12, 4, cycle);
        for offset in 0..4 { visits[(start + offset) % 12] += 1; }
    }
    assert_eq!(visits, [4; 12]);
}
