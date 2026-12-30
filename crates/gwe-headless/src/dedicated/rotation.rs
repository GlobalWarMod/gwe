//! Collective campaign travel. Inactive levels remain frozen in optional save sections.
use super::*;
use gwe_alife::{GameGraph, SpawnFile};
use net_app::players::ServerPlayers;
use std::thread::JoinHandle;

struct Prepared {
    arrival: [f32; 3],
    source_check: Option<gwe_sim::sim::RouteFileCheck>,
    sim: WorldSim,
    players: ServerPlayers,
    items: DedicatedItems,
    map: net_app::SessionMap,
    gate: u32,
    frozen: Option<Vec<u8>>,
    deaths: Vec<(u32, u32)>,
}

pub(super) struct Rotation {
    policy: crate::travel_policy::Policy,
    cfg: SimConfig,
    route: std::vec::IntoIter<String>,
    peers: usize,
    job: Option<JoinHandle<Result<Prepared, String>>>,
    ready: Option<Prepared>,
    started: Instant,
    campaign: bool,
    escort: bool,
    next_tick: u64,
}

fn prepare(
    cfg: SimConfig,
    source: String,
    frozen: Option<Section>,
    target: Option<gwe_sim::campaign_clock::CampaignTime>,
    escort: bool,
) -> Result<Prepared, String> {
    let path = Path::new(&cfg.root).join("gamedata/spawns/all.spawn");
    let (graph, _) = GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
    let spawn = SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
    let from = graph.level_by_name(&source).ok_or("unknown source")?.id;
    let edge = spawn
        .transitions
        .iter()
        .find(|t| {
            t.level == cfg.level
                && t.position
                    .iter()
                    .chain(t.angles.iter())
                    .all(|v| v.is_finite())
                && t.validate_graph(&graph)
                    .is_ok_and(|(a, b)| a == from && b != a)
        })
        .ok_or_else(|| format!("no link from {source} to {}", cfg.level))?;
    let gate = edge.spawn_id;
    let pos = edge.position;
    drop(spawn);
    drop(graph);
    let r = &cfg.root;
    let l = &cfg.level;
    let map = net_app::session_map(r, &net_app::WorldMap::ready(l)).map_err(|e| e.to_string())?;
    let mut sim = WorldSim::new(&cfg).map_err(|e| e.to_string())?;
    let mut deaths = Vec::new();
    let frozen = if let Some(section) = frozen {
        let gone = departures(&section)?;
        let (snapshot, loot) = unpack(&section, save::save_fingerprint(map.identity()))?;
        sim.load_snapshot(snapshot)?;
        sim.remove_departed(&gone)?;
        // Catch up the private copy only. A cancelled transfer must leave the
        // archived world intact. The residual streaming time is aligned at commit.
        let debt = sim.offline_ticks_until(target.ok_or("invalid campaign clock")?)?;
        deaths = sim.advance_offline_with_deaths(debt)?;
        emit(&format!(
            "dedicated: offline {} elapsed_ticks={debt}",
            cfg.level
        ));
        net_app::server_save::decode_items_section(loot)?;
        emit(&format!(
            "dedicated: restored frozen {} tick={}",
            cfg.level, sim.tick
        ));
        Some(loot.to_vec())
    } else {
        if escort {
            sim.reserve_travel_slots(32)?;
        }
        None
    };
    let mut players = ServerPlayers::load(
        r,
        l,
        PlayerConfig::from_root(r),
        level_focus(r, l),
        WaterField::default(),
    )
    .map_err(|e| e.to_string())?;
    players.set_travel_focus(pos);
    let (world, warning) = load_level_items(r, l);
    if let Some(w) = warning {
        return Err(w.to_string());
    }
    sim.warm_travel_graph();
    Ok(Prepared {
        arrival: pos,
        source_check: gwe_sim::sim::RouteFileCheck::read(r, &source, || false).ok(),
        sim,
        players,
        items: DedicatedItems { world },
        map,
        gate,
        frozen,
        deaths,
    })
}

