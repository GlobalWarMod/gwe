use super::*;
use crate::attitude;
use std::collections::BTreeMap;

/// Campaign companion command for an authoritative player ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EscortOrder {
    /// Keep close to the moving player.
    Follow(u32),
    /// Guard the site at which this command was issued.
    Watch(u32),
}

impl EscortOrder {
    fn player(self) -> u32 {
        match self {
            Self::Follow(player) | Self::Watch(player) => player,
        }
    }
}

#[derive(Clone, Copy)]
struct Assignment {
    generation: u32,
    order: EscortOrder,
    anchor: Vec3,
    next_route: u64,
    contact: Option<Contact>,
    holding: bool,
}

#[derive(Clone, Copy)]
struct Contact {
    slot: usize,
    generation: u32,
    expires: u64,
    injected_at: Option<u64>,
}

#[derive(Default)]
pub(super) struct Escort {
    assignments: BTreeMap<usize, Assignment>,
    players: BTreeMap<u32, Vec3>,
    held: Vec<usize>,
    counts: [u64; 3],
}

impl Escort {
    pub(super) fn orders_for(&self, player: u32) -> impl Iterator<Item = (usize, u32, EscortOrder)> + '_ {
        self.assignments.iter().filter_map(move |(&slot, assignment)| {
            (assignment.order.player() == player)
                .then_some((slot, assignment.generation, assignment.order))
        })
    }

    pub(super) fn has_order(&self, slot: usize) -> bool {
        self.assignments.contains_key(&slot)
    }
}

impl WorldSim {
    /// Follow the authenticated session on resume or release on final expiry.
    pub fn rebind_companions(&mut self, old: u32, new: Option<u32>) {
        let mut released = Vec::new();
        self.escort.assignments.retain(|&slot, assignment| {
            if assignment.order.player() != old {
                return true;
            }
            let Some(owner) = new else {
                released.push(slot);
                return false;
            };
            assignment.order = match assignment.order {
                EscortOrder::Follow(_) => EscortOrder::Follow(owner),
                EscortOrder::Watch(_) => EscortOrder::Watch(owner),
            };
            true
        });
        for slot in released {
            self.cancel_escort_route(slot);
        }
    }

    /// Dialogue action available to this owner. Zero means no action.
    pub fn companion_offer(&self, player: u32, slot: usize, generation: u32) -> u8 {
        if self.agent_identity(slot) != Some((slot as u32, generation))
            || !self.agent_alive(slot)
            || self.agent_is_dog(slot)
            || self.is_hostile_to_player(slot)
        {
            return 0;
        }
        match self
            .escort
            .assignments
            .get(&slot)
            .filter(|a| a.generation == generation)
        {
            None => 14,
            Some(a) if a.order.player() == player => 15,
            Some(_) => 0,
        }
    }

    /// The caller validates physical interaction range and visibility.
    pub fn set_companion(&mut self, player: u32, slot: usize, generation: u32, hire: bool) -> bool {
        self.companion_offer(player, slot, generation) == (if hire { 14 } else { 15 })
            && self.set_escort_order(slot, hire.then_some(EscortOrder::Follow(player)))
    }

    /// Publish or remove the current pose of a player in this world.
    pub fn set_escort_player(&mut self, player: u32, position: Option<[f32; 3]>) {
        if let Some(position) = position.filter(|p| p.iter().all(|v| v.is_finite())) {
            self.escort
                .players
                .insert(player, Vec3::from_array(position));
        } else {
            self.escort.players.remove(&player);
        }
    }

    /// The session can skip publishing player poses in worlds without escorts.
    pub fn has_escorts(&self) -> bool {
        !self.escort.assignments.is_empty()
    }

    /// Clear the previous fixed tick's authoritative poses.
    pub fn clear_escort_players(&mut self) {
        self.escort.players.clear();
    }

