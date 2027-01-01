//! Live NPCs in transit, grouped by the campaign mailbox. Local handles, targets, commands,
//! paths and physics never cross levels. The campaign owns packet delivery
//! and maps the stable identity to a new (slot, generation) after admission.
use super::*;
use crate::attitude::{AttitudeState, ATTITUDE_MAX, ATTITUDE_MIN};

struct Packet {
    id: u32,
    generation: u32,
    hp: f32,
    ammo: u32,
    attitude: i32,
    rng: u64,
    shot_age: u64,
    damage_age: u64,
}

impl Packet {
    fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() != 48 || &b[..4] != b"NPC1" {
            return Err("invalid NPC travel packet".into());
        }
        let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let long = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let p = Self {
            id: word(4),
            generation: word(8),
            hp: f32::from_bits(word(12)),
            ammo: word(16),
            attitude: word(20) as i32,
            rng: long(24),
            shot_age: long(32),
            damage_age: long(40),
        };
        if p.generation == 0
            || !p.hp.is_finite()
            || p.hp <= 0.
            || p.hp > 100.
            || p.ammo > combat::COMBAT_MAGAZINE
            || !(ATTITUDE_MIN..=ATTITUDE_MAX).contains(&p.attitude)
        {
            return Err("invalid NPC travel state".into());
        }
        Ok(p)
    }
}

impl WorldSim {
    /// Faction from the current ALife binding. A migrated party has a local
    /// label only, so the campaign must retain its original faction separately.
    pub fn travel_faction(&self, index: usize) -> Option<String> {
        let id = self.agent_squad(index)?;
        let faction = self.alife()?.world.squad(id)?.faction.trim();
        (!faction.is_empty()).then(|| faction.to_ascii_lowercase())
    }

    /// Constructor helper. Create the world with live_count + n slots first.
    pub fn reserve_travel_slots(&mut self, n: usize) -> Result<(), String> {
        if self.tick != 0 || n > self.agents.len() {
            return Err("invalid travel reserve".into());
        }
        let start = self.agents.len() - n;
        if self.agents[start..]
            .iter()
            .any(|a| a.removed || a.squad.is_some())
        {
            return Err("travel reserve already assigned".into());
        }
        for i in start..self.agents.len() {
            self.remove_agent_inner(i, true);
        }
        Ok(())
    }
    pub fn validate_npc_packet(bytes: &[u8]) -> Result<(), String> {
        Packet::decode(bytes).map(|_| ())
    }
    pub fn npc_packet_identity(bytes: &[u8]) -> Result<(u32, u32), String> {
        Packet::decode(bytes).map(|p| (p.id, p.generation))
    }

    /// Does not remove the source until the caller owns its queued packet.
    pub fn export_npc(&self, index: usize) -> Result<Vec<u8>, String> {
        if self.agent_squad(index).is_some() {
            return Err("NPC is squad-bound".into());
        }
        self.member_packet(index)
    }
    fn member_packet(&self, index: usize) -> Result<Vec<u8>, String> {
        let a = self.agents.get(index).ok_or("missing source NPC")?;
        if a.removed || !a.combat.alive {
            return Err("NPC unavailable or squad-bound".into());
        }
        let hp = self
            .world
            .get::<Agent>(a.entity)
            .ok_or("missing NPC entity")?
            .hp;
        let mut b = Vec::with_capacity(48);
        b.extend_from_slice(b"NPC1");
        for x in [
            a.id,
            a.generation,
            hp.to_bits(),
            a.combat.ammo,
            a.attitude.score() as u32,
        ] {
            b.extend_from_slice(&x.to_le_bytes());
        }
        for x in [
            a.rng,
            self.tick.saturating_sub(a.combat.last_shot_tick),
            self.tick.saturating_sub(a.combat.last_damaged_tick),
        ] {
            b.extend_from_slice(&x.to_le_bytes());
        }
        Self::validate_npc_packet(&b)?;
        Ok(b)
    }

