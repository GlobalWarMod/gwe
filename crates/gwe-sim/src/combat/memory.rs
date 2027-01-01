use super::*;

const THREATS_PER_SQUAD: usize = 4;
const REPORT_RADIUS: f32 = 8.0;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ThreatSource {
    Hearing,
    Damage,
    Sight,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ThreatReport {
    reporter: (usize, u32),
    enemy: (usize, u32),
    source: ThreatSource,
    position: Vec3,
    tick: u64,
    expires: u64,
}

impl ThreatReport {
    fn valid(self, agents: &[AgentSim], squad: u32, tick: u64) -> bool {
        let (reporter, reporter_generation) = self.reporter;
        let (enemy, enemy_generation) = self.enemy;
        tick < self.expires
            && agents.get(reporter).is_some_and(|a| {
                !a.removed && a.squad == Some(squad) && a.generation == reporter_generation
            })
            && agents
                .get(enemy)
                .is_some_and(|a| !a.removed && a.generation == enemy_generation)
            && WorldSim::agents_hostile(agents, reporter, enemy)
    }

    fn confidence(self) -> (ThreatSource, u64, std::cmp::Reverse<usize>) {
        (self.source, self.tick, std::cmp::Reverse(self.enemy.0))
    }
}

impl WorldSim {
    pub(in crate::sim) fn remember_squad_damage(
        &mut self,
        victim: usize,
        attacker: usize,
        origin: Vec3,
        tick: u64,
    ) {
        self.remember_squad_threat(victim, attacker, origin, ThreatSource::Damage, tick);
    }

    pub(super) fn remember_squad_threat(
        &mut self,
        reporter: usize,
        enemy: usize,
        position: Vec3,
        source: ThreatSource,
        tick: u64,
    ) {
        let Some(policy) = self.zone_combat() else {
            return;
        };
        let Some(squad) = self.agents[reporter].squad else {
            return;
        };
        if !position.is_finite()
            || !self.combat_hostile(reporter, enemy)
            || self.agents[reporter].removed
            || self.agents[enemy].removed
        {
            return;
        }
        let position = if source == ThreatSource::Sight {
            position
        } else {
            // Damage and sound indicate a coarse location at the event.
            const CELL: f32 = 6.0;
            Vec3::new(
                (position.x / CELL).round() * CELL,
                position.y,
                (position.z / CELL).round() * CELL,
            )
        };
        let duration = match source {
            ThreatSource::Sight => policy.contact_ticks,
            ThreatSource::Damage => (policy.contact_ticks / 2).max(1),
            ThreatSource::Hearing => (policy.contact_ticks / 3).max(1),
        };
        let report = ThreatReport {
            reporter: (reporter, self.agents[reporter].generation),
            enemy: (enemy, self.agents[enemy].generation),
            source,
            position,
            tick,
            expires: tick.saturating_add(duration),
        };
        let reports = self.combat.squad_threats.entry(squad).or_default();
        reports.retain(|r| r.valid(&self.agents, squad, tick));
        if let Some(previous) = reports.iter_mut().find(|r| r.enemy == report.enemy) {
            if report.confidence() >= previous.confidence() {
                *previous = report;
            }
        } else if reports.len() < THREATS_PER_SQUAD {
            reports.push(report);
        } else if let Some(weakest) = reports.iter_mut().min_by_key(|r| r.confidence()) {
            if report.confidence() > weakest.confidence() {
                *weakest = report;
            }
        }
    }

    pub(super) fn prune_squad_threats(&mut self, tick: u64) {
        self.combat.squad_threats.retain(|&squad, reports| {
            reports.retain(|r| r.valid(&self.agents, squad, tick));
            !reports.is_empty()
        });
    }

    pub(super) fn forget_squad_threats(&mut self, slot: usize) {
        self.combat.squad_threats.retain(|_, reports| {
            reports.retain(|r| r.enemy.0 != slot && r.reporter.0 != slot);
            !reports.is_empty()
        });
    }

    // Prioritize an ordinary, budgeted LOS check within the reported area.
    // Positions outside that area must be found by the normal local search.
    pub(super) fn remembered_squad_candidate(&self, slot: usize, tick: u64) -> Option<u32> {
        let policy = self.zone_combat()?;
        let agent = &self.agents[slot];
        let squad = agent.squad?;
        if self.agent_is_dog(slot)
            || self.combat_is_panicking(slot)
            || (agent.order.active && agent.order.source == OrderSource::Lua)
            || agent
                .pending_order
                .is_some_and(|order| order.source == OrderSource::Lua)
        {
            return None;
        }
        let own = self.combat.pos[slot];
        let range = policy.engage.min(self.combat.weapons[slot].range);
        self.combat
            .squad_threats
            .get(&squad)?
            .iter()
            .filter(|r| r.valid(&self.agents, squad, tick))
            .filter(|r| {
                let enemy = r.enemy.0;
                let candidate = self.combat.pos[enemy];
                !self.combat_hostile(slot, r.reporter.0)
                    && self.combat_hostile(slot, enemy)
                    && (candidate.y - r.position.y).abs() <= 3.0
                    && (candidate - r.position).length_squared() <= REPORT_RADIUS.powi(2)
                    && (r.position - own).length_squared() <= policy.radius.powi(2)
                    && (candidate - own).length_squared() <= range.powi(2)
            })
            .max_by(|a, b| {
                a.source
                    .cmp(&b.source)
                    .then_with(|| {
                        (b.position - own)
                            .length_squared()
                            .total_cmp(&(a.position - own).length_squared())
                    })
                    .then_with(|| a.tick.cmp(&b.tick))
                    .then_with(|| b.enemy.cmp(&a.enemy))
            })
            .map(|report| report.enemy.0 as u32)
    }
}
