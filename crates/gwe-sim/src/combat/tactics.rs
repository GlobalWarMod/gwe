use std::collections::{BTreeMap, BTreeSet};

use super::*;

const ARRIVAL_RADIUS: f32 = 0.30;
const COORDINATED_TURN_RADIUS: f32 = 0.08;
const MANEUVER_REACH: f32 = 18.0;
const MAX_TURNS: usize = 6;
const MANEUVER_DEADLINE_FACTOR: u64 = 6;
const SUPPRESSION_RADIUS: f32 = 1.0;
const MAX_MANEUVER_ATTEMPTS: usize = 8;
const MAX_MANEUVER_RESERVATIONS: usize = 16;
// Body clearance used by the guarded NPC walk. Leave room for the stair nose.
const FLANK_BODY_HALF_HEIGHT: f32 = 0.46;
const FLANK_CLEARANCE_MAX_SPACING: f32 = WALK_SPEED * (1.0 / 60.0);

#[derive(Clone, Copy, Debug)]
pub(super) struct Maneuver {
    pub(super) destination: Vec3,
    pub(super) deadline: u64,
    pub(super) threat: u32,
    pub(super) support: Option<u32>,
    pub(super) node: NodeId,
    pub(super) turns: [Vec3; MAX_TURNS],
    pub(super) turns_left: u8,
    pub(super) pair: Option<zone::Pair>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum FlankEnd {
    ActorUnavailable,
    TargetUnavailable,
    FloorChanged,
    MoverUnavailable,
    GunnerUnavailable,
    FireExpired,
    PairInvalid,
    LineBlocked,
    ReservationConflict,
    Deadline,
    RouteBlocked,
    Stuck,
    TargetLost,
    TargetChanged,
    Panic,
    Death,
    ParticipantRemoved,
}

impl Maneuver {
    fn reached(self, own: Vec3) -> bool {
        let position = self.next_position();
        horizontal_distance(own, position) <= self.arrival_radius()
            && (own.y - position.y).abs() <= NAV_ARRIVAL_HEIGHT
    }

    pub(super) fn arrival_radius(self) -> f32 {
        // The next leg was validated from the turn itself. Keep coordinated
        // movers close to that point before steering onto the next leg.
        if self.pair.is_some() && self.turns_left != 0 {
            COORDINATED_TURN_RADIUS
        } else {
            ARRIVAL_RADIUS
        }
    }

    fn advance_turns(&mut self, own: Vec3) {
        while self.turns_left != 0 && self.reached(own) {
            self.turns_left -= 1;
        }
    }

    pub(super) fn next_position(self) -> Vec3 {
        if self.turns_left == 0 {
            self.destination
        } else {
            self.turns[self.turns_left as usize - 1]
        }
    }
}

// Support can change during shot confirmation. Take the snapshot after
// the last shot and before invalidating any existing reservations. Each
// chunk retains increasing slot order, independent of pool width.
pub(super) fn index_reservations(
    agents: &[AgentSim],
    tick: u64,
    chunks: &mut Vec<Vec<usize>>,
    reactions: &mut Vec<Vec<Reaction>>,
    prepare: impl Fn(usize, u32) -> Option<Reaction> + Sync,
) {
    let _zone = gwe_profiler::zone!("combat/tactics/index");
    chunks.resize_with(agents.len().div_ceil(CROWD_CHUNK), Vec::new);
    reactions.resize_with(chunks.len(), Vec::new);
    let fill = |(block, (slots, plans)): (usize, (&mut Vec<usize>, &mut Vec<Reaction>))| {
        plans.clear();
        let start = block * CROWD_CHUNK;
        slots.clear();
        for (i, agent) in agents[start..(start + CROWD_CHUNK).min(agents.len())].iter().enumerate() {
            let state = &agent.combat;
            if let Some(plan) = state.target.and_then(|t| prepare(start + i, t)) {
                plans.push(plan);
            }
            if state.maneuver.is_some()
                || (tick < state.supporting_until && agent.squad.is_some() && state.target.is_some())
            {
                slots.push(start + i);
            }
        }
    };
    if crowd_parallel(agents.len()) {
        chunks.par_iter_mut().zip(reactions).enumerate().for_each(|part| {
            let _zone = gwe_profiler::tracy_zone!(rayon, "worker/combat/tactics_index");
            fill(part);
        });
    } else {
        chunks.iter_mut().zip(reactions).enumerate().for_each(fill);
    }
}

impl WorldSim {
    pub(super) fn combat_apply_position_fire(&mut self, shooter: usize, target: usize, tick: u64) {
        self.combat_mark_covering_fire(shooter, tick);
        self.combat_suppress(target, shooter, tick);
    }

