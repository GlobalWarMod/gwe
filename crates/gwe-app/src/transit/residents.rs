use super::*;
use crate::offline_routes::{Front, Routes};

pub(crate) struct PreparedResidents {
    level: String,
    dormant: Dormant,
    membership: politics::FrozenMembership,
}

#[derive(Default)]
pub(super) struct Dormant {
    due: u64,
    parties: VecDeque<Vec<Vec<u8>>>,
    gone: Vec<(u32, u32)>,
}
impl Dormant {
    pub(super) fn write(&self, w: &mut Writer) {
        w.u64(self.due);
        w.u32(self.gone.len() as u32);
        for &(id, generation) in &self.gone {
            w.u32(id);
            w.u32(generation);
        }
        w.u32(self.parties.len() as u32);
        for group in &self.parties {
            w.u32(group.len() as u32);
            for p in group {
                w.bytes(p);
            }
        }
    }
    pub(super) fn read(r: &mut Reader) -> Result<Self, String> {
        let mut d = Self {
            due: r.u64().map_err(|e| e.to_string())?,
            ..Default::default()
        };
        let mut slots = BTreeSet::new();
        let n = r.u32().map_err(|e| e.to_string())? as usize;
        if n > MAX_SIM_AGENTS {
            return Err("invalid departure count".into());
        }
        for _ in 0..n {
            let id = r.u32().map_err(|e| e.to_string())?;
            let g = r.u32().map_err(|e| e.to_string())?;
            if !slots.insert(id) || id as usize >= MAX_SIM_AGENTS || g == 0 {
                return Err("invalid departure".into());
            }
            d.gone.push((id, g));
        }
        let count = r.u32().map_err(|e| e.to_string())? as usize;
        if count > MAX_SIM_AGENTS {
            return Err("invalid resident count".into());
        }
        for _ in 0..count {
            let size = r.u32().map_err(|e| e.to_string())? as usize;
            if !(1..=16).contains(&size) {
                return Err("invalid resident party".into());
            }
            let mut group = Vec::with_capacity(size);
            for _ in 0..size {
                let p = r.bytes_limited(49, "resident").map_err(|e| e.to_string())?;
                let (id, _) = WorldSim::npc_packet_identity(p)?;
                if id as usize >= MAX_SIM_AGENTS
                    || !slots.insert(id)
                    || slots.len() > MAX_SIM_AGENTS
                {
                    return Err("invalid resident slot".into());
                }
                group.push(p.to_vec());
            }
            d.parties.push_back(group);
        }
        Ok(d)
    }
}
fn team(bytes: &[u8]) -> usize {
    WorldSim::npc_packet_identity(bytes)
        .expect("validated packet")
        .0 as usize
        % 2
}
// A local ALife squad can occupy slots of both parities. Count its
// strength once, on the majority side (the initiator breaks ties).
fn side(group: &[Vec<u8>]) -> usize {
    let n = group.iter().map(|p| team(p)).sum::<usize>();
    match (n * 2).cmp(&group.len()) {
        std::cmp::Ordering::Equal => team(&group[0]),
        std::cmp::Ordering::Greater => 1,
        std::cmp::Ordering::Less => 0,
    }
}
impl Ticket {
    pub(super) fn advance(
        &mut self,
        routes: &Routes,
        front: &Front,
        active: &str,
        time: u64,
        gate: &crate::travel_policy::Gate,
        tick: u64,
    ) -> bool {
        let lead = &self.identities[0];
        let seed = ((lead.1 as u64) << 32) ^ lead.2 as u64 ^ self.next_ms;
        self.next_ms = time.saturating_add(DWELL_MS);
        let mut planned = None;
        let next = if self.packets.len() > 1 || !self.faction.is_empty() {
            routes
                .strategic(
                    front,
                    &self.dst,
                    &self.previous,
                    active,
                    if self.faction.is_empty() {
                        side(&self.packets)
                    } else {
                        0
                    },
                    self.packets.len(),
                    seed,
                    self.goal.as_deref(),
                )
                .map(|(dst, feet, goal)| {
                    planned = Some(goal);
                    (dst, feet)
                })
        } else {
            routes.next(&self.dst, &self.previous, active, seed)
        };
        let Some((dst, feet)) = next else {
            return false;
        };
        if !gate.permits(&self.dst, &dst, "npc", tick) {
            return false;
        }
        if planned.is_some() {
            self.goal = planned;
        }
        log::info!(
            "NPC offline {:?} {} -> {} goal={:?}",
            self.identities,
            self.dst,
            dst,
            self.goal
        );
        self.previous = std::mem::replace(&mut self.dst, dst);
        self.feet = feet;
        true
    }
}
impl Traffic {
    pub fn departures(&self, name: &str) -> Vec<(u32, u32)> {
        self.dormant
            .get(name)
            .map(|d| d.gone.clone())
            .unwrap_or_default()
    }
    // Capture the same tick as the world archive. No live session state is
    // mutated until installation succeeds, so cancellation can drop this value.
    pub(crate) fn prepare_residents(source: &SimRuntime) -> PreparedResidents {
        PreparedResidents {
            level: source.level.clone(),
            dormant: Dormant {
                due: now(source).saturating_add(DWELL_MS),
                parties: source.sim.resident_parties(source.sim.agent_count()).into(),
                gone: vec![],
            },
            membership: politics::FrozenMembership::capture(source),
        }
    }