    fn party_indices(&self, index: usize) -> Result<Vec<usize>, String> {
        if !self.alife_slot_live(index) {
            return Err("unavailable party initiator".into());
        }
        let mut slots = vec![index];
        if let Some(label) = self.agent_squad(index) {
            for (i, a) in self.agents.iter().enumerate() {
                if i != index && a.squad == Some(label) && !a.removed && a.combat.alive {
                    slots.push(i);
                    if slots.len() > 16 {
                        return Err("party exceeds travel capacity".into());
                    }
                }
            }
        }
        Ok(slots)
    }
    /// Snapshot mobile residents without changing the source. Keep bounded
    /// candidate lists and gather whole squads in one pass, even when their
    /// slots are far apart. A later departure must be applied before catch-up.
    pub fn resident_parties(&self, limit: usize) -> Vec<Vec<Vec<u8>>> {
        let n = self.agents.len();
        if n == 0 || limit == 0 {
            return Vec::new();
        }
        let mut squads = std::collections::BTreeMap::<u32, Vec<usize>>::new();
        let mut singles = Vec::with_capacity(n.min(limit));
        // Rotate the scan so repeated visits do not always pick slot zero.
        let first = (self.tick % n as u64) as usize;
        for offset in 0..n {
            let i = (first + offset) % n;
            let a = &self.agents[i];
            if a.removed || !a.combat.alive {
                continue;
            }
            if let Some(label) = a.squad {
                if squads.len() < limit || squads.contains_key(&label) {
                    let members = squads.entry(label).or_default();
                    // A seventeenth member disqualifies the entire squad.
                    if members.len() <= 16 {
                        members.push(i);
                    }
                }
            } else if singles.len() < limit {
                singles.push(i);
            }
        }
        let mut parties = Vec::with_capacity(limit.min(squads.len() + singles.len()));
        for indices in squads.into_values().filter(|v| v.len() <= 16) {
            let party = indices
                .into_iter()
                .map(|i| self.member_packet(i))
                .collect::<Result<Vec<_>, _>>();
            if let Ok(party) = party {
                parties.push(party);
                if parties.len() == limit {
                    return parties;
                }
            }
        }
        // Singletons need no temporary index vector or fallible party collection.
        for i in singles {
            if let Ok(packet) = self.member_packet(i) {
                parties.push(vec![packet]);
                if parties.len() == limit {
                    break;
                }
            }
        }
        parties
    }

    /// Validate every tombstone before touching physics or ALife bindings.
    /// A stale marker cannot remove a new occupant or split a live party.
    pub fn remove_departed(&mut self, identities: &[(u32, u32)]) -> Result<(), String> {
        if identities.is_empty() {
            return Ok(());
        }
        if identities.len() > self.agents.len() {
            return Err("too many departures".into());
        }
        let mut selected = vec![false; self.agents.len()];
        let mut labels = std::collections::BTreeSet::new();
        for &(id, generation) in identities {
            let i = id as usize;
            if self.agent_identity(i) != Some((id, generation))
                || !self.alife_slot_live(i)
                || selected[i]
            {
                return Err("duplicate or stale resident departure".into());
            }
            selected[i] = true;
            if let Some(label) = self.agents[i].squad {
                labels.insert(label);
            }
        }
        if !labels.is_empty()
            && self.agents.iter().enumerate().any(|(i, a)| {
                !selected[i]
                    && !a.removed
                    && a.combat.alive
                    && a.squad.is_some_and(|s| labels.contains(&s))
            })
        {
            return Err("partial resident squad departure".into());
        }
        for &(id, _) in identities {
            assert!(self.remove_agent(id as usize));
        }
        Ok(())
    }

    /// Reserve one vacant slot of each parity for a travelling pair.
    pub fn has_party_capacity(&self) -> bool {
        let mut parity = 0u8;
        self.agents.iter().any(|a| {
            if a.removed && a.generation < u32::MAX {
                parity |= 1 << (a.id % 2);
            }
            parity == 3
        })
    }

    /// Scan a bounded slice of live slots and sample one whole squad.
    pub fn next_migrant_party(&self, cursor: &mut usize) -> Option<Vec<Vec<u8>>> {
        let n = self.agents.len();
        for _ in 0..n.min(1024) {
            let i = *cursor % n;
            *cursor = i + 1;
            if self.agent_squad(i).is_some() && self.alife_slot_live(i) {
                let slots = self.party_indices(i).ok()?;
                if slots.len() >= 2 {
                    return slots.into_iter().map(|j| self.member_packet(j).ok()).collect();
                }
                break;
            }
        }
        None
    }

