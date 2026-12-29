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
pub const RESERVE: usize = 8;
pub const KEY: &str = "__transit";
const LIMIT: usize = 65536;

pub fn configure(cfg: &mut Config) -> Result<(), String> {
    if let Some(slot) = &cfg.load {
        let (level, count) = save_app::startup_level(&cfg.root, slot)?;
        if cfg.level.as_ref().is_some_and(|l| l != &level) {
            return Err("saved level differs from requested level".into());
        }
        cfg.level = Some(level);
        if let Some(n) = count {
            cfg.sim = true;
            cfg.sim_agents = n;
        } else if cfg.sim {
            return Err("save has no simulation".into());
        }
    } else if cfg.sim {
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
struct Ticket {
    identity: Actor,
    dst: String,
    feet: [f32; 3],
    packet: Vec<u8>,
}
#[derive(Default)]
pub struct Traffic {
    aliases: BTreeMap<Actor, Actor>,
    waiting: VecDeque<Ticket>,
    previous: Vec<Option<(u32, Vec3, u64)>>,
    cursor: usize,
    last: Option<u64>,
}
impl Traffic {
    pub fn load(store: &SaveStore) -> Self {
        let result = store
            .atlas()
            .get(KEY)
            .map(|data| Self::decode(data).expect("validated NPC archive"))
            .unwrap_or_default();
        log::info!(
            "atlas loaded entries={} npc_pending={} migrated={}",
            store.atlas().len(),
            result.waiting.len(),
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
        w.raw(b"NPC1");
        w.u32(self.aliases.len() as u32);
        for (a, id) in &self.aliases {
            a.write(&mut w);
            id.write(&mut w)
        }
        w.u32(self.waiting.len() as u32);
        for t in &self.waiting {
            t.identity.write(&mut w);
            w.str(&t.dst);
            for v in t.feet {
                w.f32(v)
            }
            w.bytes(&t.packet);
        }
        w.into_vec()
    }
    pub fn decode(data: &[u8]) -> Result<Self, String> {
        let mut r = Reader::new(data);
        if r.read_exact(4, "NPC version").map_err(|e| e.to_string())? != b"NPC1" {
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
            if !unique.insert(id.clone()) || out.aliases.insert(slot, id).is_some() {
                return Err("duplicate migrated NPC".into());
            }
        }
        let queued = r.u32().map_err(|e| e.to_string())? as usize;
        if queued > LIMIT - count {
            return Err("NPC queue limit".into());
        }
        for _ in 0..queued {
            let identity = Actor::read(&mut r)?;
            if !unique.insert(identity.clone()) {
                return Err("duplicate in-transit actor".into());
            }
            let dst = level(&mut r)?;
            let mut feet = [0.; 3];
            for v in &mut feet {
                *v = r.f32().map_err(|e| e.to_string())?;
                if !v.is_finite() {
                    return Err("invalid NPC marker".into());
                }
            }
            let packet = r
                .bytes_limited(48, "NPC")
                .map_err(|e| e.to_string())?
                .to_vec();
            WorldSim::validate_npc_packet(&packet)?;
            out.waiting.push_back(Ticket {
                identity,
                dst,
                feet,
                packet,
            });
        }
        if !r.is_empty() {
            return Err("trailing NPC archive bytes".into());
        }
        Ok(out)
    }
    fn depart(&mut self, rt: &mut SimRuntime, i: usize, d: &Destination) -> Result<(), String> {
        let packet = rt.sim.export_npc(i)?;
        let (id, generation) = WorldSim::npc_packet_identity(&packet)?;
        let slot = Actor(rt.level.clone(), id, generation);
        if !self.aliases.contains_key(&slot) && self.aliases.len() + self.waiting.len() >= LIMIT {
            return Err("NPC queue full".into());
        }
        if !rt.sim.remove_agent(i) {
            return Err("NPC already removed".into());
        }
        let identity = self.aliases.remove(&slot).unwrap_or(slot);
        log::info!("NPC departed {:?} {} -> {}", identity, rt.level, d.level);
        self.waiting.push_back(Ticket {
            identity,
            dst: d.level.clone(),
            feet: d.position,
            packet,
        });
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
        self.depart(rt, i, t.link(dst).ok_or("no linked NPC destination")?)?;
        self.publish(store);
        Ok(())
    }
    pub fn step(&mut self, rt: &mut SimRuntime, t: &Tracker, store: &mut SaveStore) {
        let tick = rt.ticks();
        if self.last == Some(tick) {
            return;
        }
        let retry = self.last.is_none() || self.last.unwrap() / 60 != tick / 60;
        self.last = Some(tick);
        let mut dirty = false;
        let count = rt.sim.agent_count();
        self.previous.resize(count, None);
        if retry && !self.waiting.is_empty() {
            let mut attempts = 0;
            for _ in 0..self.waiting.len() {
                let msg = self.waiting.pop_front().unwrap();
                if msg.dst == rt.level && attempts < 8 {
                    attempts += 1;
                    if let Ok(i) = rt.sim.import_npc(&msg.packet, msg.feet) {
                        let (id, generation) = rt.sim.agent_identity(i).unwrap();
                        log::info!(
                            "NPC arrived {:?} -> {} slot={id} generation={generation}",
                            msg.identity,
                            rt.level
                        );
                        self.aliases
                            .insert(Actor(rt.level.clone(), id, generation), msg.identity);
                        // Suppress the reverse trigger near the arrival marker for three seconds.
                        self.previous[i] = Some((generation, Vec3::ZERO, tick.saturating_add(180)));
                        dirty = true;
                        continue;
                    }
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
                        if self.depart(rt, i, d).is_ok() {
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
}