impl Rotation {
    pub(super) fn new(
        o: &DedicatedOptions,
        cfg: SimConfig,
        s: &ServerSettings,
    ) -> Result<Option<Self>, String> {
        if o.travel_route.is_empty() {
            return Ok(None);
        }
        if cfg.lua_module.as_deref().is_some_and(|name| name != "gwe_campaign") || o.demo_item {
            return Err("campaign travel excludes custom Lua modules and demo items".into());
        }
        let policy = crate::travel_policy::Policy::load(&cfg.root)?;
        if !(1..=s.max_clients).contains(&o.travel_wait_peers) {
            return Err("invalid travel peer count".into());
        }
        Ok(Some(Self {
            policy,
            cfg,
            route: o.travel_route.clone().into_iter(),
            peers: o.travel_wait_peers,
            job: None,
            ready: None,
            started: Instant::now(),
            escort: !o.travel_squad.is_empty(),
            campaign: o.save.is_some() || o.load.is_some(),
            next_tick: 0,
        }))
    }
    pub(super) fn advance(&mut self, host: &mut DedicatedServer) -> Result<bool, String> {
        let session = &mut host.session;
        if self.ready.is_none() {
            if host.ticks < self.next_tick || session.travel_peer_count() < self.peers {
                return Ok(true);
            }
            if self.job.is_none() {
                self.cfg.level = self.route.next().ok_or("missing route")?;
                self.policy
                    .require_player(&host.level, &self.cfg.level, host.sim.tick)?;
                self.started = Instant::now();
                let cfg = self.cfg.clone();
                let source = host.level.clone();
                let key = format!("Campaign/{}", cfg.level);
                let frozen = host
                    .unknown_sections
                    .iter()
                    .find(|s| self.campaign && s.name == key)
                    .cloned();
                let target = host.sim.campaign_time();
                let escort = self.escort;
                self.job = Some(
                    std::thread::Builder::new()
                        .name("dedicated-prepare".into())
                        .spawn(move || prepare(cfg, source, frozen, target, escort))
                        .map_err(|e| e.to_string())?,
                );
                return Ok(true);
            }
            if !self.job.as_ref().unwrap().is_finished() {
                return Ok(true);
            }
            let mut p = self
                .job
                .take()
                .unwrap()
                .join()
                .map_err(|_| "travel worker panicked")??;
            for peer in session.joined_peers() {
                p.players.add_peer(peer)?;
            }
            session.travel_begin(&self.cfg.level, p.gate)?;
            session.travel_ready(p.map.clone())?;
            self.ready = Some(p);
        }
        if session.travel_target().is_none() {
            return Err("peer rejected transfer or timeout".into());
        }
        if !session.travel_committed() {
            return Ok(true);
        }
        // A time-dependent rule may change while clients prepare the map.
        self.policy
            .require_player(&host.level, &self.cfg.level, host.sim.tick)?;
        let now = Instant::now();
        let mut p = self.ready.take().unwrap();
        let campaign = if self.campaign {
            p.sim.align_travel_clock(&host.sim)?;
            let snapshot = host.sim.append_travel_snapshot(p.source_check.take(), Vec::new(), 0)?;
            p.sim.stage_campaign_from(&host.sim, &snapshot)?;
            let target = format!("Campaign/{}", self.cfg.level);
            let mut section = pack(
                &host.level,
                save::save_fingerprint(&host.identity),
                snapshot,
                session.freeze_travel_items()?,
            )?;
            let items = session.stage_travel_items(p.frozen.as_deref())?;
            if host
                .unknown_sections
                .iter()
                .filter(|s| s.name != target)
                .count()
                + 6
                > gwe_save::MAX_SECTIONS
            {
                return Err("campaign section limit exceeded".into());
            }
            if self.escort
                && self
                    .policy
                    .check(&host.level, &self.cfg.level, "npc", host.sim.tick)?
            {
                let party = host.sim.escort_packets()?;
                if !party.is_empty() {
                    // Only mutate the unpublished destination. Source tombstones
                    // are committed with the archive after the network barrier.
                    let gone = party
                        .iter()
                        .map(|b| WorldSim::npc_packet_identity(b))
                        .collect::<Result<Vec<_>, _>>()?;
                    mark_departures(&mut section, &gone)?;
                    p.sim.import_party(&party, p.arrival)?;
                    emit(&format!(
                        "dedicated: staged escort {} -> {} members={}",
                        host.level,
                        self.cfg.level,
                        party.len()
                    ));
                }
            }
            Some((target, section, items))
        } else {
            None
        };
        #[cfg(test)]
        crash_boundary("prepared");
        session.travel_finish(Some(p.players))?;
        host.identity = p.map.identity().clone();
        host.level = self.cfg.level.clone();
        host.settings.level = host.level.clone();
        if let Some(lan) = host.lan.as_mut() {
            lan.beacon.level = host.level.clone();
            lan.beacon.level_hash = p.map.network_identity().combined_hash();
        }
        let old = std::mem::replace(&mut host.sim, p.sim);
        // The network barrier has succeeded and the player journal is now
        // installed. Never publish deaths from an abandoned preparation.
        if let Some(lua) = host.sim.lua() {
            let shared = lua.api.net().clone();
            session.install_net_shared(shared.clone());
            host.lua_net = Some(shared);
            if !p.deaths.is_empty() {
                let dialogs = lua.api.dialogs();
                dialogs.advance_quest_clock(host.sim.campaign_time().map(|t| {
                    u128::from(t.day) * 86_400_000 + u128::from(t.day_ms)
                }));
                dialogs.observe_quest_actor_deaths(&host.level, &p.deaths);
            }
        }
        session.travel_orders(&host.level, &p.deaths, host.sim.campaign_time().map(|t|
            u128::from(t.day) * 86_400_000 + u128::from(t.day_ms)));
        session.sync_world_clock(host.sim.tick, host.sim.hz);
        session.configure_items(&p.items);
        if let Some((target, section, items)) = campaign {
            session.install_travel_items(items, p.frozen.is_some());
            host.unknown_sections
                .retain(|s| s.name != target && s.name != section.name);
            host.unknown_sections.push(section);
        }
        let _ = std::thread::Builder::new()
            .name("dedicated-retire".into())
            .spawn(move || drop(old));
        emit(&format!(
            "dedicated: travel committed {} install_ms={:.3} total_ms={:.3}",
            host.level,
            now.elapsed().as_secs_f64() * 1000.,
            self.started.elapsed().as_secs_f64() * 1000.
        ));
        #[cfg(test)]
        {
            crash_boundary("installed");
            if std::env::var("GWE_TEST_CRASH_PHASE").as_deref() == Ok("publishing") {
                host.writer.as_ref().unwrap().set_precommit_probe(|| crash_boundary("publishing"));
                host.durable_test_checkpoint();
            }
            if std::env::var("GWE_TEST_CRASH_PHASE").as_deref() == Ok("published") {
                host.durable_test_checkpoint();
                crash_boundary("published");
            }
        }
        self.next_tick = host.ticks + u64::from(host.settings.tick_rate) * 2;
        Ok(self.route.len() > 0)
    }
}