    pub fn party_size(&self, index: usize) -> Result<usize, String> {
        self.party_indices(index).map(|v| v.len())
    }
    fn next_party_label(&self) -> u32 {
        let used: std::collections::BTreeSet<_> =
            self.agents.iter().filter_map(|a| a.squad).collect();
        (PARTY_BASE..)
            .find(|s| !used.contains(s))
            .expect("bounded agent count")
    }
    pub fn form_travel_party(&mut self, indices: &[usize]) -> Result<(), String> {
        if !(2..=16).contains(&indices.len())
            || indices.iter().enumerate().any(|(k, &i)| {
                indices[..k].contains(&i)
                    || !self.alife_slot_live(i)
                    || self.agent_squad(i).is_some()
            })
        {
            return Err("invalid travel party".into());
        }
        let label = self.next_party_label();
        for &i in indices {
            self.agents[i].squad = Some(label);
        }
        Ok(())
    }
    /// Select only the saved escort, never arbitrary residents from the map.
    pub fn escort_packets(&self) -> Result<Vec<Vec<u8>>,String> {
        let Some(i) = self.agents.iter().position(|a| !a.removed && a.combat.alive && a.squad.is_some_and(|label| label >= PARTY_BASE)) else {
            return Ok(Vec::new());
        };
        self.party_indices(i)?.into_iter().map(|j| self.member_packet(j)).collect()
    }
    pub fn export_party(&mut self, index: usize) -> Result<Vec<Vec<u8>>, String> {
        let indices = self.party_indices(index)?;
        let packets = indices
            .iter()
            .map(|&i| self.member_packet(i))
            .collect::<Result<Vec<_>, _>>()?;
        for i in indices {
            assert!(self.remove_agent(i));
        }
        Ok(packets)
    }
    pub fn import_npc(&mut self, bytes: &[u8], feet: [f32; 3]) -> Result<usize, String> {
        self.import_party(&[bytes.to_vec()], feet).map(|v| v[0])
    }
    pub fn import_party(
        &mut self,
        packets: &[Vec<u8>],
        feet: [f32; 3],
    ) -> Result<Vec<usize>, String> {
        if !(1..=16).contains(&packets.len()) {
            return Err("invalid party size".into());
        }
        let mut plan: Vec<(usize, Vec3, Packet)> = Vec::new();
        for bytes in packets {
            let p = Packet::decode(bytes)?;
            if plan.iter().any(|(_, _, q)| q.id == p.id) {
                return Err("duplicate party member".into());
            }
            if !feet.iter().all(|v| v.is_finite()) {
                return Err("invalid arrival marker".into());
            }
            // Team parity is part of the save format.
            let i = self
                .agents
                .iter()
                .enumerate()
                .rposition(|(idx, a)| {
                    !plan.iter().any(|(i, _, _)| *i == idx)
                        && a.removed
                        && a.generation < u32::MAX
                        && a.id % 2 == p.id % 2
                })
                .ok_or("no free NPC travel slot for team")?;
            let pos = (0..=16)
                .find_map(|k| {
                    let angle = (k as f32) * std::f32::consts::FRAC_PI_4;
                    let radius = if k == 0 {
                        0.
                    } else if k <= 8 {
                        0.95
                    } else {
                        1.9
                    };
                    let top = Vec3::new(
                        feet[0] + radius * angle.cos(),
                        feet[1] + 0.65,
                        feet[2] + radius * angle.sin(),
                    );
                    let hit = self
                        .physics
                        .cast_ray_world(top, Vec3::new(0., -1., 0.), 2.1);
                    if !hit.hit || hit.normal.y < 0.7 {
                        return None;
                    }
                    let center = Vec3::new(
                        top.x,
                        top.y - hit.distance
                            + spawn_layout::CAPSULE_CENTER
                            + spawn_layout::SPAWN_GAP,
                        top.z,
                    );
                    (plan.iter().all(|(_, v, _)| {
                        (v.x - center.x).powi(2) + (v.z - center.z).powi(2)
                            >= (2. * spawn_layout::CAPSULE_RADIUS + 0.02).powi(2)
                    }) && spawn_layout::valid_spawn(&self.physics, center)
                        && self
                            .physics
                            .capsule_sweep(
                                center,
                                Vec3::ZERO,
                                spawn_layout::CAPSULE_HALF_HEIGHT,
                                spawn_layout::CAPSULE_RADIUS,
                                None,
                            )
                            .is_none())
                    .then_some(center)
                })
                .ok_or("no supported NPC arrival near marker")?;
            plan.push((i, pos, p));
        }
        let label = (plan.len() > 1).then(|| self.next_party_label());
        let mut result = Vec::new();
        for (i, pos, p) in plan {
            if !self.respawn_agent(i, Some(pos)) {
                for j in result {
                    self.remove_agent(j);
                }
                return Err("cannot create NPC body".into());
            }
            let a = &mut self.agents[i];
            a.squad = label;
            a.rng = p.rng;
            a.combat.ammo = p.ammo;
            a.combat.last_shot_tick = self.tick.saturating_sub(p.shot_age);
            a.combat.last_damaged_tick = self.tick.saturating_sub(p.damage_age);
            a.attitude = AttitudeState::from_score(p.attitude);
            self.world
                .get_mut::<Agent>(a.entity)
                .expect("just spawned")
                .hp = p.hp;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_HP, p.hp);
                brain.ws.set_num(npc::N_AMMO, p.ammo as f32);
            }
            result.push(i);
        }
        Ok(result)
    }
}

