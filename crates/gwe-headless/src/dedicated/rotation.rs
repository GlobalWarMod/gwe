//! Dedicated diagnostic map rotation. Each hop starts a fresh match.
use super::*;
use gwe_alife::{GameGraph, SpawnFile};
use net_app::players::ServerPlayers;
use std::thread::JoinHandle;

struct Prepared {
    sim: WorldSim,
    players: ServerPlayers,
    items: DedicatedItems,
    map: net_app::SessionMap,
    gate: u32,
}

pub(super) struct Rotation {
    cfg: SimConfig,
    route: std::vec::IntoIter<String>,
    peers: usize,
    job: Option<JoinHandle<Result<Prepared, String>>>,
    ready: Option<Prepared>,
    started: Instant,
    next_tick: u64,
}

fn prepare(cfg: SimConfig, source: String) -> Result<Prepared, String> {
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
    let sim = WorldSim::new(&cfg).map_err(|e| e.to_string())?;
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
    Ok(Prepared {
        sim,
        players,
        items: DedicatedItems { world },
        map,
        gate,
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
        if o.save.is_some() || o.load.is_some() || cfg.lua_module.is_some() || o.demo_item {
            return Err("diagnostic rotation requires a fresh match without saves, Lua modules or demo items".into());
        }
        if Path::new(&cfg.root)
            .join("gamedata/scripts/gwe_travel.lua")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("diagnostic rotation cannot override scripted travel conditions".into());
        }
        if !(1..=s.max_clients).contains(&o.travel_wait_peers) {
            return Err("invalid travel peer count".into());
        }
        Ok(Some(Self {
            cfg,
            route: o.travel_route.clone().into_iter(),
            peers: o.travel_wait_peers,
            job: None,
            ready: None,
            started: Instant::now(),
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
                self.started = Instant::now();
                let cfg = self.cfg.clone();
                let source = host.level.clone();
                self.job = Some(
                    std::thread::Builder::new()
                        .name("dedicated-prepare".into())
                        .spawn(move || prepare(cfg, source))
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
        let now = Instant::now();
        let p = self.ready.take().unwrap();
        session.travel_finish(Some(p.players))?;
        host.identity = p.map.identity().clone();
        host.level = self.cfg.level.clone();
        host.settings.level = host.level.clone();
        if let Some(lan) = host.lan.as_mut() {
            lan.beacon.level = host.level.clone();
            lan.beacon.level_hash = p.map.network_identity().combined_hash();
        }
        let old = std::mem::replace(&mut host.sim, p.sim);
        session.sync_world_clock(host.sim.tick, host.sim.hz);
        session.configure_items(&p.items);
        let _ = std::thread::Builder::new()
            .name("dedicated-retire".into())
            .spawn(move || drop(old));
        emit(&format!(
            "dedicated: travel committed {} install_ms={:.3} total_ms={:.3}",
            host.level,
            now.elapsed().as_secs_f64() * 1000.,
            self.started.elapsed().as_secs_f64() * 1000.
        ));
        self.next_tick = host.ticks + u64::from(host.settings.tick_rate) * 2;
        Ok(self.route.len() > 0)
    }
}