    pub(super) fn combat_mark_covering_fire(&mut self, shooter: usize, tick: u64) {
        let hold = self.combat.timing.cover_ticks;
        let ttl = self.zone_combat().map_or(hold, |p| hold.min(p.contact_ticks));
        self.agents[shooter].combat.supporting_until = tick.saturating_add(ttl);
    }

    fn combat_suppress(&mut self, target: usize, shooter: usize, tick: u64) {
        let hold = self.combat.timing.cover_ticks;
        let defender = &mut self.agents[target].combat;
        defender.suppressed_until = tick.saturating_add((hold / 3).max(1));
        defender.pressure_source = Some(shooter as u32);
    }

    pub(in crate::sim) fn combat_near_miss(
        &mut self,
        shooter: usize,
        from: Vec3,
        to: Vec3,
        excluded: Option<usize>,
        tick: u64,
        counters: &mut TickCounters,
    ) {
        if !self.combat.enabled || self.agents.get(shooter).is_none_or(|a| a.removed) {
            return;
        }
        let delta = to - from;
        let length_sq = delta.length_squared();
        if !length_sq.is_finite() || length_sq < 1e-6 {
            return;
        }
        let radius = Vec3::splat(SUPPRESSION_RADIUS);
        let mut nearest = [(f32::INFINITY, usize::MAX); 4];
        let eye = Vec3::Y * COMBAT_EYE_HEIGHT;
        let positions = &self.combat.pos;
        let live = &self.combat.scan_alive;
        let agents = &self.agents;
        self.combat.search.visit_box(
            positions,
            live,
            from.min(to) - radius,
            from.max(to) + radius,
            |i| {
                if Some(i) == excluded
                    || !agents[i].combat.alive
                    || agents[i].removed
                    || !Self::agents_hostile(agents, i, shooter)
                {
                    return;
                }
                let target = positions[i] + eye;
                let along = (target - from).dot(delta) / length_sq;
                if !(0.0..=1.0).contains(&along) {
                    return;
                }
                let offset = target - (from + delta * along);
                let dist = offset.dot(offset);
                if dist <= SUPPRESSION_RADIUS * SUPPRESSION_RADIUS && (dist, i) < nearest[3] {
                    nearest[3] = (dist, i);
                    nearest.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                }
            },
        );
        for (_, i) in nearest.into_iter().take_while(|&(_, i)| i != usize::MAX) {
            let target = self.combat.pos[i] + eye;
            let along = (target - from).dot(delta) / length_sq;
            if record_los(
                los_ray_blocked(&self.physics, from + delta * along, target),
                counters,
            ) {
                self.combat_suppress(i, shooter, tick);
            }
        }
    }

