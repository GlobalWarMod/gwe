//! One live, unbound NPC in transit. Local handles, targets, commands,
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
            self.remove_agent(i);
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
        let a = self.agents.get(index).ok_or("missing source NPC")?;
        if a.removed || !a.combat.alive || a.squad.is_some() {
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

    /// All rejection paths precede publication. A failed arrival stays queued.
    pub fn import_npc(&mut self, bytes: &[u8], feet: [f32; 3]) -> Result<usize, String> {
        let p = Packet::decode(bytes)?;
        if !feet.iter().all(|v| v.is_finite()) {
            return Err("invalid arrival marker".into());
        }
        // Team parity is part of the save format.
        let i = self
            .agents
            .iter()
            .rposition(|a| a.removed && a.generation < u32::MAX && a.id % 2 == p.id % 2)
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
                    top.y - hit.distance + spawn_layout::CAPSULE_CENTER + spawn_layout::SPAWN_GAP,
                    top.z,
                );
                (spawn_layout::valid_spawn(&self.physics, center)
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
        if !self.respawn_agent(i, Some(pos)) {
            return Err("cannot create NPC body".into());
        }
        let a = &mut self.agents[i];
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
        Ok(i)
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