    pub(crate) fn exchanged_prepared(
        &mut self,
        prepared: PreparedResidents,
        destination: &str,
        store: &mut SaveStore,
    ) {
        let PreparedResidents {
            level,
            dormant,
            membership,
        } = prepared;
        self.dormant.remove(destination);
        self.politics.freeze(&level, membership);
        if !dormant.parties.is_empty() {
            log::info!("NPC dormant {} parties={}", level, dormant.parties.len());
            self.dormant.insert(level, dormant);
        }
        self.publish(store);
    }
    pub(super) fn front(&self, time: u64) -> Front {
        if !self
            .dormant
            .values()
            .any(|d| d.due <= time && d.parties.front().is_some_and(|p| p.len() > 1))
            && !self
                .waiting
                .iter()
                .take(512)
                .any(|t| t.next_ms > 0 && t.next_ms <= time && t.packets.len() > 1)
        {
            return Front::default();
        }
        let mut front = Front::default();
        for (name, d) in &self.dormant {
            for group in &d.parties {
                front.add(name, side(group), group.len());
            }
        }
        for t in &self.waiting {
            front.add(&t.dst, side(&t.packets), t.packets.len());
        }
        front
    }
    pub(super) fn due_factions(&self, time: u64) -> BTreeSet<String> {
        let mut factions = BTreeSet::new();
        for (name, d) in &self.dormant {
            if d.due > time {
                continue;
            }
            if let Some(p) = d.parties.front().and_then(|g| g.first()) {
                let (i, g) = WorldSim::npc_packet_identity(p).unwrap();
                let f = self.politics.name(&Actor(name.clone(), i, g));
                if !f.is_empty() {
                    factions.insert(f.to_owned());
                }
            }
        }
        for t in self.waiting.iter().take(512) {
            if t.next_ms != 0 && t.next_ms <= time && !t.faction.is_empty() {
                factions.insert(t.faction.clone());
            }
        }
        factions
    }
    pub(super) fn release(
        &mut self,
        tracker: &Tracker,
        time: u64,
        locked: Option<&str>,
        front: &Front,
        views: &BTreeMap<String, Front>,
        tick: u64,
    ) -> bool {
        let mut dirty = false;
        for (name, d) in &mut self.dormant {
            if locked == Some(name.as_str()) || d.due > time || d.parties.is_empty() {
                continue;
            }
            let packets = d.parties.pop_front().unwrap();
            let deadline = d.due;
            d.due = time.saturating_add(DWELL_MS);
            dirty = true;
            if self.pending + self.aliases.len() + packets.len() > LIMIT {
                d.parties.push_front(packets);
                continue;
            }
            let slots: Vec<_> = packets
                .iter()
                .map(|p| {
                    let (i, g) = WorldSim::npc_packet_identity(p).unwrap();
                    Actor(name.clone(), i, g)
                })
                .collect();
            let identities = slots
                .iter()
                .map(|slot| self.aliases.get(slot).unwrap_or(slot).clone())
                .collect();
            let mut msg = Ticket {
                faction: self.politics.name(&slots[0]).to_owned(),
                objective: None,
                identities,
                previous: String::new(),
                next_ms: deadline,
                dst: name.clone(),
                feet: [0.; 3],
                packets,
                goal: None,
            };
            if !msg.advance(
                &tracker.3,
                views.get(&msg.faction).unwrap_or(front),
                "",
                time,
                &self.gate,
                tick,
            ) {
                d.parties.push_back(msg.packets);
                continue;
            }
            self.politics.assign(&mut msg, &tracker.4);
            for slot in slots {
                self.politics.remove(&slot);
                d.gone.push((slot.1, slot.2));
                if let Some(identity) = self.aliases.remove(&slot) {
                    self.locations.remove(&identity);
                }
            }
            log::info!(
                "NPC frozen departure {} -> {} members={} total_removed={}",
                name,
                msg.dst,
                msg.packets.len(),
                d.gone.len()
            );
            self.pending += msg.packets.len();
            self.waiting.push_back(msg);
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(id: u32) -> Vec<u8> {
        let mut p = vec![0; 48];
        p[..4].copy_from_slice(b"NPC1");
        p[4..8].copy_from_slice(&id.to_le_bytes());
        p[8..12].copy_from_slice(&1u32.to_le_bytes());
        p[12..16].copy_from_slice(&90f32.to_le_bytes());
        p
    }
    #[test]
    fn more_than_eight_groups_keep_their_order_across_save() {
        let mut t = Traffic::default();
        t.dormant.insert(
            "source".into(),
            Dormant {
                due: 123,
                parties: (0..100).map(|id| vec![packet(id)]).collect(),
                gone: vec![],
            },
        );
        let saved = Traffic::decode(&t.encode()).unwrap();
        assert_eq!(saved.dormant["source"].parties, t.dormant["source"].parties);
    }

    #[test]
    fn resident_journal_validates_slots_and_keeps_orders() {
        let mut t = Traffic::default();
        let mut veteran = packet(2);
        veteran[..4].copy_from_slice(b"NPC2");
        veteran.push(4);
        let group = vec![packet(3), veteran, packet(4)];
        assert_eq!(side(&group), 0);
        t.dormant.insert(
            "source".into(),
            Dormant {
                due: 567,
                parties: VecDeque::from([group]),
                gone: vec![(0, 1)],
            },
        );
        t.waiting.push_back(Ticket {
            faction: String::new(),
            objective: None,
            identities: vec![Actor("source".into(), 0, 1)],
            previous: "source".into(),
            next_ms: 99,
            dst: "via".into(),
            feet: [0.; 3],
            packets: vec![packet(0)],
            goal: Some("target".into()),
        });
        let mut t = Traffic::decode(&t.encode()).unwrap();
        assert_eq!(t.departures("source"), [(0, 1)]);
        assert_eq!(t.waiting[0].goal.as_deref(), Some("target"));
        assert_eq!(t.dormant["source"].due, 567);
        t.dormant.get_mut("source").unwrap().gone.push((4, 1));
        assert!(Traffic::decode(&t.encode()).is_err());
    }
}
