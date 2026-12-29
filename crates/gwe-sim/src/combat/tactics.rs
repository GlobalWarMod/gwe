use std::collections::{BTreeMap, BTreeSet};

use super::*;

pub(super) const ARRIVAL_RADIUS: f32 = 0.30;
const LOCAL_REACH: f32 = 6.0;
const MAX_MANEUVER_ATTEMPTS: usize = 8;
const MAX_MANEUVER_RESERVATIONS: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(super) struct Maneuver {
    pub(super) destination: Vec3,
    pub(super) deadline: u64,
    pub(super) threat: u32,
    pub(super) support: Option<u32>,
    node: NodeId,
}

impl WorldSim {
    pub(super) fn combat_apply_position_fire(&mut self, shooter: usize, target: usize, tick: u64) {
        let hold = self.combat.timing.cover_ticks;
        self.agents[shooter].combat.supporting_until = tick.saturating_add(hold);
        let defender = &mut self.agents[target].combat;
        defender.suppressed_until = tick.saturating_add((hold / 3).max(1));
        defender.pressure_source = Some(shooter as u32);
    }

    pub(in crate::sim) fn combat_tactics(&mut self, tick: u64, counters: &mut TickCounters) {
        if self.nav.is_none() || self.agents.is_empty() {
            return;
        }

        // A position is reserved by one agent. Validate old reservations before
        // allocating new ones, in stable slot order.
        let mut reserved = BTreeSet::new();
        let mut flanks = BTreeSet::new();
        let mut support = BTreeMap::new();
        for i in 0..self.agents.len() {
            let agent = &self.agents[i];
            let state = &agent.combat;
            if state.maneuver.is_none()
                && state.alive
                && !agent.removed
                && tick < state.supporting_until
                && tick >= state.suppressed_until
                && !self.combat_is_panicking(i)
                && !self.combat_is_healing(i)
                && state.ammo > 0
            {
                if let (Some(squad), Some(threat)) = (agent.squad, state.target) {
                    support.entry((squad, threat)).or_insert(i as u32);
                }
            }
        }

        for i in 0..self.agents.len() {
            let Some(maneuver) = self.agents[i].combat.maneuver else {
                continue;
            };
            let state = &self.agents[i].combat;
            let threat = maneuver.threat as usize;
            let own = self.combat_ecs_pos(i);
            let held_until = state.cover_until_tick;
            let holding = held_until != 0;
            let group = self.agents[i].squad.map(|squad| (squad, maneuver.threat));
            let arrived = horizontal_distance(own, maneuver.destination) <= ARRIVAL_RADIUS
                && (own.y - maneuver.destination.y).abs() <= NAV_ARRIVAL_HEIGHT;
            let eligible = self.combat_maneuver_valid(i, maneuver, tick)
                && maneuver.support.is_none_or(|support| {
                    record_los(
                        combat_ray(
                            &self.physics,
                            self.combat_ecs_pos(support as usize),
                            self.combat_ecs_pos(threat),
                        ),
                        counters,
                    )
                })
                && !reserved.contains(&maneuver.node)
                && (maneuver.support.is_none() || !group.is_some_and(|key| flanks.contains(&key)));

            if !eligible
                || (!holding && tick >= maneuver.deadline)
                || (holding && (!arrived || tick >= held_until))
            {
                self.combat_clear_maneuver(i);
                continue;
            }
            if arrived {
                if maneuver.support.is_some() {
                    self.combat_clear_maneuver(i);
                    continue;
                }
                if !self.combat_protected(self.combat_ecs_pos(threat), own, counters) {
                    self.combat_clear_maneuver(i);
                    continue;
                }
                if !holding {
                    self.agents[i].combat.cover_until_tick =
                        tick.saturating_add(self.combat.timing.cover_ticks);
                    self.combat.covers += 1;
                }
            } else if !self.combat_clear_leg(own, maneuver.destination, counters) {
                self.combat_clear_maneuver(i);
                continue;
            }
            reserved.insert(maneuver.node);
            if let Some(key) = group.filter(|_| maneuver.support.is_some()) {
                flanks.insert(key);
            }
        }

        let n = self.agents.len();
        let stride = COMBAT_SENSE_STRIDE;
        let offset = ((tick as usize / stride).wrapping_mul(41)) % n;
        let mut attempts = 0;
        for i in sense_order(n, offset, (tick as usize) % stride) {
            if attempts == MAX_MANEUVER_ATTEMPTS || reserved.len() >= MAX_MANEUVER_RESERVATIONS {
                break;
            }
            let agent = &self.agents[i];
            let state = &agent.combat;
            if !state.alive
                || agent.removed
                || state.maneuver.is_some()
                || self.combat_is_panicking(i)
            {
                continue;
            }
            let pressed = tick < state.suppressed_until;
            let (threat, covering) = if state.retreating {
                (state.last_attacker, true)
            } else if pressed {
                (state.pressure_source, true)
            } else {
                (state.target, false)
            };
            let Some(threat) = threat else { continue };
            if !self.agents[threat as usize].combat.alive
                || !self.combat_hostile(i, threat as usize)
            {
                continue;
            }
            let group = agent.squad.map(|squad| (squad, threat));
            let covering_fire = if covering {
                None
            } else {
                let Some(key) = group else { continue };
                let Some(&supporter) = support.get(&key) else {
                    continue;
                };
                if supporter as usize == i
                    || flanks.contains(&key)
                    || state.ammo == 0
                    || self.combat_is_healing(i)
                {
                    continue;
                }
                Some(supporter)
            };
            attempts += 1;
            let deadline = tick.saturating_add(self.combat.timing.cover_ticks.saturating_mul(3));
            let Some(maneuver) =
                self.combat_pick_maneuver(i, threat, covering_fire, deadline, &reserved, counters)
            else {
                continue;
            };
            self.agents[i].combat.cover_until_tick = 0;
            self.agents[i].combat.maneuver = Some(maneuver);
            reserved.insert(maneuver.node);
            if let Some(key) = group.filter(|_| covering_fire.is_some()) {
                flanks.insert(key);
            }
        }
    }