    /// Replace or release the order of the live actor in this slot.
    pub fn set_escort_order(&mut self, slot: usize, order: Option<EscortOrder>) -> bool {
        let Some(agent) = self
            .agents
            .get(slot)
            .filter(|a| !a.removed && a.combat.alive)
        else {
            return false;
        };
        let generation = agent.generation;
        if let Some(order) = order {
            if self.agent_is_dog(slot) {
                return false;
            }
            if self
                .escort
                .assignments
                .get(&slot)
                .is_some_and(|a| a.generation == generation && a.order == order)
            {
                return true;
            }
            let Some(position) = self.agent_position(slot) else {
                return false;
            };
            self.cancel_escort_route(slot);
            self.escort.assignments.insert(
                slot,
                Assignment {
                    generation,
                    order,
                    anchor: Vec3::new(position.x, position.y, position.z),
                    next_route: self.tick,
                    contact: None,
                    holding: false,
                },
            );
        } else {
            self.escort.assignments.remove(&slot);
            self.cancel_escort_route(slot);
        }
        true
    }

    /// Issued routes, transitions into a Watch hold and accepted threat reports.
    pub fn escort_counts(&self) -> [u64; 3] {
        self.escort.counts
    }

    pub(super) fn escort_owns_movement(&self, slot: usize) -> bool {
        self.escort
            .assignments
            .get(&slot)
            .is_some_and(|assignment| {
                self.agents[slot].generation == assignment.generation
                    && self.escort.players.contains_key(&assignment.order.player())
            })
    }

    fn cancel_escort_route(&mut self, slot: usize) {
        let agent = &mut self.agents[slot];
        if agent
            .pending_order
            .is_some_and(|order| order.source == OrderSource::Escort)
        {
            agent.pending_order = None;
        }
        if agent.order.source != OrderSource::Escort {
            return;
        }
        agent.order = OrderIntent {
            revision: agent.order.revision.wrapping_add(1),
            ..OrderIntent::inactive()
        };
        self.reset_route_facts(slot);
        if let Some(brain) = self.brains.brain_mut(slot) {
            brain.mark_dirty();
        }
    }

    pub(super) fn escort_phase(&mut self) {
        if !self.has_escorts() {
            self.escort.held.clear();
            return;
        }
        let mut assignments = std::mem::take(&mut self.escort.assignments);
        let mut held = std::mem::take(&mut self.escort.held);
        held.clear();
        assignments.retain(|&slot, assignment| {
            let agent = &self.agents[slot];
            if agent.removed || !agent.combat.alive || agent.generation != assignment.generation {
                return false;
            }
            let Some(&player) = self.escort.players.get(&assignment.order.player()) else {
                assignment.contact = None;
                assignment.holding = false;
                self.cancel_escort_route(slot);
                return true;
            };
            if self.critical_action(slot)
                || (agent.order.active && agent.order.source == OrderSource::Lua)
                || agent
                    .pending_order
                    .is_some_and(|o| o.source == OrderSource::Lua)
            {
                assignment.holding = false;
                return true;
            }
            let Some(p) = self.agent_position(slot) else {
                return true;
            };
            let current = Vec3::new(p.x, p.y, p.z);
            let (goal, distance) = match assignment.order {
                EscortOrder::Follow(_) => {
                    let delta = current - player;
                    let direction = Vec3::new(delta.x, 0.0, delta.z).normalize_or_zero();
                    (player + direction * 2.5, 3.5)
                }
                EscortOrder::Watch(_) => (assignment.anchor, 0.75),
            };
            let at_goal = match assignment.order {
                EscortOrder::Follow(_) => {
                    (current - player).length_squared() <= distance * distance
                }
                EscortOrder::Watch(_) => (current - goal).length_squared() <= distance * distance,
            };
            if at_goal {
                self.cancel_escort_route(slot);
                held.push(slot);
                if matches!(assignment.order, EscortOrder::Watch(_)) && !assignment.holding {
                    self.escort.counts[1] += 1;
                }
            }
            assignment.holding = at_goal;
            if !at_goal && self.tick >= assignment.next_route {
                assignment.next_route = self.tick.saturating_add(u64::from(self.hz).div_ceil(2));
                if self.order_agent_to(slot, goal, None, true, OrderSource::Escort)
                    == OrderOutcome::Applied
                {
                    self.escort.counts[0] += 1;
                }
            }
            true
        });
        self.escort.assignments = assignments;
        self.escort.held = held;
    }

