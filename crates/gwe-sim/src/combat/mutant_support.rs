use gwe_configs::zone_tactics::Mode;

use super::*;

const MAX_RESPONSE_RAYS: usize = 12;

/// Cumulative Zone Tactics diagnostics for confirmed mutant attacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MutantSupportMetrics {
    /// Confirmed attacks processed by the support policy.
    pub threats: u64,
    /// Available helpers with a clear line of sight.
    pub candidates: u64,
    /// Contacts assigned or renewed by Combat mode.
    pub assigned: u64,
    /// Shots held because an ally was behind a mutant.
    pub held_fire_behind: u64,
    /// Contacts removed after timeout or loss of their mutant target.
    pub expired: u64,
}

impl WorldSim {
    /// Returns cumulative diagnostics for the current simulation instance.
    pub fn mutant_support_metrics(&self) -> MutantSupportMetrics {
        self.combat.mutant_support_metrics
    }

    pub(super) fn combat_expire_mutant_contact(&mut self, slot: usize, tick: u64) -> bool {
        let c = &self.agents[slot].combat;
        if c.mutant_contact_until == 0 {
            return false;
        }
        let enabled = self
            .combat
            .zone_policy
            .is_some_and(|p| p.monster_help && p.mode == Mode::Combat);
        if enabled
            && tick < c.mutant_contact_until
            && c.target
                .is_some_and(|t| self.agent_alive(t as usize) && self.agent_is_dog(t as usize))
        {
            return false;
        }
        self.combat_drop_target(slot, true);
        self.combat.mutant_support_metrics.expired += 1;
        true
    }

    pub(in crate::sim) fn combat_revoke_mutant_contacts(&mut self, mutant: usize) {
        for slot in 0..self.agents.len() {
            let contact = &self.agents[slot].combat;
            if contact.target == Some(mutant as u32) && contact.mutant_contact_until != 0 {
                self.combat_drop_target(slot, true);
                self.combat.mutant_support_metrics.expired += 1;
            }
        }
    }

    // Only the damage path can publish a confirmed attack. A fresh LOS keeps
    // blocked residents out of the assist list and the ray budget is shared
    // across all simultaneous attacks.
    pub(super) fn combat_note_mutant_attack(
        &mut self,
        mutant: usize,
        victim: usize,
        tick: u64,
        counters: &mut TickCounters,
    ) -> bool {
        let Some(policy) = self
            .combat
            .zone_policy
            .filter(|p| p.monster_help && p.mode != Mode::Off)
        else {
            return false;
        };
        let authoritative = policy.mode == Mode::Combat;
        self.combat.mutant_support_metrics.threats += 1;
        let budget = self
            .combat
            .mutant_support_rays_left
            .min(self.combat.alert_budget);
        if budget == 0 {
            return authoritative;
        }

        let positions = &self.combat.pos;
        let origin = positions[victim];
        let threat = positions[mutant];
        let victim_agent = &self.agents[victim];
        let radius = Vec3::splat(policy.monster_help_dist);
        let agents = &self.agents;
        let mut shortlist = [(f32::INFINITY, usize::MAX); MAX_RESPONSE_RAYS];
        let mut search = std::mem::take(&mut self.combat.search);
        search.visit_box(
            positions,
            &self.combat.scan_alive,
            origin - radius,
            origin + radius,
            |slot| {
                let candidate = &agents[slot];
                let same_group = match victim_agent.squad {
                    Some(squad) => candidate.squad == Some(squad),
                    None => {
                        candidate.squad.is_none()
                            && candidate.combat.team == victim_agent.combat.team
                    }
                };
                let protects_order = |source| matches!(source, OrderSource::Lua | OrderSource::Alife);
                if slot == mutant
                    || candidate.removed
                    || !candidate.combat.alive
                    || !same_group
                    || self.agent_is_dog(slot)
                    || self.combat_is_healing(slot)
                    || self.combat_is_panicking(slot)
                    || self.combat_hp(slot) < self.combat.heal_threshold
                    || candidate
                        .combat
                        .target
                        .is_some_and(|t| t as usize != mutant)
                    || candidate.order.active && protects_order(candidate.order.source)
                    || candidate.pending_order.is_some_and(|order| protects_order(order.source))
                {
                    return;
                }
                let position = positions[slot];
                let distance = (position - origin).length_squared();
                let range = self.zone_fire_range(slot, policy);
                if distance > policy.monster_help_dist.powi(2)
                    || (position - threat).length_squared() > range.powi(2)
                    || (position.y - threat.y).abs() > policy.floor
                {
                    return;
                }
                let item = (distance, slot);
                let at = shortlist.partition_point(|entry| *entry < item);
                if at < shortlist.len() {
                    let end = shortlist.len() - 1;
                    shortlist.copy_within(at..end, at + 1);
                    shortlist[at] = item;
                }
            },
        );

        self.combat.search = search;
        let mut tested = 0;
        for (_, slot) in shortlist {
            if slot == usize::MAX || tested == budget {
                break;
            }
            tested += 1;
            let ray = combat_ray(&self.physics, self.combat.pos[slot], threat);
            let visible = if authoritative {
                record_los(ray, counters)
            } else {
                !ray.1
            };
            if !visible {
                continue;
            }
            self.combat.mutant_support_metrics.candidates += 1;
            if authoritative {
                let current = &self.agents[slot].combat;
                if current.target.is_none() {
                    self.combat_acquire_contact(slot, mutant, tick, counters);
                }
                self.agents[slot].combat.mutant_contact_until =
                    tick.saturating_add(policy.contact_ticks);
                self.combat.mutant_support_metrics.assigned += 1;
            }
        }
        self.combat.mutant_support_rays_left -= tested;
        if authoritative {
            self.combat.alert_budget -= tested;
        }
        authoritative
    }
}
