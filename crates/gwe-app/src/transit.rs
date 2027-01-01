//! Offline NPC mailbox. An actor has one stable campaign identity across local slots.
use super::{
    save_app::{self, SaveStore},
    sim_app::SimRuntime,
    transition_probe::{Destination, Tracker},
    Config,
};
use glam::Vec3;
use gwe_headless::sim::{WorldSim, MAX_SIM_AGENTS};
use gwe_save::{Reader, Writer};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};
pub const RESERVE: usize = 32;
pub const KEY: &str = "__transit";
mod politics;
mod residents;
pub(crate) use residents::PreparedResidents;
const LIMIT: usize = 65536;

pub fn configure(cfg: &mut Config) -> Result<(), String> {
    if let Some(slot) = &cfg.load {
        let (level, count) = save_app::startup_level(&cfg.root, slot)?;
        if cfg.level.as_ref().is_some_and(|l| l != &level) {
            return Err("saved level differs from requested level".into());
        }
        cfg.level = Some(level);
        if let Some((n, alife)) = count {
            cfg.travel_alife = alife;
            cfg.sim = true;
            cfg.sim_agents = n;
        } else if cfg.sim {
            return Err("save has no simulation".into());
        }
    } else if cfg.sim || cfg.travel_alife {
        cfg.sim = true;
        cfg.sim_agents = cfg
            .sim_agents
            .checked_add(RESERVE)
            .ok_or("simulation slots overflow")?;
    }
    if cfg.sim_agents > MAX_SIM_AGENTS {
        return Err("too many simulation slots".into());
    }
    Ok(())
}

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq, Debug)]
struct Actor(String, u32, u32);
fn level(r: &mut Reader) -> Result<String, String> {
    let name = r.str_limited(128, "NPC level").map_err(|e| e.to_string())?;
    if name.is_empty()
        || name == KEY
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err("invalid NPC level".into());
    }
    Ok(name.into())
}
impl Actor {
    fn write(&self, w: &mut Writer) {
        w.str(&self.0);
        w.u32(self.1);
        w.u32(self.2);
    }
    fn read(r: &mut Reader) -> Result<Self, String> {
        let a = Self(
            level(r)?,
            r.u32().map_err(|e| e.to_string())?,
            r.u32().map_err(|e| e.to_string())?,
        );
        if a.1 as usize >= MAX_SIM_AGENTS {
            return Err("NPC slot out of range".into());
        }
        Ok(a)
    }
}
// Ten game minutes between logical hops. Never request a scene for an offline trip.
const DWELL_MS: u64 = 600_000;
fn now(rt: &SimRuntime) -> u64 {
    rt.sim.campaign_time().map_or(0, |t| {
        t.day
            .saturating_mul(86400000)
            .saturating_add(t.day_ms as u64)
    })
}
struct Ticket {
    faction: String,
    objective: Option<[f32; 3]>,
    goal: Option<String>,
    identities: Vec<Actor>,
    previous: String,
    next_ms: u64,
    dst: String,
    feet: [f32; 3],
    packets: Vec<Vec<u8>>,
}
#[derive(Default)]
pub struct Traffic {
    pub gate: crate::travel_policy::Gate,
    politics: politics::Politics,
    dormant: BTreeMap<String, residents::Dormant>,
    aliases: BTreeMap<Actor, Actor>,
    locations: BTreeMap<Actor, Actor>,
    waiting: VecDeque<Ticket>,
    pending: usize,
    previous: Vec<Option<(u32, Vec3, u64)>>,
    cursor: usize,
    last: Option<u64>,
}
impl Traffic {
    fn bind(&mut self, slot: Actor, identity: Actor) {
        self.locations.insert(identity.clone(), slot.clone());
        self.aliases.insert(slot, identity);
    }

    fn unbind(&mut self, slot: Actor) -> Actor {
        if let Some(identity) = self.aliases.remove(&slot) {
            self.locations.remove(&identity);
            return identity;
        }
        slot
    }

    /// Last confirmed destination only. Never infer a live position from a
    /// spawn record, an old generation or a ticket that is still in flight.
    pub(crate) fn quest_destination(&self, home: &str, identity: (u32, u32)) -> Option<&str> {
        self.locations.get(&Actor(home.to_owned(), identity.0, identity.1))
            .map(|arrival| arrival.0.as_str())
    }