fn pack(level: &str, hash: [u8; 16], mut sim: Vec<u8>, loot: Vec<u8>) -> Result<Section, String> {
    let name = format!("Campaign/{level}");
    if name.len() > gwe_save::MAX_SECTION_NAME_BYTES
        || sim.len() + loot.len() + 20 > gwe_save::MAX_SECTION_BYTES
    {
        return Err("campaign level too large".into());
    }
    let n = sim.len() as u32;
    sim.extend(loot);
    sim.extend(n.to_le_bytes());
    sim.extend(hash);
    Ok(Section::new(name, 1, sim))
}

fn mark_departures(section: &mut Section, gone: &[(u32, u32)]) -> Result<(), String> {
    if !(1..=16).contains(&gone.len())
        || section.bytes.len() + gone.len() * 8 + 1 > gwe_save::MAX_SECTION_BYTES
    {
        return Err("invalid escort size".into());
    }
    for (id, generation) in gone {
        section.bytes.extend(id.to_le_bytes());
        section.bytes.extend(generation.to_le_bytes());
    }
    section.bytes.push(gone.len() as u8);
    section.version = 2;
    Ok(())
}

fn departures(section: &Section) -> Result<Vec<(u32, u32)>, String> {
    if section.version == 1 {
        return Ok(Vec::new());
    }
    let (&count, body) = section.bytes.split_last().ok_or("missing escort count")?;
    if section.version != 2 || !(1..=16).contains(&count) || body.len() < 20 + count as usize * 8 {
        return Err("corrupt campaign departures".into());
    }
    Ok(body[body.len() - count as usize * 8..]
        .chunks_exact(8)
        .map(|p| {
            (
                u32::from_le_bytes(p[..4].try_into().unwrap()),
                u32::from_le_bytes(p[4..].try_into().unwrap()),
            )
        })
        .collect())
}
#[test]
fn dedicated_route_departures() {
    let mut s = pack("factory", [3; 16], vec![1], vec![2]).unwrap();
    mark_departures(&mut s, &[(0, 1), (3, 2)]).unwrap();
    assert_eq!(departures(&s).unwrap(), [(0, 1), (3, 2)]);
    assert_eq!(unpack(&s, [3; 16]).unwrap(), (&[1][..], &[2][..]));
    *s.bytes.last_mut().unwrap() = 255;
    assert!(unpack(&s, [3; 16]).is_err());
}
fn unpack(s: &Section, hash: [u8; 16]) -> Result<(&[u8], &[u8]), String> {
    let gone = departures(s)?;
    let n = s.bytes.len()
        - if gone.is_empty() {
            0
        } else {
            gone.len() * 8 + 1
        };
    if n < 20 || s.bytes[n - 16..n] != hash {
        return Err("invalid frozen world identity".into());
    }
    let split = u32::from_le_bytes(s.bytes[n - 20..n - 16].try_into().unwrap()) as usize;
    s.bytes[..n - 20]
        .split_at_checked(split)
        .ok_or("truncated frozen world".into())
}
#[test]
fn dedicated_route_campaign_sections() {
    let mut section = pack("factory", [3; 16], vec![1, 2], vec![3, 4]).unwrap();
    assert_eq!(
        unpack(&section, [3; 16]).unwrap(),
        (&[1, 2][..], &[3, 4][..])
    );
    assert!(unpack(&section, [4; 16]).is_err());
    section.bytes[4] = 255;
    assert!(unpack(&section, [3; 16]).is_err());
    section.bytes.clear();
    assert!(unpack(&section, [3; 16]).is_err());
}

#[cfg(test)]
fn crash_boundary(phase: &str) {
    if std::env::var("GWE_TEST_CRASH_PHASE").as_deref() == Ok(phase) {
        let root = std::env::var("GWE_TEST_CRASH_PROFILE").unwrap();
        std::fs::write(std::path::Path::new(&root).join("ready"), phase).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
        panic!("parent did not kill dedicated worker");
    }
}