#[test]
fn npc_travel_rejects_bad_packets() {
    let mut b = [0u8; 48];
    b[..4].copy_from_slice(b"NPC1");
    b[8] = 1;
    b[12..16].copy_from_slice(&65f32.to_le_bytes());
    assert_eq!(WorldSim::npc_packet_identity(&b), Ok((0, 1)));
    assert!(WorldSim::validate_npc_packet(&b[..47]).is_err());
    b[16] = 255;
    assert!(WorldSim::validate_npc_packet(&b).is_err());
    b[16] = 0;
    b[12..16].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(WorldSim::validate_npc_packet(&b).is_err());
}
#[test]
fn npc_travel_roundtrip_with_vacant_slots() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap_or_else(|_| r"D:\Games\GlobalWarRust".into());
    if !std::path::Path::new(&root)
        .join("gamedata/levels/labx8/level.cform")
        .is_file()
    {
        return;
    }
    let config = SimConfig {
        root,
        level: "labx8".into(),
        agents: 6,
        ..SimConfig::default()
    };
    let mut source = WorldSim::new(&config).unwrap();
    let mut target = WorldSim::new(&config).unwrap();
    let pos = target.agent_position(4).unwrap();
    let feet = [pos.x, pos.y - spawn_layout::CAPSULE_CENTER, pos.z];
    source.reserve_travel_slots(2).unwrap();
    target.reserve_travel_slots(2).unwrap();
    let slot = source.agents[0].entity;
    source.world.get_mut::<Agent>(slot).unwrap().hp = 73.;
    source.agents[0].combat.ammo = 11;
    source.agents[0].attitude = AttitudeState::from_score(-40);
    let bytes = source.export_npc(0).unwrap();
    assert!(source.remove_agent(0));
    assert!(source.export_npc(0).is_err());
    let before = target.save_snapshot().unwrap();
    assert!(target.import_npc(&bytes, [f32::NAN; 3]).is_err());
    assert_eq!(before, target.save_snapshot().unwrap());
    let dest = target.import_npc(&bytes, feet).unwrap();
    assert_eq!(dest, 4);
    assert_eq!(target.agent_identity(dest), Some((4, 2)));
    assert!(target.import_npc(&bytes, feet).is_err());
    let restored = WorldSim::from_snapshot(&config, &target.save_snapshot().unwrap()).unwrap();
    assert_eq!(restored.agent_hp(dest), 73.);
    assert_eq!(restored.agent_ammo(dest), 11);
    assert_eq!(restored.agent_attitude_score(dest), Some(-40));
    assert!(restored.agent_removed(5));
    assert!(
        WorldSim::from_snapshot(&config, &source.save_snapshot().unwrap())
            .unwrap()
            .agent_removed(0)
    );
}