    pub(super) fn escort_hold(&mut self) {
        for &slot in &self.escort.held {
            self.agents[slot].moving = false;
        }
    }

    /// Report a confirmed hit by a live NPC against this player. The standard
    /// acquisition queue still requires sight and the normal firing gates.
    pub fn report_escort_player_hit(&mut self, player: u32, attacker: usize) {
        self.record_escort_contact(attacker, Some(player), None);
    }

    pub(super) fn report_escort_noise(&mut self, attacker: usize, position: Vec3, radius: f32) {
        self.record_escort_contact(attacker, None, Some((position, radius)));
    }

    fn record_escort_contact(
        &mut self,
        attacker: usize,
        player: Option<u32>,
        sound: Option<(Vec3, f32)>,
    ) {
        let Some(policy) = self
            .combat
            .zone_policy
            .filter(|p| p.mode == gwe_configs::zone_tactics::Mode::Combat && p.escort_alert)
        else {
            return;
        };
        if !self.has_escorts() || !self.agent_alive(attacker) {
            return;
        }
        if self.agents[attacker].attitude.attitude() == attitude::Attitude::Friendly {
            return;
        }
        let generation = self.agents[attacker].generation;
        let expires = self.tick.saturating_add(policy.contact_ticks);
        let (escort, agents) = (&mut self.escort, &self.agents);
        for (&slot, assignment) in &mut escort.assignments {
            let owner = assignment.order.player();
            let Some(&pose) = escort.players.get(&owner) else {
                continue;
            };
            if player.is_some_and(|id| id != owner)
                || sound.is_some_and(|(source, radius)| {
                    (pose - source).length_squared() > radius * radius
                        || self
                            .world
                            .get::<Position>(agents[slot].entity)
                            .is_none_or(|p| {
                                (Vec3::new(p.0.x, p.0.y, p.0.z) - source).length_squared()
                                    > radius * radius
                            })
                })
                || agents[slot].generation != assignment.generation
                || agents[slot].removed
                || !Self::agents_hostile(agents, slot, attacker)
            {
                continue;
            }
            let injected_at = assignment
                .contact
                .filter(|contact| contact.slot == attacker && contact.generation == generation)
                .and_then(|contact| contact.injected_at);
            if assignment
                .contact
                .is_some_and(|contact| contact.injected_at.is_some())
                && injected_at.is_none()
            {
                continue;
            }
            assignment.contact = Some(Contact {
                slot: attacker,
                generation,
                expires,
                injected_at,
            });
            escort.counts[2] += 1;
        }
    }

    pub(super) fn escort_contacts(&mut self) {
        let (escort, agents) = (&mut self.escort, &mut self.agents);
        for (&slot, assignment) in &mut escort.assignments {
            let Some(mut contact) = assignment.contact.take() else {
                continue;
            };
            let valid = self.tick < contact.expires
                && escort.players.contains_key(&assignment.order.player())
                && agents[contact.slot].generation == contact.generation
                && agents[slot].generation == assignment.generation
                && !agents[slot].removed
                && !agents[contact.slot].removed
                && agents[contact.slot].attitude.attitude() != attitude::Attitude::Friendly
                && Self::agents_hostile(agents, slot, contact.slot)
                && agents[slot].combat.target.is_none();
            let combat = &mut agents[slot].combat;
            if let Some(stamp) = contact.injected_at {
                if combat.los_candidate != Some(contact.slot as u32)
                    || combat.candidate_since_tick != stamp
                {
                    continue;
                }
                if !valid {
                    combat.los_candidate = None;
                    combat.candidate_since_tick = 0;
                    continue;
                }
            } else if valid && combat.los_candidate.is_none() {
                combat.los_candidate = Some(contact.slot as u32);
                combat.candidate_since_tick = self.tick;
                contact.injected_at = Some(self.tick);
            }
            if valid {
                assignment.contact = Some(contact);
            }
        }
    }
}