    fn combat_maneuver_valid(&self, i: usize, maneuver: Maneuver, tick: u64) -> bool {
        let agent = &self.agents[i];
        let state = &agent.combat;
        let threat = maneuver.threat as usize;
        if !state.alive
            || agent.removed
            || self.agents[threat].removed
            || self.combat_is_panicking(i)
            || !self.agents[threat].combat.alive
            || !self.combat_hostile(i, threat)
            || (self.combat_ecs_pos(i).y - self.combat_ecs_pos(threat).y).abs() > NAV_ARRIVAL_HEIGHT
        {
            return false;
        }
        let Some(support) = maneuver.support else {
            if state.retreating {
                return state.last_attacker == Some(maneuver.threat);
            }
            return state.pressure_source == Some(maneuver.threat);
        };
        let supporter = &self.agents[support as usize];
        let gunner = &supporter.combat;
        state.target == Some(maneuver.threat)
            && !state.retreating
            && tick >= state.suppressed_until
            && !self.combat_is_healing(i)
            && agent.squad.is_some()
            && agent.squad == supporter.squad
            && gunner.alive
            && !supporter.removed
            && gunner.target == state.target
            && gunner.ammo > 0
            && !self.combat_is_panicking(support as usize)
            && !self.combat_is_healing(support as usize)
            && gunner.maneuver.is_none()
            && tick >= gunner.suppressed_until
            && tick < gunner.supporting_until
    }

    fn combat_clear_maneuver(&mut self, i: usize) {
        let state = &mut self.agents[i].combat;
        state.maneuver = None;
        state.cover_until_tick = 0;
    }

    fn combat_pick_maneuver(
        &self,
        i: usize,
        threat: u32,
        support: Option<u32>,
        deadline: u64,
        reserved: &BTreeSet<NodeId>,
        counters: &mut TickCounters,
    ) -> Option<Maneuver> {
        let graph = self.nav.as_ref()?;
        let own = self.combat_ecs_pos(i);
        let enemy = self.combat_ecs_pos(threat as usize);
        if let Some(support) = support {
            if !record_los(
                combat_ray(&self.physics, self.combat_ecs_pos(support as usize), enemy),
                counters,
            ) {
                return None;
            }
        }
        let floor = own.y - self.nav_y_offset;
        let filter = NodeFilter::floor(floor, NAV_ARRIVAL_HEIGHT);
        let start = graph.nearest_node_filtered([own.x, floor, own.z], 1.0, &filter)?;
        let line = enemy - own;
        let horizontal = Vec3::new(line.x, 0.0, line.z);
        if line.y.abs() > NAV_ARRIVAL_HEIGHT
            || !(1.0..=COMBAT_SENSE_RANGE).contains(&horizontal.length())
        {
            return None;
        }
        let lateral = Vec3::new(-line.z, 0.0, line.x).normalize_or_zero();
        for side in [1.0, -1.0] {
            for distance in [2.0, 4.0] {
                let point = own + lateral * (side * distance);
                let Some(node) =
                    graph.nearest_node_filtered([point.x, floor, point.z], 0.75, &filter)
                else {
                    continue;
                };
                if reserved.contains(&node)
                    || graph.can_reach_with_options(start, node, &self.nav_options) == Some(false)
                {
                    continue;
                }
                let limits = PathLimits::default().max_expansions(64).max_path_nodes(24);
                let PathResult::Found(path) =
                    graph.find_path_with_options(start, node, limits, &self.nav_options)
                else {
                    continue;
                };
                let [x, y, z] = graph.node_position(node);
                if path.cost > LOCAL_REACH {
                    continue;
                }
                let destination = Vec3::new(x, y + self.nav_y_offset, z);
                if graph
                    .nearest_node_filtered(
                        [(own.x + x) * 0.5, (floor + y) * 0.5, (own.z + z) * 0.5],
                        0.75,
                        &filter,
                    )
                    .is_none()
                    || !self.combat_clear_leg(own, destination, counters)
                {
                    continue;
                }
                let valid = if let Some(support) = support {
                    let gunner = self.combat_ecs_pos(support as usize);
                    let movement = destination - own;
                    let bearing = gunner - enemy;
                    let final_bearing = destination - enemy;
                    let lateral_change =
                        (bearing.x * final_bearing.z - bearing.z * final_bearing.x).abs();
                    let cross_start = bearing.x * (own.z - enemy.z) - bearing.z * (own.x - enemy.x);
                    let cross_end = bearing.x * final_bearing.z - bearing.z * final_bearing.x;
                    movement.length() <= LOCAL_REACH
                        && cross_start * cross_end >= 0.0
                        && lateral_change >= horizontal_distance(gunner, enemy) * 1.5
                        && horizontal_distance(destination, enemy) <= self.combat.weapons[i].range
                        && record_los(combat_ray(&self.physics, destination, enemy), counters)
                } else {
                    self.combat_protected(enemy, destination, counters)
                };
                if valid {
                    return Some(Maneuver {
                        destination,
                        deadline,
                        threat,
                        support,
                        node,
                    });
                }
            }
        }
        None
    }

