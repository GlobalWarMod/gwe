//! Faction membership follows the local slot generation until transfer.
use super::*;
use crate::{
    diplomacy::Diplomacy,
    offline_routes::Front,
    territory::{Presence, Sites, Territory},
};

#[derive(Default)]
pub(super) struct Politics {
    pub relations: Diplomacy,
    pub territory: Territory,
    // Local live or frozen binding. Transiting groups carry their own affiliation.
    members: BTreeMap<Actor, (String, [f32; 3])>,
}
pub(super) fn faction(r: &mut Reader) -> Result<String, String> {
    let s = r.str_limited(128, "faction").map_err(|e| e.to_string())?;
    if s.chars().any(char::is_control) {
        return Err("invalid faction".into());
    }
    Ok(s.into())
}
impl Politics {
    pub fn write(&self, w: &mut Writer) {
        self.territory.write(w);
        w.u32(self.members.len() as u32);
        for (actor, (name, p)) in &self.members {
            actor.write(w);
            w.str(name);
            for v in p {
                w.f32(*v)
            }
        }
    }
    pub fn read(r: &mut Reader) -> Result<Self, String> {
        let mut x = Self {
            territory: Territory::read(r)?,
            ..Default::default()
        };
        let n = r.u32().map_err(|e| e.to_string())? as usize;
        if n > MAX_SIM_AGENTS * 256 {
            return Err("invalid membership count".into());
        }
        for _ in 0..n {
            let id = Actor::read(r)?;
            let name = faction(r)?;
            let mut p = [0.; 3];
            for v in &mut p {
                *v = r.f32().map_err(|e| e.to_string())?;
            }
            if name.is_empty()
                || !p.iter().all(|v| v.is_finite())
                || x.members.insert(id, (name, p)).is_some()
            {
                return Err("bad faction binding".into());
            }
        }
        Ok(x)
    }
    pub fn remove(&mut self, actor: &Actor) {
        self.members.remove(actor);
    }
    pub fn bind(&mut self, id: Actor, f: &str, pos: [f32; 3]) {
        if !f.is_empty() {
            self.members.insert(id, (f.into(), pos));
        }
    }
    pub fn name(&self, id: &Actor) -> &str {
        self.members.get(id).map_or("", |x| x.0.as_str())
    }
    pub fn local(&self, rt: &SimRuntime, i: usize) -> String {
        rt.sim.travel_faction(i).unwrap_or_else(|| {
            if self.members.is_empty() {
                return String::new();
            }
            rt.sim
                .agent_identity(i)
                .map_or_else(String::new, |(id, g)| {
                    self.name(&Actor(rt.level.clone(), id, g)).to_owned()
                })
        })
    }
    pub fn freeze(&mut self, rt: &SimRuntime) {
        self.members.retain(|a, _| {
            a.0 != rt.level
                || (rt.sim.agent_identity(a.1 as usize) == Some((a.1, a.2))
                    && rt.sim.agent_alive(a.1 as usize)
                    && !rt.sim.agent_removed(a.1 as usize))
        });
        if rt.sim.alife().is_none() && self.members.is_empty() {
            return;
        }
        for i in 0..rt.sim.agent_count() {
            if rt.sim.agent_removed(i) || !rt.sim.agent_alive(i) {
                continue;
            }
            let f = self.local(rt, i);
            if f.is_empty() {
                continue;
            }
            if let (Some((id, g)), Some(p)) = (rt.sim.agent_identity(i), rt.sim.agent_position(i)) {
                self.bind(Actor(rt.level.clone(), id, g), &f, [p.x, p.y, p.z]);
            }
        }
    }
    pub fn update(
        &mut self,
        rt: &SimRuntime,
        sites: &Sites,
        waiting: &VecDeque<Ticket>,
        time: u64,
    ) -> bool {
        let mut presence = Presence::default();
        for (a, (f, p)) in &self.members {
            if a.0 != rt.level {
                presence.add(sites, &a.0, *p, f, 1);
            }
        }
        if rt.sim.alife().is_some() || !self.members.is_empty() {
            for i in 0..rt.sim.agent_count() {
                if rt.sim.agent_removed(i) || !rt.sim.agent_alive(i) {
                    continue;
                }
                let f = self.local(rt, i);
                if f.is_empty() {
                    continue;
                }
                if let Some(p) = rt.sim.agent_position(i) {
                    presence.add(sites, &rt.level, [p.x, p.y, p.z], &f, 1);
                }
            }
        }
        for t in waiting {
            if t.faction.is_empty() || t.dst == rt.level {
                continue;
            }
            if let Some(p) = t.objective {
                presence.add(sites, &t.dst, p, &t.faction, t.packets.len());
            }
        }
        self.territory.update(&presence, &self.relations, time)
    }
    pub fn assign(&self, msg: &mut Ticket, sites: &Sites) {
        msg.objective = if msg.faction.is_empty() {
            None
        } else {
            self.territory
                .target(sites, &msg.dst, &msg.faction, &self.relations)
        };
    }
    pub fn strategic_front(
        &self,
        waiting: &VecDeque<Ticket>,
        sites: &Sites,
        levels: impl Iterator<Item = String>,
        f: &str,
    ) -> Front {
        let mut result = Front::default();
        let mut add = |name: &str, other: &str, n: usize| match self.relations.relation(f, other) {
            1 => result.add(name, 0, n),
            -1 => result.add(name, 1, n),
            _ => {}
        };
        for (id, (other, _)) in &self.members {
            add(&id.0, other, 1);
        }
        for t in waiting {
            add(&t.dst, &t.faction, t.packets.len());
        }
        for name in levels {
            for owner in self.territory.owners(sites, &name) {
                add(&name, owner, 1);
            }
        }
        result
    }
}
