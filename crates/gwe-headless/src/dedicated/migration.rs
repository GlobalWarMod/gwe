//! A trusted, campaign-specific local mailbox between two dedicated processes.
//! Append-only campaign journal, never accepting packets from clients.
use super::*;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

pub(super) struct Link {
    dir: PathBuf,
    routes: Vec<Route>,
    policy: crate::travel_policy::Policy,
    next: Instant,
    send_after: Instant,
    cursor: usize,
    lane: usize,
    seq: u64,
    _leases: Vec<File>,
}

struct Route {
    from: String,
    to: String,
    source: bool,
    feet: [f32; 3],
    edge: u32,
}

const CURSOR: &str = "SquadJournal";
fn routes(raw: &str) -> Result<Vec<(String, String)>, String> {
    let mut list = Vec::new();
    for pair in raw.split(',') {
        let (a, b) = pair.trim().split_once('>').ok_or("expected from>to")?;
        let (a, b) = (a.trim(), b.trim());
        if a.is_empty() || b.is_empty() || b.contains('>') || a == b || list.len() >= 256 {
            return Err("invalid squad route".into());
        }
        let item = (a.to_owned(), b.to_owned());
        if list.contains(&item) {
            return Err("duplicate squad route".into());
        }
        list.push(item);
    }
    Ok(list)
}

fn record(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("{seq:020}.squad"))
}
fn publish(dir: &Path, seq: u64, data: &[u8]) -> Result<(), String> {
    let dest = record(dir, seq);
    if dest.try_exists().map_err(io)? {
        return Err("duplicate migration sequence".into());
    }
    let stage = dir.join("writing");
    let mut f = File::create(&stage).map_err(io)?;
    f.write_all(data).map_err(io)?;
    f.sync_all().map_err(io)?;
    drop(f);
    fs::rename(stage, dest).map_err(io)
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}
// SQD1 has fixed-width NPC1 records. SQD2 prefixes each member's
// payload with its length so legacy and ranked NPCs can travel together.
const MAX_RECORD: usize = 12 + 16 * (1 + 49);