    fn combat_protected(&self, threat: Vec3, position: Vec3, counters: &mut TickCounters) -> bool {
        let eye = threat + Vec3::new(0.0, COMBAT_EYE_HEIGHT, 0.0);
        [0.0, COMBAT_EYE_HEIGHT].into_iter().all(|height| {
            !record_los(
                los_ray_blocked(&self.physics, eye, position + Vec3::new(0.0, height, 0.0)),
                counters,
            )
        })
    }

    fn combat_clear_leg(&self, from: Vec3, to: Vec3, counters: &mut TickCounters) -> bool {
        !self.closed_doors.values().any(|door| {
            door.intersects(
                [from.x, from.y - self.nav_y_offset, from.z],
                [to.x, to.y - self.nav_y_offset, to.z],
                self.nav_y_offset,
            )
        }) && record_los(los_ray_blocked(&self.physics, from, to), counters)
            && record_los(combat_ray(&self.physics, from, to), counters)
    }
}

fn horizontal_distance(a: Vec3, b: Vec3) -> f32 {
    (a.x - b.x).hypot(a.z - b.z)
}

pub(super) fn encode(w: &mut Writer, combat: &AgentCombat) {
    w.u64(combat.suppressed_until);
    w.u64(combat.supporting_until);
    w.u32(combat.pressure_source.unwrap_or(u32::MAX));
    w.bool(combat.maneuver.is_some());
    if let Some(m) = combat.maneuver {
        w.u32(m.node);
        w.f32(m.destination.x);
        w.f32(m.destination.y);
        w.f32(m.destination.z);
        w.u64(m.deadline);
        w.u32(m.threat);
        w.u32(m.support.unwrap_or(u32::MAX));
    }
}

pub(super) fn decode(
    r: &mut Reader<'_>,
    n: usize,
    tick: u64,
    hold: u64,
    graph: Option<&NavGraph>,
    nav_y_offset: f32,
) -> Result<(Option<Maneuver>, u64, u64, Option<u32>), String> {
    let bad = || "invalid combat maneuver snapshot".to_owned();
    let err = |e: SnapshotError| e.to_string();
    let suppressed = r.u64().map_err(err)?;
    let supporting = r.u64().map_err(err)?;
    let source = r.u32().map_err(err)?;
    let source = (source != u32::MAX).then_some(source);
    if suppressed > tick.saturating_add(hold)
        || supporting > tick.saturating_add(hold)
        || source.is_some_and(|id| id as usize >= n)
    {
        return Err(bad());
    }
    let maneuver = if r.bool().map_err(err)? {
        let node = r.u32().map_err(err)?;
        let destination = Vec3::new(
            r.f32().map_err(err)?,
            r.f32().map_err(err)?,
            r.f32().map_err(err)?,
        );
        let deadline = r.u64().map_err(err)?;
        let threat = r.u32().map_err(err)?;
        let support = r.u32().map_err(err)?;
        let support = (support != u32::MAX).then_some(support);
        let graph = graph.ok_or_else(bad)?;
        if node as usize >= graph.node_count()
            || !destination.length().is_finite()
            || deadline > tick.saturating_add(hold.saturating_mul(3))
            || threat as usize >= n
            || support.is_some_and(|id| id as usize >= n || id == threat)
        {
            return Err(bad());
        }
        let [x, y, z] = graph.node_position(node);
        if destination != Vec3::new(x, y + nav_y_offset, z) {
            return Err(bad());
        }
        Some(Maneuver {
            destination,
            deadline,
            threat,
            support,
            node,
        })
    } else {
        None
    };
    Ok((maneuver, suppressed, supporting, source))
}