#[test]
#[ignore = "requires installed Factory and labx8"]
fn p2zt_party_save_travel_does_not_duplicate_members() {
    use gwe_configs::zone_tactics::{Mode, Policy};
    let cfg = |level: &str| SimConfig {
        root: std::env::var("GWE_TEST_ROOT").unwrap(),
        level: level.into(),
        agents: 8,
        combat: true,
        hz: 60,
        ..Default::default()
    };
    let src = cfg("factory");
    let dst = cfg("labx8");
    let mut policy = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
    policy.mode = Mode::Combat;
    let mut source = WorldSim::new(&src).unwrap();
    source.combat.zone_policy = Some(policy);
    source.form_travel_party(&[0, 2]).unwrap();
    source.tick();
    let mut source = WorldSim::from_snapshot(&src, &source.save_snapshot().unwrap()).unwrap();
    source.combat.zone_policy = Some(policy);
    assert_eq!(source.party_size(0), Ok(2));
    let members = source.export_party(0).unwrap();
    assert!(source.export_party(0).is_err());
    let check = RouteFileCheck::read(&src.root, &src.level, || false).unwrap();
    let source_archive = source.travel_snapshot(check).unwrap();
    let mut dest = WorldSim::new(&dst).unwrap();
    dest.combat.zone_policy = Some(policy);
    dest.reserve_travel_slots(4).unwrap();
    let p = dest.agent_position(1).unwrap();
    let slots = dest.import_party(&members, [p.x, p.y - spawn_layout::CAPSULE_CENTER, p.z]).unwrap();
    assert_eq!(slots.len(), 2);
    let mut restored = WorldSim::from_snapshot(&dst, &dest.save_snapshot().unwrap()).unwrap();
    restored.combat.zone_policy = Some(policy);
    for &slot in &slots {
        assert_eq!(restored.party_size(slot), Ok(2));
        assert!(restored.agents[slot].combat.maneuver.is_none());
        assert_eq!(restored.agents[slot].combat.target, None);
    }
    restored.tick();
    let mut old = WorldSim::from_snapshot(&src, &source_archive).unwrap();
    old.combat.zone_policy = Some(policy);
    old.tick();
    assert!(old.agent_removed(0) && old.agent_removed(2));
    assert!(old.escort_packets().unwrap().is_empty());
}

#[test]
fn npc_travel_party_atomic_and_persistent() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap_or_else(|_| r"D:\Games\GlobalWarRust".into());
    if !std::path::Path::new(&root)
        .join("gamedata/levels/labx8/level.cform")
        .is_file()
    {
        return;
    }
    let cfg = SimConfig {
        root,
        level: "labx8".into(),
        agents: 6,
        ..SimConfig::default()
    };
    let mut sim = WorldSim::new(&cfg).unwrap();
    let pos = sim.agent_position(4).unwrap();
    let feet = [pos.x, pos.y - spawn_layout::CAPSULE_CENTER, pos.z];
    sim.reserve_travel_slots(2).unwrap();
    assert!(sim.form_travel_party(&[0, 0]).is_err());
    sim.form_travel_party(&[0, 1]).unwrap();
    assert_eq!(sim.party_size(1), Ok(2));
    assert!(sim.export_npc(1).is_err());
    let saved = sim.save_snapshot().unwrap();
    let mut sim = WorldSim::from_snapshot(&cfg, &saved).unwrap();
    let packets = sim.export_party(1).unwrap();
    assert_eq!(packets.len(), 2);
    assert!(sim.agent_removed(0) && sim.agent_removed(1));
    let before = sim.save_snapshot().unwrap();
    assert!(sim
        .import_party(&[packets[0].clone(), packets[0].clone()], feet)
        .is_err());
    assert_eq!(before, sim.save_snapshot().unwrap());
    let slots = sim.import_party(&packets, feet).unwrap();
    assert_eq!(slots.len(), 2);
    let restored = WorldSim::from_snapshot(&cfg, &sim.save_snapshot().unwrap()).unwrap();
    assert_eq!(restored.party_size(slots[1]), Ok(2));
    assert_eq!(
        restored.agent_squad(slots[0]),
        restored.agent_squad(slots[1])
    );
}

#[test]
fn npc_travel_residents_are_atomic_and_generation_checked() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap_or_else(|_| r"D:\Games\GlobalWarRust".into());
    if !std::path::Path::new(&root)
        .join("gamedata/levels/labx8/level.cform")
        .is_file()
    {
        return;
    }
    let cfg = SimConfig {
        root,
        level: "labx8".into(),
        agents: 8,
        ..SimConfig::default()
    };
    let mut sim = WorldSim::new(&cfg).unwrap();
    sim.reserve_travel_slots(2).unwrap();
    sim.form_travel_party(&[0, 4]).unwrap();
    let frozen = sim.save_snapshot().unwrap();
    let parties = sim.resident_parties(2);
    assert_eq!(parties.len(), 2);
    assert_eq!(parties[0].len(), 2);
    assert_eq!(
        sim.resident_parties(8).iter().map(Vec::len).sum::<usize>(),
        6
    );
    assert_eq!(sim.save_snapshot().unwrap(), frozen);
    let ids: Vec<_> = parties[0]
        .iter()
        .map(|p| WorldSim::npc_packet_identity(p).unwrap())
        .collect();
    let mut sim = WorldSim::from_snapshot(&cfg, &frozen).unwrap();
    assert!(sim.remove_departed(&ids[..1]).is_err());
    assert!(sim.remove_departed(&[ids[0], ids[0]]).is_err());
    assert!(sim
        .remove_departed(&[ids[0], (ids[1].0, ids[1].1 + 1)])
        .is_err());
    assert!(!sim.agent_removed(0) && !sim.agent_removed(4));
    sim.remove_departed(&ids).unwrap();
    assert!(sim.remove_departed(&ids).is_err());
    sim.advance_offline(600).unwrap();
    let warm = WorldSim::from_snapshot(&cfg, &sim.save_snapshot().unwrap()).unwrap();
    assert!(warm.agent_removed(0) && warm.agent_removed(4));
}