    pub(crate) fn local_quest_actor(
        &self,
        home: &str,
        identity: (u32, u32),
        current: &str,
    ) -> Option<(u32, u32)> {
        let home_slot = Actor(home.to_owned(), identity.0, identity.1);
        if let Some(slot) = self.locations.get(&home_slot) {
            return (slot.0 == current).then_some((slot.1, slot.2));
        }
        (home == current && !self.aliases.contains_key(&home_slot)).then_some(identity)
    }

    pub(super) fn quest_actor_origin<'a>(
        &'a self,
        level: &'a str,
        (id, generation): (u32, u32),
    ) -> (&'a str, (u32, u32)) {
        match self.aliases.get(&Actor(level.to_owned(), id, generation)) {
            Some(Actor(home, id, generation)) => (home, (*id, *generation)),
            None => (level, (id, generation)),
        }
    }

    pub fn load(store: &SaveStore) -> Self {
        let mut result = store
            .atlas()
            .get(KEY)
            .map(|data| Self::decode(data).expect("validated NPC archive"))
            .unwrap_or_default();
        result.gate = crate::travel_policy::Gate::load(store.root());
        result.politics.relations =
            crate::diplomacy::Diplomacy::load(store.root()).unwrap_or_else(|e| {
                log::warn!("faction config unavailable: {e}");
                Default::default()
            });
        log::info!(
            "atlas loaded entries={} npc_pending={} migrated={}",
            store.atlas().len(),
            result.pending,
            result.aliases.len()
        );
        result
    }
    pub fn reset_scene(&mut self) {
        self.previous.clear();
        self.cursor = 0;
        self.last = None;
    }
    fn publish(&self, store: &mut SaveStore) {
        store
            .atlas_mut()
            .insert(KEY.into(), Arc::new(self.encode()));
    }
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(b"NPC4");
        w.u32(self.aliases.len() as u32);
        for (a, id) in &self.aliases {
            a.write(&mut w);
            id.write(&mut w)
        }
        w.u32(self.waiting.len() as u32);
        for t in &self.waiting {
            w.u32(t.identities.len() as u32);
            w.str(&t.previous);
            w.str(&t.faction);
            w.u32(t.objective.is_some() as u32);
            if let Some(pos) = t.objective {
                for v in pos {
                    w.f32(v)
                }
            }
            w.u32(t.goal.is_some() as u32);
            if let Some(goal) = &t.goal {
                w.str(goal);
            }
            w.u64(t.next_ms);
            for id in &t.identities {
                id.write(&mut w);
            }
            w.str(&t.dst);
            for v in t.feet {
                w.f32(v)
            }
            for packet in &t.packets {
                w.bytes(packet);
            }
        }
        w.u32(self.dormant.len() as u32);
        for (name, d) in &self.dormant {
            w.str(name);
            d.write(&mut w);
        }
        self.politics.write(&mut w);
        w.into_vec()
    }
    pub fn decode(data: &[u8]) -> Result<Self, String> {
        let mut r = Reader::new(data);
        let version = r.read_exact(4, "NPC version").map_err(|e| e.to_string())?;
        let legacy = version == b"NPC1";
        let v4 = version == b"NPC4";
        let v3 = v4 || version == b"NPC3";
        if !legacy && !v3 && version != b"NPC2" {
            return Err("bad NPC archive".into());
        }
        let mut out = Self::default();
        let mut unique = BTreeSet::new();
        let count = r.u32().map_err(|e| e.to_string())? as usize;
        if count > LIMIT {
            return Err("NPC identity limit".into());
        }
        for _ in 0..count {
            let slot = Actor::read(&mut r)?;
            let id = Actor::read(&mut r)?;
            if !unique.insert(id.clone()) || out.aliases.contains_key(&slot) {
                return Err("duplicate migrated NPC".into());
            }
            out.bind(slot, id);
        }
        let queued = r.u32().map_err(|e| e.to_string())? as usize;
        if queued > LIMIT - count {
            return Err("NPC queue limit".into());
        }
        for _ in 0..queued {
            let size = if legacy {
                1
            } else {
                r.u32().map_err(|e| e.to_string())? as usize
            };
            if !(1..=16).contains(&size) || out.pending + size > LIMIT - count {
                return Err("invalid party size".into());
            }
            let previous = if legacy { None } else { Some(level(&mut r)?) };
            let faction = if v4 {
                politics::faction(&mut r)?
            } else {
                String::new()
            };
            let objective = if v4 {
                match r.u32().map_err(|e| e.to_string())? {
                    0 => None,
                    1 => {
                        let mut p = [0.; 3];
                        for v in &mut p {
                            *v = r.f32().map_err(|e| e.to_string())?;
                        }
                        if !p.iter().all(|v| v.is_finite()) || faction.is_empty() {
                            return Err("invalid smart position".into());
                        }
                        Some(p)
                    }
                    _ => return Err("invalid target".into()),
                }
            } else {
                None
            };
            let goal = if v3 {
                match r.u32().map_err(|e| e.to_string())? {
                    0 => None,
                    1 => Some(level(&mut r)?),
                    _ => return Err("invalid order".into()),
                }
            } else {
                None
            };
            let next_ms = if legacy {
                0
            } else {
                r.u64().map_err(|e| e.to_string())?
            };
            let mut identities = Vec::with_capacity(size);
            for _ in 0..size {
                let identity = Actor::read(&mut r)?;
                if !unique.insert(identity.clone()) {
                    return Err("duplicate in-transit actor".into());
                }
                identities.push(identity);
            }
            let previous = previous.unwrap_or_else(|| identities[0].0.clone());
            let dst = level(&mut r)?;
            let mut feet = [0.; 3];
            for v in &mut feet {
                *v = r.f32().map_err(|e| e.to_string())?;
                if !v.is_finite() {
                    return Err("invalid NPC marker".into());
                }
            }
            let mut packets = Vec::with_capacity(size);
            let mut ids = BTreeSet::new();
            for _ in 0..size {
                let packet = r
                    .bytes_limited(49, "NPC")
                    .map_err(|e| e.to_string())?
                    .to_vec();
                let (id, _) = WorldSim::npc_packet_identity(&packet)?;
                if !ids.insert(id) {
                    return Err("duplicate party packet".into());
                }
                packets.push(packet);
            }
            out.pending += size;
            out.waiting.push_back(Ticket {
                faction,
                objective,
                goal,
                identities,
                previous,
                next_ms,
                dst,
                feet,
                packets,
            });
        }
        if v3 {
            let n = r.u32().map_err(|e| e.to_string())?;
            if n > 256 {
                return Err("too many dormant levels".into());
            }
            for _ in 0..n {
                let name = level(&mut r)?;
                if out
                    .dormant
                    .insert(name, residents::Dormant::read(&mut r)?)
                    .is_some()
                {
                    return Err("duplicate dormant level".into());
                }
            }
        }
        if v4 {
            out.politics = politics::Politics::read(&mut r)?;
        }
        if !r.is_empty() {
            return Err("trailing NPC archive bytes".into());
        }
        Ok(out)
    }
    fn depart(
        &mut self,
        rt: &mut SimRuntime,
        i: usize,
        d: &Destination,
        sites: &crate::territory::Sites,
    ) -> Result<(), String> {
        if !self.gate.permits(&rt.level, &d.level, "npc", rt.ticks()) {
            return Err("NPC transition denied".into());
        }
        let size = rt.sim.party_size(i)?;
        if size > 16 || size == 0 || self.aliases.len() + self.pending + size > LIMIT {
            return Err("NPC queue full".into());
        }
        let faction = self.politics.local(rt, i);
        let packets = rt.sim.export_party(i)?;
        let mut identities = Vec::with_capacity(packets.len());
        for packet in &packets {
            let (id, generation) = WorldSim::npc_packet_identity(packet).expect("fresh export");
            let slot = Actor(rt.level.clone(), id, generation);
            self.politics.remove(&slot);
            identities.push(self.unbind(slot));
        }
        self.pending += identities.len();
        log::info!("NPC departed {:?} {} -> {}", identities, rt.level, d.level);
        let mut msg = Ticket {
            faction,
            objective: None,
            goal: None,
            identities,
            previous: rt.level.clone(),
            next_ms: now(rt).saturating_add(DWELL_MS),
            dst: d.level.clone(),
            feet: d.position,
            packets,
        };
        self.politics.assign(&mut msg, sites);
        self.waiting.push_back(msg);
        Ok(())
    }
    pub fn send(
        &mut self,
        rt: &mut SimRuntime,
        t: &Tracker,
        i: usize,
        dst: &str,
        store: &mut SaveStore,
    ) -> Result<(), String> {
        self.depart(rt, i, t.link(dst).ok_or("no linked NPC destination")?, &t.4)?;
        self.publish(store);
        Ok(())
    }
    pub fn step(
        &mut self,
        rt: &mut SimRuntime,
        t: &Tracker,
        store: &mut SaveStore,
        locked: Option<&str>,
    ) {
        let tick = rt.ticks();
        if self.last == Some(tick) {
            return;
        }
        let retry = self.last.is_none() || self.last.unwrap() / 60 != tick / 60;
        self.last = Some(tick);
        let mut dirty = false;
        let count = rt.sim.agent_count();
        self.previous.resize(count, None);
        if retry {
            dirty |= self.politics.update(rt, &t.4, &self.waiting, now(rt));
        }
        if retry && (!self.waiting.is_empty() || !self.dormant.is_empty()) {
            let time = now(rt);
            let front = self.front(time);
            let mut views = BTreeMap::new();
            for f in self.due_factions(time) {
                views.entry(f.clone()).or_insert_with(|| {
                    self.politics
                        .strategic_front(&self.waiting, &t.4, t.3.level_names(), &f)
                });
            }
            dirty |= self.release(t, time, locked, &front, &views, tick);
            let mut attempts = 0;
            // Rotate the prefix so occupied markers cannot starve the rest.
            for _ in 0..self.waiting.len().min(512) {
                let mut msg = self.waiting.pop_front().unwrap();
                if msg.dst == rt.level {
                    if attempts == 8 {
                        self.waiting.push_front(msg);
                        break;
                    }
                    attempts += 1;
                    if let Ok(slots) = rt.sim.import_party(&msg.packets, msg.feet) {
                        self.pending -= msg.identities.len();
                        for (i, identity) in slots.into_iter().zip(msg.identities) {
                            let (id, generation) = rt.sim.agent_identity(i).unwrap();
                            log::info!(
                                "NPC arrived {:?} -> {} slot={id} generation={generation}",
                                identity,
                                rt.level
                            );
                            self.politics.bind(
                                Actor(rt.level.clone(), id, generation),
                                &msg.faction,
                                msg.feet,
                            );
                            self.bind(Actor(rt.level.clone(), id, generation), identity);
                            self.previous[i] =
                                Some((generation, Vec3::ZERO, tick.saturating_add(180)));
                        }
                        dirty = true;
                        continue;
                    }
                    // An occupied target must not redirect a waiting party.
                    if msg.next_ms != 0 {
                        msg.next_ms = 0;
                        dirty = true;
                    }
                } else if msg.next_ms == 0 {
                    msg.next_ms = time.saturating_add(DWELL_MS);
                    dirty = true;
                } else if time >= msg.next_ms {
                    if msg.advance(
                        &t.3,
                        views.get(&msg.faction).unwrap_or(&front),
                        &rt.level,
                        time,
                        &self.gate,
                        tick,
                    ) {
                        self.politics.assign(&mut msg, &t.4);
                    }
                    dirty = true;
                }
                self.waiting.push_back(msg);
            }
        }
        for _ in 0..count.min(2048) {
            let i = self.cursor;
            self.cursor = (i + 1) % count;
            let Some(p) = rt.sim.agent_position(i) else {
                self.previous[i] = None;
                continue;
            };
            let pos = Vec3::new(p.x, p.y, p.z);
            let Some((_, generation)) = rt.sim.agent_identity(i) else {
                continue;
            };
            let until = self.previous[i]
                .filter(|(g, _, _)| *g == generation)
                .map_or(0, |v| v.2);
            let prior = self.previous[i].replace((generation, pos, until));
            if tick < until {
                continue;
            }
            if let Some((old, from, _)) = prior {
                if old == generation && from != pos {
                    if let Some(d) = t.npc_crossing(from, pos) {
                        if self.depart(rt, i, d, &t.4).is_ok() {
                            dirty = true;
                            self.previous[i] = None;
                        }
                    }
                }
            }
        }
        if dirty {
            self.publish(store)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quest_actor_follows_destination_slot_and_restores_from_archive() {
        let mut traffic = Traffic::default();
        let actor = Actor("factory".into(), 1, 3);
        assert_eq!(traffic.local_quest_actor("factory", (1, 3), "factory"), Some((1, 3)));
        assert_eq!(traffic.local_quest_actor("factory", (1, 3), "bunker"), None);
        let arrival = Actor("bunker".into(), 7, 2);
        traffic.bind(arrival.clone(), actor.clone());
        let mut traffic = Traffic::decode(&traffic.encode()).unwrap();
        assert_eq!(traffic.local_quest_actor("factory", (1, 3), "factory"), None);
        assert_eq!(traffic.local_quest_actor("factory", (1, 3), "bunker"), Some((7, 2)));
        assert_eq!(traffic.local_quest_actor("bunker", (7, 2), "bunker"), None);
        assert_eq!(traffic.quest_destination("factory", (1, 3)), Some("bunker"));
        assert_eq!(traffic.quest_destination("factory", (1, 4)), None);
        assert_eq!(traffic.quest_actor_origin("bunker", (7, 2)), ("factory", (1, 3)));
        assert_eq!(traffic.quest_actor_origin("bunker", (7, 3)), ("bunker", (7, 3)));
        assert_eq!(traffic.unbind(arrival), actor);
        assert_eq!(traffic.quest_destination("factory", (1, 3)), None);
        assert_eq!(traffic.local_quest_actor("factory", (1, 3), "bunker"), None);
    }

    #[test]
    fn migration_roundtrip_rejects_duplicate_and_truncated_identities() {
        let mut traffic = Traffic::default();
        let id = Actor("source".into(), 1, 1);
        traffic
            .aliases
            .insert(Actor("target".into(), 3, 2), id.clone());
        let mut bytes = traffic.encode();
        assert_eq!(Traffic::decode(&bytes).unwrap().aliases, traffic.aliases);
        bytes.pop();
        assert!(Traffic::decode(&bytes).is_err());
        traffic.aliases.insert(Actor("other".into(), 5, 1), id);
        assert!(Traffic::decode(&traffic.encode()).is_err());
    }

    #[test]
    fn legacy_ticket_upgrades_and_duplicate_members_fail() {
        let mut packet = [0u8; 48];
        packet[..4].copy_from_slice(b"NPC1");
        packet[8..12].copy_from_slice(&1u32.to_le_bytes());
        packet[12..16].copy_from_slice(&90f32.to_le_bytes());
        let mut w = Writer::new();
        w.raw(b"NPC1");
        w.u32(0);
        w.u32(1);
        Actor("a".into(), 0, 1).write(&mut w);
        w.str("b");
        for _ in 0..3 {
            w.f32(0.);
        }
        w.bytes(&packet);
        let mut t = Traffic::decode(&w.into_vec()).unwrap();
        assert_eq!(t.pending, 1);
        let msg = &mut t.waiting[0];
        msg.next_ms = 123;
        msg.identities.push(Actor("a".into(), 2, 1));
        msg.packets.push(packet.to_vec());
        assert!(Traffic::decode(&t.encode()).is_err());
        t.waiting[0].packets[1][4] = 2;
        t.waiting[0].packets[1][..4].copy_from_slice(b"NPC2");
        t.waiting[0].packets[1].push(4);
        let t = Traffic::decode(&t.encode()).unwrap();
        assert_eq!(t.pending, 2);
        assert_eq!(t.waiting[0].packets[1][48], 4);
        assert_eq!(t.waiting[0].next_ms, 123);
        assert_eq!(t.waiting[0].previous, "a");
    }
}