    pub(in crate::sim) fn combat_tactics(&mut self, tick: u64, counters: &mut TickCounters) {
        self.combat_reactions(tick);
        if self.nav.is_none() || self.agents.is_empty() {
            return;
        }

        let _zone = gwe_profiler::zone!("combat/tactics");
        let active = std::mem::take(&mut self.combat.tactical_slots);
        // A position is reserved by one agent. Validate old reservations before
        // allocating new ones, in stable slot order.
        let mut reserved = BTreeSet::new();
        let mut flanks = BTreeSet::new();
        let mut paired = BTreeSet::new();
        let mut blocked_support = BTreeSet::new();
        let mut replan = BTreeSet::new();
        let zone_policy = self.zone_combat();
        let legacy_support = zone_policy.is_none().then(|| self.tactical_support(&active, tick, None));

        for &i in active.iter().flatten() {
            let Some(mut maneuver) = self.agents[i].combat.maneuver else {
                continue;
            };
            let state = &self.agents[i].combat;
            let threat = maneuver.threat as usize;
            let own = self.combat_ecs_pos(i);
            let held_until = state.cover_until_tick;
            let holding = held_until != 0;
            let group = self.agents[i].squad.map(|squad| (squad, maneuver.threat));
            let paired_flank = maneuver.pair.is_some();
            let old_turns = maneuver.turns_left;
            // Movement for the previous tick has already run. Credit the
            // arrival after consuming reached turns, including at the deadline.
            if paired_flank {
                maneuver.advance_turns(own);
            }
            let arrived = maneuver.turns_left == 0 && maneuver.reached(own);
            let mut end = self.combat_maneuver_invalid(i, maneuver, tick);
            if end.is_none() && maneuver.pair.is_some_and(|pair| {
                !zone_policy.is_some_and(|policy| self.zone_pair_valid(i, maneuver, pair, policy))
                    || paired.contains(&i)
                    || paired.contains(&(maneuver.support.unwrap() as usize))
            }) {
                end = Some(FlankEnd::PairInvalid);
            }
            if end.is_none() && maneuver.support.is_some_and(|support| {
                !record_los(
                    combat_ray(
                        &self.physics,
                        self.combat_ecs_pos(support as usize),
                        self.combat_ecs_pos(threat),
                    ),
                    counters,
                )
            }) {
                end = Some(FlankEnd::LineBlocked);
                if paired_flank {
                    blocked_support.insert(maneuver.support.unwrap() as usize);
                }
            }
            if end.is_none() && (reserved.contains(&maneuver.node)
                || (maneuver.support.is_some() && group.is_some_and(|key| flanks.contains(&key))))
            {
                end = Some(FlankEnd::ReservationConflict);
            }
            if end.is_none()
                && ((!holding && tick >= maneuver.deadline
                    && !(paired_flank && arrived && tick == maneuver.deadline))
                    || (holding && (!arrived || tick >= held_until)))
            {
                end = Some(FlankEnd::Deadline);
            }

            if let Some(reason) = end {
                self.combat_cancel_maneuver(i, reason);
                if let Some(pair) = maneuver.pair {
                    replan.insert(pair.squad);
                    if let Some(policy) = zone_policy.filter(|_| reason == FlankEnd::Deadline) {
                        self.agents[i].combat.zone_retry =
                            Some((maneuver.node, tick.saturating_add(policy.retry_ticks)));
                    }
                }
                continue;
            }
            if arrived {
                if maneuver.support.is_some() {
                    #[cfg(test)]
                    if let Some(metrics) = &mut self.combat.tactics_metrics {
                        metrics.completed += 1;
                        metrics.flank_arrivals += 1;
                    }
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
                    #[cfg(test)]
                    if let Some(metrics) = &mut self.combat.tactics_metrics {
                        metrics.completed += 1;
                    }
                }
            } else {
                if !paired_flank {
                    maneuver.advance_turns(own);
                }
                let can_advance = self.combat_clear_leg(own, maneuver.next_position(), counters);
                let distance = horizontal_distance(own, maneuver.next_position());
                let mut stuck = false;
                if let (Some(pair), Some(policy)) = (&mut maneuver.pair, zone_policy) {
                    if old_turns != maneuver.turns_left || distance + ARRIVAL_RADIUS <= pair.distance {
                        pair.distance = distance;
                        pair.progress_tick = tick;
                    }
                    stuck = tick >= pair.progress_tick.saturating_add(policy.stuck_ticks);
                    if !can_advance || stuck {
                        self.agents[i].combat.zone_retry =
                            Some((maneuver.node, tick.saturating_add(policy.retry_ticks)));
                        replan.insert(pair.squad);
                    }
                }
                if !can_advance || stuck {
                    let reason = if can_advance { FlankEnd::Stuck } else { FlankEnd::RouteBlocked };
                    self.combat_cancel_maneuver(i, reason);
                    continue;
                }
                self.agents[i].combat.maneuver = Some(maneuver);
            }
            reserved.insert(maneuver.node);
            if let Some(key) = group.filter(|_| maneuver.support.is_some()) {
                flanks.insert(key);
                if zone_policy.is_some() {
                    paired.extend([i, maneuver.support.unwrap() as usize]);
                }
            }
        }

        let support = legacy_support.unwrap_or_else(|| {
            let unavailable = paired.union(&blocked_support).copied().collect();
            self.tactical_support(&active, tick, Some(&unavailable))
        });
        self.combat.tactical_slots = active;
        let _assign = gwe_profiler::zone!("combat/tactics/assign");
        let n = self.agents.len();
        let stride = COMBAT_SENSE_STRIDE;
        let offset = ((tick as usize / stride).wrapping_mul(41)) % n;
        let mut attempts = self.zone_coordinate(
            tick, &support, &mut reserved, &mut flanks, &paired, &replan, counters,
        );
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
                // In combat mode the coordinator owns squad flanks. Personal
                // escape and suppression still use the normal scheduler.
                if self.zone_combat().is_some() { continue; }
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
            let deadline = tick.saturating_add(
                self.combat
                    .timing
                    .cover_ticks
                    .saturating_mul(MANEUVER_DEADLINE_FACTOR),
            );
            let Some(maneuver) =
                self.combat_pick_maneuver(i, threat, covering_fire, deadline, &reserved, counters)
            else {
                continue;
            };
            self.agents[i].combat.cover_until_tick = 0;
            self.agents[i].combat.maneuver = Some(maneuver);
            #[cfg(test)]
            if let Some(metrics) = &mut self.combat.tactics_metrics {
                metrics.assigned += 1;
            }
            #[cfg(test)]
            if covering_fire.is_some() {
                if let Some(metrics) = &mut self.combat.tactics_metrics {
                    metrics.flank_assignments += 1;
                }
            }
            reserved.insert(maneuver.node);
            if let Some(key) = group.filter(|_| covering_fire.is_some()) {
                flanks.insert(key);
            }
        }
    }

