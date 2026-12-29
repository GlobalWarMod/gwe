//! Faction membership follows the local slot generation until transfer.
use super::*;
use crate::{
    diplomacy::Diplomacy,
    offline_routes::Front,
    territory::{Presence, Sites, Territory},
};

pub(super) struct FrozenMembership {
    slots: Vec<Option<(u32, u32, Option<[f32; 3]>)>>,
    squads: BTreeMap<Actor, (String, [f32; 3])>,
}

impl FrozenMembership {
    pub(super) fn capture(rt: &SimRuntime) -> Self {
        let sim = &rt.sim;
        let mut squads = BTreeMap::new();
        let slots = (0..sim.agent_count())
            .map(|i| {
                if sim.agent_removed(i) || !sim.agent_alive(i) {
                    return None;
                }
                let (id, generation) = sim.agent_identity(i)?;
                let pos = sim.agent_position(i).map(|p| [p.x, p.y, p.z]);
                if let (Some(faction), Some(p)) = (sim.travel_faction(i), pos) {
                    squads.insert(Actor(rt.level.clone(), id, generation), (faction, p));
                }
                Some((id, generation, pos))
            })
            .collect();
        Self { slots, squads }
    }
}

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
    pub(super) fn freeze(&mut self, level: &str, membership: FrozenMembership) {
        // Keep imported affiliations when the current local squad has none.
        self.members.retain(|a, (_, pos)| {
            if a.0 != level {
                return true;
            }
            let Some(Some((id, generation, location))) = membership.slots.get(a.1 as usize) else {
                return false;
            };
            if (*id, *generation) != (a.1, a.2) {
                return false;
            }
            if let Some(location) = location {
                *pos = *location;
            }
            true
        });
        self.members.extend(membership.squads);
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

#[test]
fn travel_freeze_keeps_imports_and_rejects_reused_slots() {
    let mut politics = Politics::default();
    let actor = |id| Actor("source".into(), id, 1);
    let other = Actor("other".into(), 1, 1);
    for a in [actor(0), actor(1), other.clone()] {
        politics.bind(a, "old", [0.; 3]);
    }
    let fresh = Actor("source".into(), 1, 2);
    politics.freeze(
        "source",
        FrozenMembership {
            slots: vec![Some((0, 1, Some([1.; 3]))), Some((1, 2, Some([2.; 3])))],
            squads: BTreeMap::from([(fresh.clone(), ("new".into(), [2.; 3]))]),
        },
    );
    assert_eq!(politics.members[&actor(0)], ("old".to_owned(), [1.; 3]));
    assert_eq!(politics.name(&actor(1)), "");
    assert_eq!(politics.name(&fresh), "new");
    assert_eq!(politics.members[&other].1, [0.; 3]);
}