#[test]
#[ignore = "large travel regression with GWE_TEST_ROOT"]
fn npc_travel_spawn_reserve_matches_full_physics_step() {
    let cfg = SimConfig {
        root: std::env::var("GWE_TEST_ROOT").unwrap(),
        level: "l02_garbage".into(),
        agents: 10_032,
        ..SimConfig::default()
    };
    let mut reference = WorldSim::new(&cfg).unwrap();
    let mut staged = WorldSim::new(&cfg).unwrap();
    for index in 10_000..10_032 {
        assert!(reference.remove_agent(index));
    }
    staged.reserve_travel_slots(32).unwrap();
    let mirror = staged.pos_buf.clone();
    let validity = staged.pos_valid.clone();
    staged.warm_travel_contacts();
    assert_eq!(staged.pos_buf, mirror);
    assert_eq!(staged.pos_valid, validity);
    assert!(staged.requests.is_empty() && staged.motion_writes.is_empty());
    assert!(staged.requests.capacity() >= staged.agents.len());
    assert!(staged.request_entities.capacity() >= staged.agents.len());
    assert!(staged.motion_writes.capacity() >= staged.agents.len());
    for step in 1..=3 {
        let start = std::time::Instant::now();
        reference.tick();
        let full = start.elapsed();
        let start = std::time::Instant::now();
        staged.tick();
        eprintln!("travel reserve step={step} reference={full:?} staged={:?}", start.elapsed());
        let a = reference.save_snapshot().unwrap();
        let b = staged.save_snapshot().unwrap();
        assert!(a == b, "different snapshot on step {step}");
    }
}

#[test]
#[ignore = "release travel benchmark with GWE_TEST_ROOT"]
fn npc_travel_tick_budget() {
    let count = std::env::var("GWE_TRAVEL_COUNT").unwrap_or_else(|_| "100000".into())
        .parse::<usize>().unwrap();
    assert!((10_000..=100_000).contains(&count));
    for run in 1..=3 {
        let start = std::time::Instant::now();
        let mut sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_TEST_ROOT").unwrap(),
            level: "l02_garbage".into(),
            agents: count + 32,
            ..SimConfig::default()
        }).unwrap();
        assert_eq!(sim.agent_count(), count + 32);
        let pos = sim.agent_position(count).unwrap();
        sim.reserve_travel_slots(32).unwrap();
        let player = sim.physics.create_character(&CharacterControllerDesc::human(Vec3::new(pos.x, pos.y, pos.z))).unwrap();
        sim.warm_travel_graph();
        sim.warm_travel_contacts();
        let load = start.elapsed().as_secs_f64() * 1000.;
        let mut samples = Vec::new();
        let mut exits = Vec::new();
        for step in 0..540 {
            if step % 50 == 40 {
                assert!(sim.remove_agent(step * 13 + 19));
            }
            sim.physics.move_character(player, Vec3::ZERO, sim.dt).unwrap();
            let start = std::time::Instant::now();
            sim.tick();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            samples.push(ms);
            if step % 50 == 40 { exits.push(ms); }
        }
        let first = samples[0];
        let avg = samples.iter().sum::<f64>() / samples.len() as f64;
        samples.sort_by(f64::total_cmp);
        let exit = exits.iter().sum::<f64>() / exits.len() as f64;
        let phases = sim.avg_phase_times();
        let d = sim.avg_phase_detail();
        eprintln!("travel20 n={count} run={run} load={load:.2} avg={avg:.3} first={first:.2} p95={:.2} p99={:.2} max={:.2} exit={exit:.2} over={} contacts={:.2} world={:.2} batch={:.2} bookkeeping={:.2}",
            samples[512], samples[534], samples[539], samples.iter().filter(|&&ms| ms > 1000./60.).count(),
            d.contacts_ms, phases.world_step_ms, phases.move_batch_ms, d.orders_ms+d.workload_ms);
    }
}