    // Compare only eligible shooters. Keep the freshest shot first so a new
    // contact still wakes the squad. Never transfer command to a recycled slot.
    pub(super) fn prefer_support(&self, squad: u32, slot: usize, current: usize) -> bool {
        let a = &self.agents[slot];
        let b = &self.agents[current];
        if a.combat.supporting_until != b.combat.supporting_until {
            return a.combat.supporting_until > b.combat.supporting_until;
        }
        let leader = self.alife_squad_last_leader.get(squad as usize).copied();
        let priority = |i: usize| {
            let member = &self.agents[i];
            let key = (member.id, member.generation);
            (
                leader == Some(key),
                self.npc_rank(i).unwrap_or_default(),
                std::cmp::Reverse(key),
            )
        };
        priority(slot) > priority(current)
    }

    fn tactical_support(
        &self,
        active: &[Vec<usize>],
        tick: u64,
        paired: Option<&BTreeSet<usize>>,
    ) -> BTreeMap<(u32, u32), u32> {
        let mut support = BTreeMap::new();
        for &i in active.iter().flatten() {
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
                && paired.is_none_or(|slots| !slots.contains(&i) && self.zone_member_available(i))
            {
                if let (Some(squad), Some(threat)) = (agent.squad, state.target) {
                    if paired.is_some() {
                        let threat_slot = threat as usize;
                        let range = self.zone_combat().map_or(
                            self.combat.weapons[i].range,
                            |p| self.zone_fire_range(i, p),
                        );
                        if !self.combat_hostile(i, threat_slot)
                            || (self.combat_ecs_pos(i) - self.combat_ecs_pos(threat_slot)).length_squared()
                                > range.powi(2)
                        {
                            continue;
                        }
                    }
                    let gunner = support.entry((squad, threat)).or_insert(i as u32);
                    // A shot from another squad member must wake the
                    // coordinator even if an older contact is still valid.
                    if paired.is_some()
                        && *gunner != i as u32
                        && self.prefer_support(squad, i, *gunner as usize)
                    {
                        *gunner = i as u32;
                    }
                }
            }
        }
        support
    }

    fn combat_maneuver_invalid(&self, i: usize, maneuver: Maneuver, tick: u64) -> Option<FlankEnd> {
        let agent = &self.agents[i];
        let state = &agent.combat;
        let threat = maneuver.threat as usize;
        if !state.alive || agent.removed || self.combat_is_panicking(i) {
            return Some(FlankEnd::ActorUnavailable);
        }
        if self.agents[threat].removed
            || !self.agents[threat].combat.alive
            || !self.combat_hostile(i, threat)
        {
            return Some(FlankEnd::TargetUnavailable);
        }
        if (self.combat_ecs_pos(i).y - self.combat_ecs_pos(threat).y).abs() > NAV_ARRIVAL_HEIGHT {
            return Some(FlankEnd::FloorChanged);
        }
        let Some(support) = maneuver.support else {
            let source = if state.retreating { state.last_attacker } else { state.pressure_source };
            return (source != Some(maneuver.threat)).then_some(FlankEnd::TargetChanged);
        };
        let supporter = &self.agents[support as usize];
        let gunner = &supporter.combat;
        if state.target != Some(maneuver.threat)
            || state.retreating
            || tick < state.suppressed_until
            || self.combat_is_healing(i)
        {
            return Some(FlankEnd::MoverUnavailable);
        }
        if agent.squad.is_none()
            || agent.squad != supporter.squad
            || !gunner.alive
            || supporter.removed
            || gunner.target != state.target
            || gunner.ammo == 0
            || self.combat_is_panicking(support as usize)
            || self.combat_is_healing(support as usize)
            || gunner.maneuver.is_some()
            || tick < gunner.suppressed_until
        {
            return Some(FlankEnd::GunnerUnavailable);
        }
        (tick >= gunner.supporting_until).then_some(FlankEnd::FireExpired)
    }

