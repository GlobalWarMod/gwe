use super::*;
use gwe_configs::zone_tactics::Policy;
use gwe_items::Inventory;

const MEDKIT_SECTION: &str = "medkit";
const AID_REACH: f32 = 2.5;
const MEDKIT_ISSUE_BUDGET: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Medkit {
    #[default]
    Unissued,
    Treating,
    Spent,
    Carried(Box<Inventory>),
    Assisted,
}

impl Medkit {
    fn issue() -> Self {
        let mut inventory = Box::new(Inventory::new());
        inventory.add(MEDKIT_SECTION, 1);
        Self::Carried(inventory)
    }

    fn consume(&mut self, next: Self) -> bool {
        let Self::Carried(inventory) = self else {
            return false;
        };
        if !inventory.remove(MEDKIT_SECTION, 1) {
            return false;
        }
        *self = next;
        true
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct NpcState {
    pub(super) downed: bool,
    zombie_recovery: bool,
    medkit: Medkit,
    finisher: Option<(u32, u32, u64)>,
}

impl NpcState {
    pub(super) fn clear_wound(&mut self) {
        self.downed = false;
        self.zombie_recovery = false;
        self.finisher = None;
        if self.medkit == Medkit::Assisted {
            self.medkit = Medkit::Spent;
        }
    }

    pub(super) fn retain_wound(&mut self, policy: Policy) {
        if if self.zombie_recovery {
            !policy.zombied
        } else {
            !policy.wounds
        } {
            self.clear_wound();
        }
    }

    pub(super) fn has_state(&self) -> bool {
        self.downed || self.medkit != Medkit::Unissued
    }

    pub(super) fn encode(&self, w: &mut Writer, level_archive: bool) {
        w.bool(self.downed);
        w.bool(self.zombie_recovery);
        // Carried encodes the one standard item issued by Extra. Older
        // Treating/Spent tags still represent a committed consumption.
        w.u8(match self.medkit {
            Medkit::Unissued => 0,
            Medkit::Treating => 1,
            Medkit::Spent => 2,
            Medkit::Carried(_) => 3,
            Medkit::Assisted => 4,
        });
        let finisher = self.finisher.filter(|_| !level_archive);
        w.bool(finisher.is_some());
        if let Some((slot, generation, until)) = finisher {
            w.u32(slot);
            w.u32(generation);
            w.u64(until);
        }
    }

    pub(super) fn decode(
        r: &mut Reader<'_>,
        count: usize,
        tick: u64,
        hz: u32,
        alive: bool,
        version: u32,
    ) -> Result<Self, String> {
        let invalid = |_| String::from("cannot read combat Extra state");
        let downed = r.bool().map_err(invalid)?;
        let zombie_recovery = r.bool().map_err(invalid)?;
        let medkit = match r.u8().map_err(invalid)? {
            0 => Medkit::Unissued,
            1 => Medkit::Treating,
            2 => Medkit::Spent,
            3 if version >= 11 => Medkit::issue(),
            4 if version >= 11 && downed && !zombie_recovery => Medkit::Assisted,
            _ => return Err("invalid combat medkit state".into()),
        };
        let finisher = if r.bool().map_err(invalid)? {
            let slot = r.u32().map_err(invalid)?;
            let generation = r.u32().map_err(invalid)?;
            let until = r.u64().map_err(invalid)?;
            if slot as usize >= count
                || generation == 0
                || until > tick.saturating_add(60 * u64::from(hz))
            {
                return Err("invalid finishing assignment".into());
            }
            (until > tick).then_some((slot, generation, until))
        } else {
            None
        };
        if (downed && !alive) || (!downed && (zombie_recovery || finisher.is_some())) {
            return Err("invalid combat Extra wound state".into());
        }
        Ok(Self {
            downed,
            zombie_recovery,
            medkit,
            finisher,
        })
    }
}

impl WorldSim {
    /// An incapacitated NPC still occupies its living actor slot.
    pub fn agent_downed(&self, slot: usize) -> bool {
        self.agents.get(slot).is_some_and(|agent| {
            !agent.removed && agent.combat.alive && agent.combat.extra.downed
        })
    }

    fn extra_policy(&self) -> Option<Policy> {
        self.combat.zone_policy.filter(Policy::extra_active)
    }

    fn extra_is_zombie(&self, slot: usize) -> bool {
        self.agent_squad(slot)
            .and_then(|id| self.alife.as_ref()?.world.squad(id))
            .is_some_and(|squad| squad.faction == "zombied")
    }

    /// Resolve an accepted impact before storing health or publishing death.
    /// The wound roll uses the shot key and the target incarnation, leaving the
    /// movement and shooting RNG streams untouched.
    pub(in crate::sim) fn combat_hp_after_damage(
        &mut self,
        slot: usize,
        hp: f32,
        amount: f32,
        firearm: Option<(u64, bool)>,
    ) -> f32 {
        let after = (hp - amount).max(0.0);
        let (Some((key, head)), Some(policy)) = (firearm, self.extra_policy()) else {
            return after;
        };
        if self.agent_is_dog(slot) {
            return after;
        }

        let zombie = policy.zombied && self.extra_is_zombie(slot);
        let after = if zombie {
            (hp - amount * if head { 1.5 } else { 0.5 }).max(0.0)
        } else {
            after
        };
        if head || (!policy.wounds && !zombie) || self.agents[slot].combat.extra.downed {
            return after;
        }

        let agent = &self.agents[slot];
        let max_hp = self
            .world
            .get::<Agent>(agent.entity)
            .map_or(100.0, |a| a.max_hp);
        let threshold = max_hp * policy.wound_health;
        if after > threshold {
            return after;
        }

        if after == 0.0 && !zombie {
            let identity = (u64::from(agent.id) << 32) | u64::from(agent.generation);
            let roll = (mix64(key ^ mix64(identity)) >> 40) as f32 / 16_777_216.0;
            if roll >= policy.wound_survival {
                return after;
            }
        }

        self.combat_drop_target(slot, true);
        let agent = &mut self.agents[slot];
        agent.combat.extra.downed = true;
        agent.combat.extra.zombie_recovery = zombie;
        agent.combat.timed_action = NO_ACTION;
        agent.combat.retreating = false;
        agent.combat.clear_maneuver();
        if after == 0.0 {
            (threshold * 0.5).min(hp)
        } else {
            after
        }
    }

    pub(super) fn extra_finish_range(
        combat: &CombatCtx,
        target: &AgentCombat,
        weapon_range: f32,
    ) -> f32 {
        if target.extra.downed {
            if let Some(policy) = combat.zone_policy.filter(Policy::extra_active) {
                return weapon_range.min(policy.finish_distances[2]);
            }
        }
        weapon_range
    }

    fn extra_finish_admission(&self, shooter: usize, target: usize, policy: Policy) -> bool {
        let agent = &self.agents[shooter];
        let limit = if agent.combat.target.is_some() {
            policy.finish_distances[2]
        } else if agent.order.active && agent.order.source == OrderSource::Alife {
            policy.finish_distances[1]
        } else {
            policy.finish_distances[0]
        };
        !agent.removed
            && agent.combat.alive
            && !agent.combat.extra.downed
            && !self.agent_is_dog(shooter)
            && !self.combat_is_healing(shooter)
            && !self.combat_is_panicking(shooter)
            && (!agent.order.active
                || !agent.order.mandatory
                || agent.order.source == OrderSource::Alife)
            && self.combat_hostile(shooter, target)
            && self.combat_pos_dist(shooter, target) <= limit
    }

    fn extra_finish_owner(&self, target: usize, tick: u64) -> Option<usize> {
        let (slot, generation, until) = self.agents[target].combat.extra.finisher?;
        let owner = self.agents.get(slot as usize)?;
        (tick < until
            && !owner.removed
            && owner.combat.alive
            && !owner.combat.extra.downed
            && owner.generation == generation
            && owner.combat.target == Some(target as u32))
        .then_some(slot as usize)
    }

    pub(in crate::sim) fn extra_release_finish(&mut self, shooter: usize) {
        let agent = &self.agents[shooter];
        let Some(target) = agent.combat.target.map(|t| t as usize) else {
            return;
        };
        let generation = agent.generation;
        if let Some(target) = self.agents.get_mut(target) {
            if target
                .combat
                .extra
                .finisher
                .is_some_and(|(slot, owner, _)| slot as usize == shooter && owner == generation)
            {
                target.combat.extra.finisher = None;
            }
        }
    }

    pub(super) fn extra_claim_finish(&mut self, shooter: usize, target: usize, tick: u64) -> bool {
        if !self.agents[target].combat.extra.downed {
            return true;
        }
        let Some(policy) = self.extra_policy() else {
            return true;
        };
        if let Some(owner) = self.extra_finish_owner(target, tick) {
            return owner == shooter;
        }
        if self.agents[target]
            .combat
            .extra
            .finisher
            .is_some_and(|(owner, generation, until)| {
                owner as usize == shooter
                    && generation == self.agents[shooter].generation
                    && tick >= until
            })
            || !self.extra_finish_admission(shooter, target, policy)
        {
            return false;
        }
        self.agents[target].combat.extra.finisher = Some((
            shooter as u32,
            self.agents[shooter].generation,
            tick.saturating_add(policy.finish_timeout),
        ));
        true
    }

    fn extra_find_finisher(
        &mut self,
        target: usize,
        tick: u64,
        budget: &mut usize,
        counters: &mut TickCounters,
    ) {
        let Some(policy) = self.extra_policy() else {
            return;
        };
        if *budget == 0 || self.extra_finish_owner(target, tick).is_some() {
            return;
        }
        *budget -= 1;
        let center = self.combat.pos[target];
        let extent = Vec3::new(
            policy.finish_distances[0].max(policy.finish_distances[1]),
            policy.floor,
            policy.finish_distances[0].max(policy.finish_distances[1]),
        );
        let mut candidates = [0; 32];
        let mut count = 0;
        self.combat.search.visit_box_until(
            &self.combat.pos,
            &self.combat.scan_alive,
            center - extent,
            center + extent,
            |slot| {
                candidates[count] = slot;
                count += 1;
                count == candidates.len()
            },
        );
        let best = candidates[..count]
            .iter()
            .copied()
            .filter(|&slot| {
                (self.combat.pos[slot].y - center.y).abs() <= policy.floor
                    && self.agents[slot].combat.target.is_none()
                    && self.extra_finish_admission(slot, target, policy)
                    && self.extra_finish_route_possible(slot, target)
            })
            .min_by(|&a, &b| {
                self.combat_pos_dist(a, target)
                    .total_cmp(&self.combat_pos_dist(b, target))
                    .then(a.cmp(&b))
            });
        if let Some(slot) = best {
            let ray = combat_ray(
                &self.physics,
                self.combat.pos[slot],
                self.combat.pos[target],
            );
            if record_los(ray, counters) {
                self.combat_acquire(slot, target, tick, counters);
            }
        }
    }

    fn extra_finish_route_possible(&self, shooter: usize, target: usize) -> bool {
        let Some(graph) = self.nav.as_ref() else {
            return true;
        };
        let node = |slot| {
            let at = self.combat_ecs_pos(slot);
            let floor = at.y - self.nav_y_offset;
            graph.nearest_node_filtered(
                [at.x, floor, at.z],
                1.0,
                &NodeFilter::floor(floor, NAV_ARRIVAL_HEIGHT),
            )
        };
        match (node(shooter), node(target)) {
            (Some(start), Some(goal)) => {
                graph.can_reach_with_options(start, goal, &self.nav_options) != Some(false)
            }
            _ => false,
        }
    }

    pub(super) fn close_approach_deadline(
        combat: &CombatCtx,
        agent: &AgentCombat,
        target: &AgentCombat,
        slot: usize,
    ) -> u64 {
        if let Some((owner, _, until)) = target.extra.finisher {
            if owner as usize == slot {
                return until;
            }
        }
        agent
            .action_start_tick
            .saturating_add(combat.timing.approach_timeout_ticks)
    }

    pub(super) fn extra_issue_medkits(&mut self, tick: u64) {
        let Some(policy) = self.extra_policy().filter(|policy| policy.medkits) else {
            return;
        };
        let count = self.agents.len();
        if count == 0 {
            return;
        }
        let start = (tick as usize).wrapping_mul(MEDKIT_ISSUE_BUDGET) % count;
        for offset in 0..count.min(MEDKIT_ISSUE_BUDGET) {
            let slot = (start + offset) % count;
            let agent = &self.agents[slot];
            if !agent.removed
                && agent.combat.alive
                && agent.combat.extra.medkit == Medkit::Unissued
                && !self.agent_is_dog(slot)
                && !(policy.zombied && self.extra_is_zombie(slot))
            {
                self.agents[slot].combat.extra.medkit = Medkit::issue();
            }
        }
    }

    pub(super) fn extra_allow_heal(&mut self, slot: usize) -> bool {
        let Some(policy) = self.extra_policy() else {
            return true;
        };
        if !policy.medkits || (policy.zombied && self.extra_is_zombie(slot)) {
            return true;
        }
        let kit = &mut self.agents[slot].combat.extra.medkit;
        matches!(kit, Medkit::Treating | Medkit::Assisted) || kit.consume(Medkit::Treating)
    }

    pub(super) fn extra_finish_heal(&mut self, slot: usize) {
        let kit = &mut self.agents[slot].combat.extra.medkit;
        if matches!(kit, Medkit::Treating | Medkit::Assisted) {
            *kit = Medkit::Spent;
        }
    }

    fn extra_accept_ally_aid(
        &mut self,
        target: usize,
        tick: u64,
        budget: &mut usize,
        counters: &mut TickCounters,
    ) -> bool {
        let Some(policy) = self.extra_policy().filter(|policy| policy.medkits) else {
            return false;
        };
        if *budget == 0 || self.agents[target].combat.extra.medkit != Medkit::Spent {
            return false;
        }
        *budget -= 1;
        let center = self.combat.pos[target];
        let extent = Vec3::new(AID_REACH, policy.floor.min(AID_REACH), AID_REACH);
        let squad = self.agent_squad(target);
        let team = self.agents[target].combat.team;
        let mut best: Option<(f32, usize)> = None;
        let mut search = std::mem::take(&mut self.combat.search);
        search.visit_box_until(
            &self.combat.pos,
            &self.combat.scan_alive,
            center - extent,
            center + extent,
            |slot| {
                let donor = &self.agents[slot];
                let distance = self.combat_pos_dist(slot, target);
                let compatible = match (squad, self.agent_squad(slot)) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => donor.combat.team == team,
                    _ => false,
                };
                if slot != target
                    && compatible
                    && !donor.removed
                    && donor.combat.alive
                    && !donor.combat.extra.downed
                    && donor.combat.target.is_none()
                    && matches!(donor.combat.extra.medkit, Medkit::Carried(_))
                    && !self.agent_is_dog(slot)
                    && !(policy.zombied && self.extra_is_zombie(slot))
                    && !self.combat_is_healing(slot)
                    && !self.combat_is_panicking(slot)
                    && tick.saturating_sub(donor.combat.last_damaged_tick)
                        >= self.combat.timing.heal_safe_ticks
                    && (self.combat.pos[slot].y - center.y).abs() <= extent.y
                    && distance <= AID_REACH
                    && best.is_none_or(|current| (distance, slot) < current)
                {
                    best = Some((distance, slot));
                }
                false
            },
        );
        self.combat.search = search;
        let Some((_, donor)) = best else {
            return false;
        };
        let ray = combat_ray(&self.physics, self.combat.pos[donor], center);
        if !record_los(ray, counters)
            || !self.agents[donor].combat.extra.medkit.consume(Medkit::Spent)
        {
            return false;
        }
        self.agents[target].combat.extra.medkit = Medkit::Assisted;
        true
    }

    pub(super) fn extra_recover_wounded(&mut self, tick: u64, counters: &mut TickCounters) {
        let Some(policy) = self.extra_policy() else {
            return;
        };
        if !policy.wounds && !policy.zombied {
            return;
        }
        let mut finish_budget = 4;
        let mut aid_budget = 4;
        let count = self.agents.len();
        for offset in 0..count {
            let slot = (offset + tick as usize) % count;
            let agent = &self.agents[slot];
            if agent.removed || !agent.combat.extra.downed {
                continue;
            }
            let zombie = agent.combat.extra.zombie_recovery;
            self.extra_find_finisher(slot, tick, &mut finish_budget, counters);
            let safe_ticks = if zombie {
                4 * u64::from(self.hz)
            } else {
                self.combat.timing.heal_safe_ticks
            };
            if tick.saturating_sub(self.agents[slot].combat.last_damaged_tick) < safe_ticks
                || (!zombie
                    && !self.extra_allow_heal(slot)
                    && !self.extra_accept_ally_aid(slot, tick, &mut aid_budget, counters))
            {
                continue;
            }
            let max_hp = self
                .world
                .get::<Agent>(self.agents[slot].entity)
                .map_or(100.0, |a| a.max_hp);
            let goal = npc::HEAL_GOAL_HP.min(max_hp);
            let hp = if zombie {
                goal
            } else {
                (self.combat_hp(slot) + COMBAT_HEAL_RATE * self.dt).min(goal)
            };
            self.combat_set_hp(slot, hp);
            if hp >= goal {
                self.agents[slot].combat.extra.clear_wound();
                if !zombie {
                    self.extra_finish_heal(slot);
                    counters.heals += 1;
                }
                if let Some(brain) = self.brains.brain_mut(slot) {
                    Self::sync_health_fact(brain, hp, self.combat.heal_threshold);
                }
            }
        }
    }

    pub(super) fn extra_alert_zombies(
        &mut self,
        attacker: usize,
        victim: usize,
        tick: u64,
        counters: &mut TickCounters,
    ) {
        if self.extra_policy().is_none_or(|policy| !policy.zombied) || !self.extra_is_zombie(victim)
        {
            return;
        }
        let count = self.agents.len();
        let start = (victim + tick as usize) % count;
        let mut alerted = 0;
        for offset in 0..count.min(64) {
            let slot = (start + offset) % count;
            let agent = &self.agents[slot];
            if slot != victim
                && !agent.removed
                && agent.combat.target.is_none()
                && self.combat_hostile(slot, attacker)
                && self.combat_pos_dist(slot, victim) <= 25.0
                && self.extra_is_zombie(slot)
                && !agent.combat.extra.downed
            {
                self.combat_acquire(slot, attacker, tick, counters);
                alerted += 1;
                if alerted == 4 {
                    break;
                }
            }
        }
    }
}
