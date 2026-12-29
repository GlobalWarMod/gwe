//! A trusted, campaign-specific local mailbox between two dedicated processes.
//! One outstanding group per directed route. Never accept packets from clients.
use super::*;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

pub(super) struct Link {
    dir: PathBuf,
    from: String,
    to: String,
    source: bool,
    feet: [f32; 3],
    edge: u32,
    policy: crate::travel_policy::Policy,
    next: Instant,
    cursor: usize,
    _lease: File,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}
fn encode(edge: u32, party: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    if !(2..=16).contains(&party.len()) {
        return Err("invalid migration count".into());
    }
    let mut b = b"SQD1".to_vec();
    b.extend(edge.to_le_bytes());
    for p in party {
        WorldSim::validate_npc_packet(p)?;
        b.extend(p);
    }
    b.extend(gwe_save::crc32(&b).to_le_bytes());
    Ok(b)
}
fn decode(edge: u32, b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if b.len() < 108
        || b.len() > 780
        || (b.len() - 12) % 48 != 0
        || &b[..4] != b"SQD1"
        || b[4..8] != edge.to_le_bytes()
        || b[b.len() - 4..] != gwe_save::crc32(&b[..b.len() - 4]).to_le_bytes()
    {
        return Err("invalid migration packet".into());
    }
    let mut ids = std::collections::BTreeSet::new();
    b[8..b.len() - 4]
        .chunks_exact(48)
        .map(|p| {
            if !ids.insert(WorldSim::npc_packet_identity(p)?.0) {
                return Err("duplicate member".into());
            }
            Ok(p.to_vec())
        })
        .collect()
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
        let from = std::env::var("GWE_SQUAD_FROM").map_err(|_| "missing GWE_SQUAD_FROM")?;
        let to = std::env::var("GWE_SQUAD_TO").map_err(|_| "missing GWE_SQUAD_TO")?;
        if from == to || (level != from && level != to) {
            return Err("wrong squad endpoint".into());
        }
        let source = level == from;
        let path = Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) =
            gwe_alife::GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
        let spawn = gwe_alife::SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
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
        if dir.join("claim").exists() {
            return Err("unresolved squad claim, inspect campaign before restart".into());
        }
        Ok(Some(Self {
            dir,
            from,
            to,
            source,
            feet: gate.position,
            edge: gate.spawn_id,
            policy: crate::travel_policy::Policy::load(root)?,
            next: Instant::now() + Duration::from_secs(2),
            cursor: 0,
            _lease: lease,
        }))
    }
    pub(super) fn seed(&self, sim: &mut WorldSim) -> Result<(), String> {
        sim.reserve_travel_slots(32)?;
        if self.source {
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
    pub(super) fn poll(&mut self, sim: &mut WorldSim) -> Result<(), String> {
        if Instant::now() < self.next {
            return Ok(());
        }
        self.next = Instant::now() + Duration::from_millis(500);
        let ready = self.dir.join("ready");
        let packet = self.dir.join("packet");
        let claim = self.dir.join("claim");
        let allowed = self.policy.check(&self.from, &self.to, "npc", sim.tick)?;
        if !self.source {
            if !allowed || packet.exists() {
                if ready.exists() {
                    fs::remove_file(&ready).map_err(io)?;
                }
                if !allowed || !packet.exists() {
                    return Ok(());
                }
                let mut b = Vec::new();
                File::open(&packet)
                    .map_err(io)?
                    .take(781)
                    .read_to_end(&mut b)
                    .map_err(io)?;
                let party = decode(self.edge, &b)?;
                fs::rename(&packet, &claim).map_err(io)?;
                match sim.import_party(&party, self.feet) {
                    Ok(ids) => {
                        emit(&format!(
                            "dedicated: squad arrived {} members={}",
                            self.to,
                            ids.len()
                        ));
                        fs::remove_file(claim).map_err(io)?;
                    }
                    Err(e) => {
                        fs::rename(claim, packet).map_err(io)?;
                        log::warn!("squad arrival deferred: {e}");
                    }
                }
            } else if sim.has_party_capacity() {
                File::create(ready).map_err(io)?;
            }
            return Ok(());
        }
        if !allowed
            || packet.exists()
            || claim.exists()
            || !ready
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|v| v < Duration::from_secs(2)))
        {
            return Ok(());
        }
        let Some(party) = sim.next_migrant_party(&mut self.cursor) else {
            return Ok(());
        };
        let ids = party
            .iter()
            .map(|p| WorldSim::npc_packet_identity(p))
            .collect::<Result<Vec<_>, _>>()?;
        let data = encode(self.edge, &party)?;
        let stage = self.dir.join("stage");
        {
            let mut f = File::create(&stage).map_err(io)?;
            f.write_all(&data).map_err(io)?;
            f.sync_data().map_err(io)?;
        }
        // All validation and fallible writes precede ownership transfer. No sim tick
        // or checkpoint can interleave the publish and local removal.
        fs::rename(stage, packet).map_err(io)?;
        sim.remove_departed(&ids).expect("fresh complete party");
        emit(&format!(
            "dedicated: squad sent {} members={}",
            self.to,
            ids.len()
        ));
        self.next = Instant::now() + Duration::from_secs(15);
        Ok(())
    }
}
#[test]
fn travel_squad_packet_checks_members_route_and_damage() {
    let mut p = vec![0; 48];
    p[..4].copy_from_slice(b"NPC1");
    p[8] = 1;
    p[12..16].copy_from_slice(&65f32.to_le_bytes());
    let mut q = p.clone();
    q[4] = 1;
    let mut b = encode(9, &[p.clone(), q]).unwrap();
    assert_eq!(decode(9, &b).unwrap().len(), 2);
    assert!(decode(8, &b).is_err());
    b[12] ^= 1;
    assert!(decode(9, &b).is_err());
    assert!(decode(9, &encode(9, &[p.clone(), p]).unwrap()).is_err());
}