    pub(super) fn combat_cancel_maneuver(&mut self, i: usize, reason: FlankEnd) {
        #[cfg(test)]
        if self.agents[i].combat.maneuver.is_some_and(|m| m.support.is_some()) {
            if let Some(metrics) = &mut self.combat.tactics_metrics {
                *metrics.flank_cancellations.entry(reason).or_default() += 1;
            }
        }
        let _ = reason;
        self.combat_clear_maneuver(i);
    }

    fn combat_clear_maneuver(&mut self, i: usize) {
        self.agents[i].combat.clear_maneuver();
    }

    fn combat_pick_maneuver(
        &mut self,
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
        let policy = self.zone_combat();
        let coordinated_flank = policy.is_some() && support.is_some();
        let weapon_range = self.combat.weapons[i].range;
        let flank_range = match (policy, self.zone_equipped_weapon(i)) {
            (Some(p), Some(weapon)) => p.equipped_fire_range(weapon, weapon_range),
            _ => weapon_range,
        };
        let distances = policy.map_or([2.0, 4.0, 8.0, 12.0], |p| {
            let step = if support.is_some() { p.flank_step } else { p.cover_radius * 0.5 };
            if support.is_some() {
                // Check the shortest useful opening first. A full grid step
                // can take longer than the covering burst in dense combat.
                [step.min(1.65), step.min(3.0), step, step * 2.]
            } else {
                [step.min(2.), step, step * 1.5, step * 2.]
            }
        });
        // Open the angle away from the gunner first. A route back towards
        // their firing lane is only a fallback when the outer side is blocked.
        let sides = if let (Some(_), Some(gunner)) = (policy, support) {
            if (own - self.combat_ecs_pos(gunner as usize)).dot(lateral) < 0. {
                [-1., 1.]
            } else {
                [1., -1.]
            }
        } else {
            [1., -1.]
        };
        // Different sample points can snap to the same node. Position, route
        // and ray checks use only that node and this immutable attempt.
        // A purely lateral search can miss the end of a wall or a crest.
        // Try diagonals toward the target first, then away from it to
        // find a route around the near side of the obstruction.
        let mut visited = [None; 16];
        let mut visited_count = 0;
        let diagonals = policy.filter(|_| support.is_some()).into_iter().flat_map(|p| {
            let short = p.flank_step.min(2.5);
            [(short, 1.), (p.flank_step, 1.), (short, -1.), (p.flank_step, -1.)]
        });
        let straight = distances.into_iter().map(|d| (d, 0.));
        let toward = horizontal.normalize_or_zero();
        let max_depth = horizontal.length() * 0.25;
        for (distance, depth_sign) in straight.chain(diagonals) {
            if policy.is_some_and(|p| support.is_none() && distance > p.cover_radius) { continue; }
            for side in sides {
                let mut point = own + lateral * (side * distance);
                if depth_sign != 0. {
                    point += toward * (depth_sign * distance.min(max_depth));
                }
                let Some(node) =
                    graph.nearest_node_filtered([point.x, floor, point.z], 0.75, &filter)
                else {
                    continue;
                };
                if visited[..visited_count].contains(&Some(node)) {
                    continue;
                }
                visited[visited_count] = Some(node);
                visited_count += 1;
                // Reject impossible firing angles before grid scans and A*.
                let [x, y, z] = graph.node_position(node);
                let destination = Vec3::new(x, y + self.nav_y_offset, z);
                if let Some(support) = support {
                    let gunner = self.combat_ecs_pos(support as usize);
                    let movement = destination - own;
                    let bearing = gunner - enemy;
                    let final_bearing = destination - enemy;
                    let lateral_change =
                        (bearing.x * final_bearing.z - bearing.z * final_bearing.x).abs();
                    let cross_start = bearing.x * (own.z - enemy.z) - bearing.z * (own.x - enemy.x);
                    let cross_end = bearing.x * final_bearing.z - bearing.z * final_bearing.x;
                    if !(movement.length() <= MANEUVER_REACH
                        && cross_start * cross_end >= 0.0
                        && lateral_change >= horizontal_distance(gunner, enemy) * 1.5
                        && horizontal_distance(destination, enemy) <= flank_range) {
                        continue;
                    }
                }
                if reserved.contains(&node)
                    || graph.can_reach_with_options(start, node, &self.nav_options) == Some(false)
                {
                    continue;
                }
                if let Some(policy) = policy {
                    if (y - floor).abs() > policy.floor || reserved.iter().any(|&other| {
                        let [a, b, c] = graph.node_position(other);
                        (b-y).abs() <= policy.floor && (x-a).powi(2) + (z-c).powi(2) < policy.spacing.powi(2)
                    }) { continue; }
                    // The tactical spacing applies to reserved positions. A passing
                    // agent only blocks the space needed by the two capsules.
                    let clearance = crate::spawn_layout::SPAWN_MIN_SEPARATION;
                    let center = Vec3::new(x, y + self.nav_y_offset, z);
                    let extent = Vec3::new(clearance, policy.floor, clearance);
                    let positions = &self.combat.pos;
                    let mut occupied = false;
                    self.combat.search.visit_box_until(positions, &self.combat.scan_alive,
                        center - extent, center + extent, |other| {
                            if other != i && !self.agents[other].removed && self.agents[other].combat.alive {
                                let d = positions[other] - center;
                                occupied = d.y.abs() <= policy.floor
                                    && d.x * d.x + d.z * d.z < clearance * clearance;
                            }
                            occupied
                        });
                    if occupied { continue; }
                }
                let limits = PathLimits::default().max_expansions(128).max_path_nodes(64);
                let PathResult::Found(path) =
                    graph.find_path_with_options(start, node, limits, &self.nav_options)
                else {
                    continue;
                };
                if path.cost > MANEUVER_REACH
                    || path
                        .nodes
                        .iter()
                        .any(|&step| !graph.node_matches(step, &filter))
                {
                    continue;
                }
                let valid = if support.is_some() {
                    record_los(combat_ray(&self.physics, destination, enemy), counters)
                } else {
                    self.combat_protected(enemy, destination, counters)
                };
                if valid {
                    let mut turns = [Vec3::ZERO; MAX_TURNS];
                    let mut turns_left = 0;
                    let mut from = own;
                    let mut remaining = path.nodes.as_slice();
                    while !remaining.is_empty() {
                        let next = remaining
                            .iter()
                            .enumerate()
                            .rev()
                            .find_map(|(index, &step)| {
                                let [x, y, z] = graph.node_position(step);
                                let point = Vec3::new(x, y + self.nav_y_offset, z);
                                let middle = (from + point) * 0.5;
                                (point.distance(from) <= 4.0
                                    && graph.node_matches(step, &filter)
                                    && graph
                                        .nearest_node_filtered(
                                            [middle.x, middle.y - self.nav_y_offset, middle.z],
                                            0.75,
                                            &filter,
                                        )
                                        .is_some()
                                    && self.combat_clear_leg(from, point, counters)
                                    && (!coordinated_flank
                                        || self.flank_leg_has_room(from, point, counters)))
                                .then_some((index, point))
                            });
                        let Some((index, point)) = next else { break };
                        remaining = &remaining[index + 1..];
                        if remaining.is_empty() {
                            break;
                        }
                        if turns_left == MAX_TURNS {
                            break;
                        }
                        turns[turns_left] = point;
                        turns_left += 1;
                        from = point;
                    }
                    if !remaining.is_empty() {
                        continue;
                    }
                    // Store remaining turns in reverse so a single count
                    // is sufficient to move to the next leg and save it.
                    turns[..turns_left].reverse();
                    return Some(Maneuver {
                        destination,
                        deadline,
                        threat,
                        support,
                        node,
                        turns,
                        turns_left: turns_left as u8,
                        pair: None,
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

    // A held shot may translate the shooter sideways along a verified leg.
    // Re-evaluate the firing lane on every attempt.
    pub(super) fn try_lane_step(&mut self, slot: usize, target: usize, tick: u64, preferred: i8, counters: &mut TickCounters) {
        if self.zone_combat().is_none() {
            return;
        }
        // A blocked firing lane invalidates this gunner's support even when
        // no sidestep is possible. Only another confirmed shot can renew it.
        self.agents[slot].combat.supporting_until = 0;
        let Some(graph) = self.nav.as_ref() else { return };
        let agent = &self.agents[slot];
        if agent.order.active || agent.combat.retreating || agent.combat.maneuver.is_some()
            || tick < agent.combat.suppressed_until || self.combat_is_panicking(slot)
            || self.combat_is_healing(slot) {
            return;
        }
        let from = self.combat_ecs_pos(slot);
        let line = self.combat_ecs_pos(target) - from;
        let Some(toward) = Vec3::new(line.x, 0., line.z).try_normalize() else { return };
        let lateral = Vec3::new(-toward.z, 0., toward.x);
        let previous = agent.combat.lane_step.filter(|step| {
            step.target == target && (step.from - from).length_squared() < 0.02 * 0.02
                && step.toward.dot(toward) > 0.999
        });
        if previous.is_some_and(|step| {
            step.side == 0 && tick.saturating_sub(step.tick) < u64::from((self.hz / 10).max(1))
        }) {
            return;
        }
        let mut step = LaneStep { tick, target, from, toward, side: 0, speed: 0. };
        let floor = from.y - self.nav_y_offset;
        let filter = NodeFilter::floor(floor, NAV_ARRIVAL_HEIGHT.min(0.35));
        if let Some(start) = graph.nearest_node_filtered([from.x, floor, from.z], 1., &filter) {
            let mut sign = if preferred != 0 { preferred } else if slot & 1 == 0 { 1 } else { -1 };
            if let Some(last) = previous.filter(|last| last.side != 0 && last.tick + 1 == tick) {
                // Our last steering request made no progress, for instance
                // because a neighboring capsule occupied the leg.
                sign = -last.side;
            }
            'probe: for side in [sign, -sign] {
                for distance in [0.8, 0.4] {
                    let to = from + lateral * (side as f32 * distance);
                    let Some(node) = graph.nearest_node_filtered([to.x, floor, to.z], 0.65, &filter) else { continue };
                    if graph.can_reach_with_options(start, node, &self.nav_options) == Some(true)
                        && self.combat_clear_leg(from, to, counters)
                    {
                        step.side = side;
                        step.speed = WALK_SPEED.min(distance / self.dt);
                        break 'probe;
                    }
                }
            }
        }
        self.agents[slot].combat.lane_step = Some(step);
    }

    fn combat_clear_leg(&self, from: Vec3, to: Vec3, counters: &mut TickCounters) -> bool {
        self.tactical_door_passage_clear(from, to)
            && record_los(los_ray_blocked(&self.physics, from, to), counters)
            && record_los(combat_ray(&self.physics, from, to), counters)
    }

    fn flank_leg_has_room(&self, from: Vec3, to: Vec3, counters: &mut TickCounters) -> bool {
        // Check the route and landing pose at capsule scale. Centerline
        // rays miss grazing walls, including those just beyond a nav node.
        let controller = npc_controller(from);
        let radius = controller.radius;
        let min_normal = controller.max_slope_climb_angle.cos();
        // A low crest can leave a narrow strip where the ground snap puts
        // the body into its trailing face. Sample at 60 Hz walk-step spacing
        // to catch narrow blocked strips and bound the work at higher rates.
        let sample_spacing = FLANK_CLEARANCE_MAX_SPACING.min(radius * 0.5);
        let samples = (horizontal_distance(from, to) / sample_spacing).ceil().max(1.0) as u32;
        // Cover the controller's lateral gap.
        // Keep the existing vertical allowance for low steps.
        let margin = controller.offset;
        let mut previous_y = from.y;
        (1..=samples).all(|step| {
            let point = from + (to - from) * (step as f32 / samples as f32);
            let origin = Vec3::new(point.x, previous_y, point.z);
            let ground = self.physics.cast_ray_world(origin, -Vec3::Y, CAPSULE_CENTER + MAX_DROP);
            counters.raycasts += 1;
            counters.ray_hits += u64::from(ground.hit);
            if !ground.hit || ground.normal.y < min_normal {
                return false;
            }
            // Use the resting capsule height of the NPC ground solver, which
            // is higher on slopes than the flat nominal capsule height.
            let y = ground.point.y + controller.half_height
                + (radius + controller.offset) / ground.normal.y;
            if !(-controller.snap_to_ground..=controller.max_step_height)
                .contains(&(y - previous_y))
            {
                return false;
            }
            previous_y = y;
            let center = Vec3::new(point.x, y, point.z);
            !self.physics.capsule_blocked(
                center,
                FLANK_BODY_HALF_HEIGHT - margin,
                radius + margin,
            )
        })
    }
}

fn horizontal_distance(a: Vec3, b: Vec3) -> f32 {
    (a.x - b.x).hypot(a.z - b.z)
}

pub(super) fn encode(w: &mut Writer, combat: &AgentCombat, version: u32, level_archive: bool) {
    w.u64(combat.suppressed_until);
    w.u64(if level_archive { 0 } else { combat.supporting_until });
    w.u32(combat.pressure_source.unwrap_or(u32::MAX));
    let maneuver = combat.maneuver.filter(|_| !level_archive);
    w.bool(maneuver.is_some());
    if let Some(m) = maneuver {
        w.u32(m.node);
        w.f32(m.destination.x);
        w.f32(m.destination.y);
        w.f32(m.destination.z);
        w.u64(m.deadline);
        w.u32(m.threat);
        w.u32(m.support.unwrap_or(u32::MAX));
        w.u8(m.turns_left);
        for point in &m.turns[..m.turns_left as usize] {
            w.f32(point.x);
            w.f32(point.y);
            w.f32(point.z);
        }
        if version >= 9 {
            w.bool(m.pair.is_some());
            if let Some(pair) = m.pair {
                w.u32(pair.squad);
                w.u32(pair.support_generation);
                w.u32(pair.threat_generation);
                w.u64(pair.progress_tick);
                w.f32(pair.distance);
            }
        }
    }
}

pub(super) fn decode(
    r: &mut Reader<'_>,
    n: usize,
    tick: u64,
    hold: u64,
    graph: Option<&NavGraph>,
    nav_y_offset: f32,
    version: u32,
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
            || deadline > tick.saturating_add(hold.saturating_mul(MANEUVER_DEADLINE_FACTOR))
            || threat as usize >= n
            || support.is_some_and(|id| id as usize >= n || id == threat)
        {
            return Err(bad());
        }
        let [x, y, z] = graph.node_position(node);
        if destination != Vec3::new(x, y + nav_y_offset, z) {
            return Err(bad());
        }
        let mut turns = [Vec3::ZERO; MAX_TURNS];
        let turns_left = if version >= 5 {
            r.u8().map_err(err)?
        } else {
            0
        };
        if turns_left as usize > MAX_TURNS {
            return Err(bad());
        }
        for point in &mut turns[..turns_left as usize] {
            *point = Vec3::new(
                r.f32().map_err(err)?,
                r.f32().map_err(err)?,
                r.f32().map_err(err)?,
            );
            if !point.is_finite() || point.distance(destination) > MANEUVER_REACH {
                return Err(bad());
            }
        }
        let pair = if version >= 9 && r.bool().map_err(err)? {
            let pair = zone::Pair {
                squad: r.u32().map_err(err)?,
                support_generation: r.u32().map_err(err)?,
                threat_generation: r.u32().map_err(err)?,
                progress_tick: r.u64().map_err(err)?,
                distance: r.f32().map_err(err)?,
            };
            if support.is_none() || pair.progress_tick > tick
                || !pair.distance.is_finite() || !(0.0..=MANEUVER_REACH).contains(&pair.distance)
            {
                return Err(bad());
            }
            Some(pair)
        } else {
            None
        };
        Some(Maneuver {
            destination,
            deadline,
            threat,
            support,
            node,
            turns,
            turns_left,
            pair,
        })
    } else {
        None
    };
    Ok((maneuver, suppressed, supporting, source))
}


#[path = "tactics/zone.rs"]
mod zone;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Factory assets"]
    fn flank_rejects_ground_snap_into_low_crest() {
        let sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: 1,
            hz: 60,
            ..Default::default()
        })
        .unwrap();
        let from = Vec3::new(-49.581245, 1.042181, 175.00122);
        let to = Vec3::new(-49.000015, 1.0357257, 175.0);
        let mut counters = TickCounters::default();

        // The centre remains in sight, but the support drops right behind the
        // crest while the rear of the capsule still overlaps it.
        assert!(sim.combat_clear_leg(from, to, &mut counters));
        assert!(!sim.flank_leg_has_room(from, to, &mut counters));
    }
}