fn encode(edge: u32, party: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    if !(2..=16).contains(&party.len()) {
        return Err("invalid migration count".into());
    }
    let ranked = party.iter().any(|packet| packet.len() != 48);
    let mut b = if ranked { b"SQD2" } else { b"SQD1" }.to_vec();
    b.extend(edge.to_le_bytes());
    for p in party {
        WorldSim::validate_npc_packet(p)?;
        if ranked {
            b.push(p.len() as u8);
        }
        b.extend(p);
    }
    b.extend(gwe_save::crc32(&b).to_le_bytes());
    Ok(b)
}
fn decode(edge: u32, b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if !(108..=MAX_RECORD).contains(&b.len())
        || b[4..8] != edge.to_le_bytes()
        || b[b.len() - 4..] != gwe_save::crc32(&b[..b.len() - 4]).to_le_bytes()
    {
        return Err("invalid migration packet".into());
    }
    let framed = match &b[..4] {
        b"SQD1" => false,
        b"SQD2" => true,
        _ => return Err("unknown squad journal version".into()),
    };
    let mut ids = std::collections::BTreeSet::new();
    let mut payload = &b[8..b.len() - 4];
    let mut party = Vec::new();
    while !payload.is_empty() {
        let size = if framed {
            let size = payload[0] as usize;
            payload = &payload[1..];
            size
        } else {
            48
        };
        if !matches!(size, 48 | 49) || payload.len() < size || party.len() == 16 {
            return Err("invalid migration member boundary".into());
        }
        let (packet, rest) = payload.split_at(size);
        if !ids.insert(WorldSim::npc_packet_identity(packet)?.0) {
            return Err("duplicate member".into());
        }
        party.push(packet.to_vec());
        payload = rest;
    }
    if party.len() < 2 {
        return Err("invalid migration count".into());
    }
    Ok(party)
}
impl Link {
    pub(super) fn open(root: &str, level: &str, conflict: bool) -> Result<Option<Self>, String> {
        let Some(dir) = std::env::var_os("GWE_SQUAD_DIR") else {
            return Ok(None);
        };
        let dir = PathBuf::from(dir);
        if conflict || !dir.is_absolute() {
            return Err("squad route requires an absolute directory and fixed servers".into());
        }
        let raw = std::env::var("GWE_SQUAD_ROUTES")
            .or_else(|_| {
                let from = std::env::var("GWE_SQUAD_FROM")?;
                std::env::var("GWE_SQUAD_TO").map(|to| format!("{from}>{to}"))
            })
            .map_err(|_| "missing squad routes")?;
        let mut links = Vec::new();
        let mut leases = Vec::new();
        let path = Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) =
            gwe_alife::GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
        let spawn = gwe_alife::SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
        for (from, to) in routes(&raw)? {
            if level != from && level != to {
                continue;
            }
            let source = level == from;
            let start = graph.level_by_name(&from).ok_or("unknown source")?.id;
            let gate = spawn
                .transitions
                .iter()
                .find(|t| {
                    t.level == to
                        && t.position.iter().all(|v| v.is_finite())
                        && t.validate_graph(&graph)
                            .is_ok_and(|(a, b)| a == start && a != b)
                })
                .ok_or("no squad route")?;

            let dir = dir.join(format!("edge-{}", gate.spawn_id));
            fs::create_dir_all(&dir).map_err(io)?;
            let lease = File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(dir.join(if source { "sender" } else { "receiver" }))
                .map_err(io)?;
            lease
                .try_lock()
                .map_err(|e| format!("squad endpoint busy: {e}"))?;
            if dir.join("claim").exists() || dir.join("packet").exists() {
                return Err("resolve legacy squad packets before journal migration".into());
            }
            leases.push(lease);
            links.push(Route {
                from,
                to,
                source,
                feet: gate.position,
                edge: gate.spawn_id,
            });
        }
        if links.is_empty() {
            return Err("wrong squad endpoint".into());
        }
        Ok(Some(Self {
            dir,
            routes: links,
            policy: crate::travel_policy::Policy::load(root)?,
            next: Instant::now() + Duration::from_secs(2),
            send_after: Instant::now(),
            cursor: 0,
            lane: 0,
            seq: 0,
            _leases: leases,
        }))
    }
    pub(super) fn seed(&self, sim: &mut WorldSim) -> Result<(), String> {
        sim.reserve_travel_slots(32)?;
        if self.routes.iter().any(|r| r.source) {
            if let Ok(seed) = std::env::var("GWE_SQUAD_SEED") {
                let ids = seed
                    .split(',')
                    .map(|s| s.parse::<usize>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| "invalid GWE_SQUAD_SEED")?;
                sim.form_travel_party(&ids)?;
            }
        }
        Ok(())
    }
    // The local checkpoint and its high-water mark are serialized together.
    // Replaying both ends in the same journal order handles A -> B -> C.
    pub(super) fn restore(
        &mut self,
        sim: &mut WorldSim,
        sections: &mut Vec<Section>,
    ) -> Result<(), String> {
        if let Some(section) = sections.iter().find(|s| s.name == CURSOR) {
            if section.version != 1 {
                return Err("unsupported squad journal".into());
            }
            self.seq = u64::from_le_bytes(
                section
                    .bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| "invalid squad cursor")?,
            );
            if self.seq > 0 && !record(&self.dir, self.seq).try_exists().map_err(io)? {
                return Err("missing squad journal for save".into());
            }
        } else {
            sections.push(Section::new(CURSOR.to_owned(), 1, vec![0; 8]));
        }
        self.replay(sim, sections)
    }
    fn advance(&mut self, seq: u64, sections: &mut [Section]) {
        self.seq = seq;
        sections
            .iter_mut()
            .find(|s| s.name == CURSOR)
            .unwrap()
            .bytes
            .copy_from_slice(&seq.to_le_bytes());
    }
    fn replay(&mut self, sim: &mut WorldSim, sections: &mut [Section]) -> Result<(), String> {
        loop {
            let seq = self
                .seq
                .checked_add(1)
                .ok_or("migration sequence overflow")?;
            let mut f = match File::open(record(&self.dir, seq)) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(io(e)),
            };
            let mut data = Vec::new();
            (&mut f).take(MAX_RECORD as u64 + 1).read_to_end(&mut data).map_err(io)?;
            let edge = u32::from_le_bytes(
                data.get(4..8)
                    .ok_or("truncated squad journal")?
                    .try_into()
                    .unwrap(),
            );
            let party = decode(edge, &data)?;
            if let Some(r) = self.routes.iter().find(|r| r.edge == edge) {
                if r.source {
                    let ids = party
                        .iter()
                        .map(|p| WorldSim::npc_packet_identity(p))
                        .collect::<Result<Vec<_>, _>>()?;
                    sim.remove_departed(&ids)?;
                    emit(&format!(
                        "dedicated: squad departure recovered {} seq={seq}",
                        r.to
                    ));
                } else {
                    let ids = sim.import_party(&party, r.feet)?;
                    emit(&format!(
                        "dedicated: squad arrived {} members={} seq={seq}",
                        r.to,
                        ids.len()
                    ));
                }
            }
            self.advance(seq, sections);
        }
    }

    pub(super) fn poll(
        &mut self,
        sim: &mut WorldSim,
        sections: &mut [Section],
    ) -> Result<(), String> {
        if Instant::now() < self.next {
            return Ok(());
        }
        self.next = Instant::now() + Duration::from_millis(500);
        let lock = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join("writer"))
            .map_err(io)?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
        self.replay(sim, sections)?;
        // Advertise capacity only after applying every committed event.
        for r in self.routes.iter().filter(|r| !r.source) {
            let ready = self.dir.join(format!("ready-{}", r.edge));
            let capacity = self
                .dir
                .join(format!("capacity-{:08x}", gwe_save::crc32(r.to.as_bytes())));
            if sim.has_party_capacity() && self.policy.check(&r.from, &r.to, "npc", sim.tick)? {
                File::create(capacity).map_err(io)?;
                File::create(ready).map_err(io)?;
            } else if ready.try_exists().map_err(io)? {
                fs::remove_file(ready).map_err(io)?;
            }
        }
        if Instant::now() < self.send_after {
            return Ok(());
        }
        for offset in 0..self.routes.len() {
            let i = (self.lane + offset) % self.routes.len();
            let r = &self.routes[i];
            if !r.source {
                continue;
            }
            let ready = self.dir.join(format!("ready-{}", r.edge));
            let capacity = self
                .dir
                .join(format!("capacity-{:08x}", gwe_save::crc32(r.to.as_bytes())));
            if !capacity.try_exists().map_err(io)?
                || !ready
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|v| v < Duration::from_secs(2)))
                || !self.policy.check(&r.from, &r.to, "npc", sim.tick)?
            {
                continue;
            }
            let Some(party) = sim.next_migrant_party(&mut self.cursor) else {
                return Ok(());
            };
            let ids = party
                .iter()
                .map(|p| WorldSim::npc_packet_identity(p))
                .collect::<Result<Vec<_>, _>>()?;
            let seq = self
                .seq
                .checked_add(1)
                .ok_or("migration sequence overflow")?;
            let data = encode(r.edge, &party)?;
            fs::remove_file(capacity).map_err(io)?;
            fs::remove_file(ready).map_err(io)?;
            publish(&self.dir, seq, &data)?;
            sim.remove_departed(&ids).expect("fresh complete party");
            emit(&format!(
                "dedicated: squad sent {} members={} seq={seq}",
                r.to,
                ids.len()
            ));
            self.advance(seq, sections);
            self.lane = (i + 1) % self.routes.len();
            self.send_after = Instant::now() + Duration::from_secs(15);
            break;
        }
        Ok(())
    }
}
#[test]
fn travel_squad_routes_and_crash_boundary() {
    assert_eq!(routes("a>b, b>c,c>a").unwrap().len(), 3);
    for bad in ["a>a", "a>b,a>b", "a>b>c", "a>", ""] {
        assert!(routes(bad).is_err());
    }
    let dir = std::env::temp_dir().join(format!(
        "gwe-squad-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("writing"), b"interrupted").unwrap();
    assert!(!record(&dir, 1).exists());
    publish(&dir, 1, b"committed").unwrap();
    assert!(publish(&dir, 1, b"duplicate").is_err());
    assert_eq!(fs::read(record(&dir, 1)).unwrap(), b"committed");
    fs::remove_file(record(&dir, 1)).unwrap();
    fs::remove_dir(dir).unwrap();
}
#[test]
fn travel_squad_packet_checks_members_route_and_damage() {
    let mut p = vec![0; 48];
    p[..4].copy_from_slice(b"NPC1");
    p[8] = 1;
    p[12..16].copy_from_slice(&65f32.to_le_bytes());
    let mut q = p.clone();
    q[4] = 1;
    let mut veteran = q.clone();
    veteran[..4].copy_from_slice(b"NPC2");
    veteran.push(4);
    let mixed = [p.clone(), veteran.clone()];
    let mut encoded = encode(9, &mixed).unwrap();
    assert_eq!(&encoded[..4], b"SQD2");
    assert_eq!(decode(9, &encoded).unwrap(), mixed);
    encoded[8] = 50;
    let end = encoded.len() - 4;
    let crc = gwe_save::crc32(&encoded[..end]);
    encoded[end..].copy_from_slice(&crc.to_le_bytes());
    assert!(decode(9, &encoded).is_err());
    let full: Vec<_> = (0..16).map(|id| {
        let mut member = veteran.clone();
        member[4] = id;
        member
    }).collect();
    let bytes = encode(9, &full).unwrap();
    assert_eq!(bytes.len(), MAX_RECORD);
    assert_eq!(decode(9, &bytes).unwrap(), full);
    let mut b = encode(9, &[p.clone(), q]).unwrap();
    assert_eq!(&b[..4], b"SQD1");
    assert_eq!(decode(9, &b).unwrap().len(), 2);
    assert!(decode(8, &b).is_err());
    b[12] ^= 1;
    assert!(decode(9, &b).is_err());
    assert!(decode(9, &encode(9, &[p.clone(), p]).unwrap()).is_err());
}