impl WorldSim {
    pub(super) fn encode_escort_snapshot(&self) -> Option<Vec<u8>> {
        let live = || {
            self.escort
                .assignments
                .iter()
                .filter(|&(&slot, assignment)| {
                    self.agent_alive(slot) && self.agents[slot].generation == assignment.generation
                })
        };
        let count = live().count();
        if count == 0 {
            return None;
        }
        let mut writer = gwe_save::Writer::new();
        writer.u32(1);
        writer.u32(count as u32);
        for (&slot, assignment) in live() {
            writer.u32(slot as u32);
            writer.u32(assignment.generation);
            writer.bool(matches!(assignment.order, EscortOrder::Watch(_)));
            writer.u32(assignment.order.player());
            for coordinate in assignment.anchor.to_array() {
                writer.f32(coordinate);
            }
        }
        Some(writer.into_vec())
    }
}

impl Escort {
    pub(super) fn decode_snapshot(
        data: Option<&[u8]>,
        tick: u64,
        generation_at: impl Fn(usize) -> Option<u32>,
    ) -> Result<Self, String> {
        let mut state = Self::default();
        let Some(data) = data else {
            return Ok(state);
        };
        let mut reader = gwe_save::Reader::new(data);
        let error = |e| format!("Escort snapshot: {e}");
        if reader.u32().map_err(error)? != 1 {
            return Err("unsupported Escort snapshot version".into());
        }
        let count = reader.u32().map_err(error)? as usize;
        if count > MAX_SIM_AGENTS {
            return Err("too many Escort snapshot assignments".into());
        }
        for _ in 0..count {
            let slot = reader.u32().map_err(error)? as usize;
            let generation = reader.u32().map_err(error)?;
            let watch = reader.bool().map_err(error)?;
            let player = reader.u32().map_err(error)?;
            let anchor = Vec3::new(
                reader.f32().map_err(error)?,
                reader.f32().map_err(error)?,
                reader.f32().map_err(error)?,
            );
            if generation_at(slot) != Some(generation) || !anchor.is_finite() {
                return Err("invalid Escort snapshot assignment".into());
            }
            let order = if watch {
                EscortOrder::Watch(player)
            } else {
                EscortOrder::Follow(player)
            };
            if state
                .assignments
                .insert(
                    slot,
                    Assignment {
                        generation,
                        order,
                        anchor,
                        next_route: tick,
                        contact: None,
                        holding: false,
                    },
                )
                .is_some()
            {
                return Err("duplicate Escort snapshot assignment".into());
            }
        }
        if reader.remaining() != 0 {
            return Err("trailing bytes in Escort snapshot".into());
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::level::CformFace;

    fn room(tag: &str, combat: bool) -> WorldSim {
        let root = std::env::temp_dir().join(format!("gwe-escort-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(root.join("gamedata")).unwrap();
        let face = |v| CformFace {
            v,
            material: 0,
            suppress_shadows: false,
            suppress_wm: false,
            sector: 0,
        };
        let floor = CformMesh {
            version: 4,
            declared_verts: 4,
            declared_faces: 2,
            aabb: [-30.0, 0.0, -30.0, 30.0, 0.0, 30.0],
            vertices: vec![
                [-30., 0., -30.],
                [-30., 0., 30.],
                [30., 0., 30.],
                [30., 0., -30.],
            ],
            faces: vec![face([0, 1, 2]), face([0, 2, 3])],
            trailing_bytes: 0,
        };
        let world = WorldSim::new_with_cform(
            &SimConfig {
                root: root.display().to_string(),
                level: "escort-test".into(),
                agents: 3,
                no_nav: true,
                combat,
                ..Default::default()
            },
            Some((&floor, 116)),
        )
        .unwrap();
        world
    }

    #[test]
    fn escort_hire_is_exclusive_until_release_or_expiry() {
        let mut sim = room("hire", false);
        let (_, g) = sim.agent_identity(0).unwrap();
        assert!(!sim.set_companion(8, 0, g.wrapping_add(1), true));
        assert!(sim.set_companion(8, 0, g, true));
        assert!(!sim.set_companion(9, 0, g, true));
        assert!(!sim.set_companion(9, 0, g, false));
        sim.rebind_companions(8, Some(10));
        assert_eq!(sim.companion_offer(8, 0, g), 0);
        assert_eq!(sim.companion_offer(10, 0, g), 15);
        sim.rebind_companions(10, None);
        assert!(sim.set_companion(9, 0, g, true));
        assert!(sim.set_companion(9, 0, g, false));
        assert!(!sim.has_escorts());
    }

    #[test]
    fn escort_follow_watch_and_snapshot() {
        let mut sim = room("movement", false);
        let before = sim.character_position(0).unwrap();
        // Spawn points are the floor vertices. Move toward its interior.
        let player = Vec3::new(0.0, before.y, 0.0);
        sim.set_escort_player(8, Some(player.to_array()));
        assert!(sim.set_escort_order(0, Some(EscortOrder::Follow(8))));
        for _ in 0..90 {
            sim.tick();
        }
        let current = sim.character_position(0).unwrap();
        assert!(
            current.distance(player) < before.distance(player) - 1.0,
            "{before:?} -> {current:?}"
        );
        assert!(sim.escort_counts()[0] > 0);
        assert!(sim.set_escort_order(0, Some(EscortOrder::Watch(8))));
        for _ in 0..30 {
            sim.tick();
        }
        assert_eq!(sim.escort_counts()[1], 1);
        assert!(sim.character_position(0).unwrap().distance(current) < 0.8);
        let saved = sim.save_snapshot().unwrap();
        sim.set_escort_order(0, None);
        sim.load_snapshot(&saved).unwrap();
        assert!(sim.has_escorts());
        assert!(!sim.escort_owns_movement(0));
        sim.set_escort_player(8, Some(player.to_array()));
        sim.tick();
        assert!(sim.escort_owns_movement(0));
        assert_eq!(sim.escort_counts()[1], 1);
        sim.set_escort_player(8, None);
        sim.tick();
        assert!(!sim.escort_owns_movement(0));
        assert!(sim.remove_agent(0));
        sim.tick();
        assert!(!sim.has_escorts());
    }

    #[test]
    fn escort_confirmed_contact_uses_owner_hostility_and_timeout() {
        let mut sim = room("contacts", true);
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx")
            .replacen("enabled = false", "enabled = true", 1)
            .replace("escort_alert = false", "escort_alert = true");
        sim.combat.zone_policy =
            Some(gwe_configs::zone_tactics::Policy::parse(&profile, sim.hz).unwrap());
        sim.set_escort_player(7, Some([0.; 3]));
        sim.set_escort_player(8, Some([0.; 3]));
        assert!(sim.set_escort_order(0, Some(EscortOrder::Follow(7))));
        assert!(sim.set_escort_order(2, Some(EscortOrder::Watch(8))));
        sim.set_agent_attitude(1, attitude::Attitude::Friendly);
        sim.report_escort_player_hit(7, 1);
        assert_eq!(sim.escort_counts()[2], 0);
        sim.set_agent_attitude(1, attitude::Attitude::Hostile);
        sim.report_escort_player_hit(7, 0);
        sim.report_escort_player_hit(7, 1);
        assert_eq!(sim.escort_counts()[2], 1);
        sim.escort_contacts();
        assert_eq!(sim.agents[0].combat.los_candidate, Some(1));
        assert!(sim.agents[2].combat.los_candidate.is_none());
        sim.tick = sim.combat.zone_policy.unwrap().contact_ticks;
        sim.escort_contacts();
        assert!(sim.agents[0].combat.los_candidate.is_none());

        assert!(sim.remove_agent(1));
        sim.report_escort_player_hit(7, 1);
        assert_eq!(sim.escort_counts()[2], 1);
    }
}
