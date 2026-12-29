//! Offline level travel. Only a fully prepared world can replace the active scene.
use super::transit::Traffic;
use super::{
    cull::CullContext,
    items_app::ItemsApp,
    level::LevelAssets,
    player::PlayerSystem,
    save_app::SaveStore,
    sim_app::SimRuntime,
    transition_probe::{Destination, Tracker},
    world_barrier::{WorldId, WorldSwitch},
    Config, Renderer, ViewFocus,
};
use gwe_save::{Reader, Writer};
use std::{collections::BTreeMap, sync::Arc};
pub type Archive = BTreeMap<String, Arc<Vec<u8>>>;
const MAGIC: u32 = u32::from_le_bytes(*b"LVL1");
fn parts<'a>(name: &str, data: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), String> {
    let mut r = Reader::new(data);
    if r.u32().map_err(|e| e.to_string())? != MAGIC
        || r.str_limited(128, "name").map_err(|e| e.to_string())? != name
    {
        return Err("archive identity mismatch".into());
    }
    let sim = r.bytes().map_err(|e| e.to_string())?;
    let items = r.bytes().map_err(|e| e.to_string())?;
    if !r.is_empty() {
        return Err("trailing level archive data".into());
    }
    Ok((sim, items))
}
pub(crate) fn validate_archive(name: &str, data: &[u8]) -> Result<(), String> {
    if name == super::transit::KEY {
        return Traffic::decode(data).map(drop);
    }
    let (sim, items) = parts(name, data)?;
    if !sim.is_empty() {
        let parsed = gwe_world::snapshot::parse_container(sim).map_err(|e| e.to_string())?;
        if parsed.header.level != name
            || parsed.header.hz != 60
            || parsed.header.agents as usize > gwe_headless::sim::MAX_SIM_AGENTS
        {
            return Err("invalid offline snapshot".into());
        }
    }
    let mut r = Reader::new(items);
    ItemsApp::parse_world(&mut r)?;
    if !r.is_empty() {
        return Err("trailing loot".into());
    }
    Ok(())
}
fn pack(
    name: &str,
    sim: Option<&SimRuntime>,
    loot: Writer,
    check: Option<gwe_headless::sim::RouteFileCheck>,
) -> Result<Arc<Vec<u8>>, String> {
    let mut header = Writer::new();
    header.u32(MAGIC);
    header.str(name);
    let size_at = header.len();
    header.u32(0);
    let start = header.len();
    let mut bytes = match sim {
        Some(rt) => rt
            .sim
            .append_travel_snapshot(check, header.into_vec(), 4 + loot.len())?,
        None => header.into_vec(),
    };
    if bytes.len() + 4 + loot.len() + name.len() + 8 > gwe_save::MAX_SECTION_BYTES {
        return Err("level exceeds archive record limit".into());
    }
    let size = (bytes.len() - start) as u32;
    bytes[size_at..start].copy_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&(loot.len() as u32).to_le_bytes());
    bytes.extend_from_slice(loot.as_slice());
    Ok(Arc::new(bytes))
}

use std::time::Instant;

pub struct Scene {
    pub renderer: Renderer,
    pub details: Option<super::details::DetailsSystem>,
    pub local: Option<Box<Local>>,
}
pub struct Local {
    net_map: Option<crate::net_app::SessionMap>,
    server: Option<crate::net_app::players::ServerPlayers>,
    pub(super) identity: Option<(String, super::save_app::SaveIdentity)>,
    sim: Option<SimRuntime>,
    player: PlayerSystem,
    tracker: Tracker,
    items: ItemsApp,
    cull: Option<CullContext>,
    focus: ViewFocus,
    bytes: usize,
}
impl Local {
    pub fn finish_upload(&mut self, cfg: &Config, a: &LevelAssets, renderer: &Renderer) {
        self.cull = CullContext::from_scene(Some(a), renderer.views(), Some(&self.items), cfg);
    }

    pub fn prepare(
        cfg: &Config,
        a: &LevelAssets,
        registry: Option<gwe_items::ItemRegistry>,
        spawn: Option<gwe_alife::SpawnFile>,
        tracker: Tracker,
        archive: Option<&[u8]>,
        preparation: Option<&rayon::ThreadPool>,
    ) -> Result<Box<Self>, String> {
        let name = &a.level_name;
        let root = &cfg.root;
        let bytes = a.payload_bytes();
        let saved = archive.map(|data| parts(name, data)).transpose()?;
        if saved.is_some_and(|(sim, _)| sim.is_empty() == cfg.sim) {
            return Err("level simulation mode mismatch".into());
        }
        let mut sim = if cfg.sim {
            let build = || SimRuntime::new_with_cform(
                root,
                name,
                cfg.sim_agents,
                cfg.sim_combat,
                cfg.travel_alife,
                a.collision.as_ref().map(|(m, b)| (m, *b)),
            );
            // Only construction uses the speculative pool. Prime contacts on
            // the live pool: its width determines row and scratch capacity.
            let mut rt = match preparation {
                Some(pool) => pool.install(build),
                None => build(),
            }?;
            rt.sim
                .configure_campaign_clock(cfg.campaign_epoch_ms, cfg.campaign_scale)
                .map_err(|e| format!("{e:?}"))?;
            if cfg.projectile_speed != 0 && !rt.sim.set_shot_speed(cfg.projectile_speed) {
                return Err("invalid projectile speed".into());
            }
            if let Some((world, _)) = saved {
                rt.sim.load_snapshot(world)?;
                rt.restore_clock_state(rt.sim.tick, 0.);
            } else {
                rt.sim
                    .reserve_travel_slots(super::transit::RESERVE.min(rt.sim.agent_count()))?;
            }
            rt.sim.warm_travel_graph();
            rt.sim.warm_travel_contacts();
            Some(rt)
        } else {
            None
        };
        let pc = super::player::PlayerConfig::from_root(root);
        let focus = super::player::underground_focus(root, name).unwrap_or(a.focus);
        let player = match sim.as_mut() {
            Some(rt) => PlayerSystem::new_shared(
                &mut rt.sim.physics,
                pc,
                focus,
                rt.sim.foliage.clone(),
                a.water.clone(),
            )?,
            None => PlayerSystem::new_standalone_with_cform(
                root,
                name,
                pc,
                focus,
                a.water.clone(),
                a.collision.as_ref().map(|(m, _)| m),
            )?,
        };
        let mut items = ItemsApp::install(root, Some(name), &a.static_visuals, registry, spawn);
        if let Some((_, loot)) = saved {
            items.decode_state(&mut Reader::new(loot))?;
            log::info!(
                "atlas restored {name} taken={} sim={}",
                items.taken(),
                sim.is_some()
            );
        }

        let net_map = if cfg.net_host || cfg.net_connect.is_some() {
            Some(crate::net_app::session_map(
                root,
                &crate::net_app::WorldMap::ready(name),
            )?)
        } else {
            None
        };
        let server = if cfg.net_host {
            Some(crate::net_app::players::ServerPlayers::load(
                root,
                name,
                super::player::PlayerConfig::from_root(root),
                focus,
                a.water.clone(),
            )?)
        } else {
            None
        };
        Ok(Box::new(Self {
            net_map,
            server,
            identity: None,
            sim,
            player,
            tracker,
            items,
            cull: None,
            focus: a.focus,
            bytes,
        }))
    }
}
pub struct Active<'a> {
    pub net: Option<&'a mut crate::net_app::NetSession>,
    pub player: &'a mut Option<PlayerSystem>,
    pub sim: &'a mut Option<SimRuntime>,
    pub items: &'a mut Option<ItemsApp>,
    pub cull: &'a mut Option<CullContext>,
    pub focus: &'a mut Option<ViewFocus>,
    pub tracker: &'a mut Option<Tracker>,
    pub renderer: &'a mut Renderer,
    pub store: &'a mut SaveStore,
    pub world: WorldId,
    pub details: &'a mut Option<super::details::DetailsSystem>,
}
struct Packed {
    data: Arc<Vec<u8>>,
    residents: Option<super::transit::PreparedResidents>,
}
type Job = std::thread::JoinHandle<(SimRuntime, Result<Packed, String>)>;
#[derive(Default)]
pub struct Journey {
    packing: Option<(Job, Scene)>,

    waiting: Option<Scene>,
    networked: bool,
    route_check: Option<std::thread::JoinHandle<Option<gwe_headless::sim::RouteFileCheck>>>,
    catchup: Option<std::thread::JoinHandle<Result<Scene, String>>>,
    pub(super) traffic: Traffic,
    pending: Option<(Destination, Instant, u64)>,
    installed: Option<u64>,
}
pub struct Mount(pub WorldId);
impl Mount {
    pub fn new() -> Self {
        Self(super::world_barrier::mount_world())
    }
}
impl Drop for Mount {
    fn drop(&mut self) {
        super::world_barrier::close_world(self.0);
    }
}
impl Journey {
    /// No Scene may cross device generations, including one held alongside
    /// the packing worker. Packing only reads the simulation and owns it
    /// exclusively. Reclaim it before resuming the source world.
    pub(super) fn device_lost(
        &mut self,
        sim: &mut Option<SimRuntime>,
        net: Option<&mut crate::net_app::NetSession>,
        loader: &mut super::neighbors::Neighbors,
    ) -> Result<(), String> {
        loader.invalidate();
        self.waiting = None;
        self.catchup = None;
        if let Some((worker, scene)) = self.packing.take() {
            drop(scene);
            let (live, _) = worker.join().map_err(|_| "travel packing worker failed")?;
            *sim = Some(live);
        }
        // A ready vote refers to the discarded scene. Let the server
        // coordinate cancellation. Local travel can re-stage the same link.
        if self.pending.is_some() && self.networked {
            if let Some(session) = net { session.travel_abort(); }
            self.pending = None;
            self.route_check = None;
        }
        loader.request(self.pending.as_ref().map(|(dest, _, _)| dest.level.as_str()));
        Ok(())
    }

    pub fn packing(&self) -> bool {
        self.packing.is_some()
    }
    pub fn working(&self) -> bool {
        self.packing
            .as_ref()
            .is_some_and(|(job, _)| !job.is_finished())
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(
        &mut self,
        loader: &mut super::neighbors::Neighbors,
        mut a: Active<'_>,
    ) -> Option<u64> {
        // Return ownership before any cancellation, policy or epoch checks.
        let completed = if self.working() {
            return None;
        } else if let Some((job, scene)) = self.packing.take() {
            let (rt, result) = job.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            *a.sim = Some(rt);
            match result {
                Ok(packed) => Some((scene, packed)),
                Err(err) => {
                    log::warn!("travel snapshot rejected: {err}");
                    if let Some(net) = a.net.as_mut() {
                        net.travel_abort()
                    }
                    self.pending = None;
                    return None;
                }
            }
        } else {
            None
        };
        let epoch = super::world_barrier::world_epoch(a.world)?;
        let client = a
            .net
            .as_ref()
            .is_some_and(|s| s.role() == crate::net_app::NetRole::Client);
        if self.pending.is_some()
            && (self.networked != a.net.is_some()
                || a.net.as_ref().is_some_and(|s| s.travel_target().is_none()))
        {
            self.pending = None;
            self.catchup = None;
            self.waiting = None;
            loader.request(None);
        }
        if self.installed != Some(epoch) {
            if self.pending.is_some() {
                if let Some(net) = a.net.as_mut() {
                    net.travel_abort()
                }
            }
            self.waiting = None;
            self.pending = None;
            self.catchup = None;
            loader.request(None);
            if let Some(level) = a.store.level() {
                loader.rebase(level, a.store.atlas().clone());
            }
            self.installed = Some(epoch);
            self.traffic = Traffic::load(a.store);
        }
        if completed.is_none() {
            if let (Some(rt), Some(t)) = (a.sim.as_mut(), a.tracker.as_ref()) {
                self.traffic.step(
                    rt,
                    t,
                    a.store,
                    self.pending.as_ref().map(|(d, _, _)| d.level.as_str()),
                );
            }
        }
        if let Some((scene, packed)) = completed {
            if self.pending.is_none() || a.net.as_ref().is_some_and(|net| !net.travel_committed()) {
                self.pending = None;
                if let Some(net) = a.net.as_mut() {
                    net.travel_abort()
                }
                return None;
            }
            return self.finish(loader, a, scene, packed, client);
        }
        let tracker = a.tracker.as_mut()?;
        let local = tracker.take_gate();
        let request = if client {
            if let Some((name, id)) = a.net.as_ref()?.travel_target() {
                let Some(dest) = tracker.remote_gate(id, name) else {
                    a.net.as_mut()?.travel_abort();
                    return None;
                };
                Some((id, dest))
            } else {
                None
            }
        } else {
            local
        };
        if let Some((gate, dest)) = request {
            if self.pending.is_none() {
                if !client
                    && !self.traffic.gate.permits(
                        a.store.level()?,
                        &dest.level,
                        "player",
                        a.sim.as_ref().map_or(0, |rt| rt.ticks()),
                    )
                {
                    log::info!("travel denied {}", dest.level);
                    return None;
                }
                self.networked = a.net.is_some();
                if let Some(net) = a.net.as_mut().filter(|_| !client) {
                    if let Err(e) = net.travel_begin(&dest.level, gate) {
                        log::warn!("travel start: {e}");
                        return None;
                    }
                }
                self.pending = Some((dest, Instant::now(), epoch));
                // Only immutable file data may overlap live play. Actor state is
                // still taken at the world barrier after the final source tick.
                self.route_check = a.sim.as_ref().and_then(|rt| {
                    let root = a.store.root().to_owned();
                    let level = rt.level.clone();
                    std::thread::Builder::new()
                        .name("gwe-travel-profile".into())
                        .spawn(move || {
                            gwe_headless::sim::RouteFileCheck::read(&root, &level, || false).ok()
                        })
                        .ok()
                });
            }
        }
        let (dest, started, generation) = self.pending.as_ref()?;
        if *generation != epoch
            // After a ready vote only the session can decide or disconnect.
            || (!(client && self.waiting.is_some()) && started.elapsed().as_secs() > 60)
            || (self.waiting.is_none() && self.catchup.is_none() && loader.failed(&dest.level))
        {
            log::warn!(
                "travel cancelled: stale or unavailable destination {}",
                dest.level
            );
            if self.pending.is_some() {
                if let Some(net) = a.net.as_mut() {
                    net.travel_abort()
                }
            }
            self.waiting = None;
            self.pending = None;
            self.catchup = None;
            loader.request(None);
            return None;
        }
        let already_ready = self.waiting.is_some();
        let mut scene = if already_ready {
            if !a.net.as_ref()?.travel_committed() {
                return None;
            }
            self.waiting.take()?
        } else if let Some(worker) = &self.catchup {
            if !worker.is_finished() {
                return None;
            }
            match self
                .catchup
                .take()?
                .join()
                .unwrap_or_else(|_| Err("offline worker stopped".into()))
            {
                Ok(scene) => scene,
                Err(err) => {
                    if let Some(net) = a.net.as_mut() {
                        net.travel_abort()
                    }
                    log::warn!("travel offline rejected {err}");
                    self.pending = None;
                    return None;
                }
            }
        } else {
            let Some(mut scene) = loader.take_staged(&dest.level) else {
                loader.request(Some(&dest.level));
                return None;
            };
            loader.request(None);
            if a.store.atlas().contains_key(&dest.level) {
                if let Some(target) = a.sim.as_ref().and_then(|rt| rt.sim.campaign_time()) {
                    let gone = self.traffic.departures(&dest.level);
                    let work = std::thread::Builder::new()
                        .name("gwe-offline".into())
                        .spawn(move || {
                            let rt = scene
                                .local
                                .as_mut()
                                .and_then(|l| l.sim.as_mut())
                                .ok_or("missing offline sim")?;
                            rt.sim.remove_departed(&gone)?;
                            if !gone.is_empty() {
                                log::info!(
                                    "NPC removed before catchup {} count={}",
                                    rt.level,
                                    gone.len()
                                );
                            }
                            let debt = rt.sim.offline_ticks_until(target)?;
                            let timer = Instant::now();
                            rt.sim.advance_offline(debt)?;
                            rt.restore_clock_state(rt.sim.tick, 0.);
                            log::info!(
                                "atlas offline {} elapsed_ticks={} work_ms={:.3}",
                                rt.level,
                                debt,
                                timer.elapsed().as_secs_f64() * 1000.
                            );
                            Ok(scene)
                        });
                    match work {
                        Ok(handle) => self.catchup = Some(handle),
                        Err(err) => {
                            self.pending = None;
                            if let Some(net) = a.net.as_mut() {
                                net.travel_abort()
                            }
                            log::warn!("offline worker: {err}");
                        }
                    }
                    return None;
                }
            }
            scene
        };
        if !client
            && !self.traffic.gate.permits(
                a.store.level()?,
                &dest.level,
                "player",
                a.sim.as_ref().map_or(0, |rt| rt.ticks()),
            )
        {
            if let Some(net) = a.net.as_mut() {
                net.travel_abort()
            }
            self.pending = None;
            log::info!("travel denied before installation");
            return None;
        }
        if let Some(net) = a.net.as_mut().filter(|_| !already_ready) {
            let prepare = (|| -> Result<(), String> {
                let local = scene.local.as_mut().ok_or("missing staged world")?;
                let map = local
                    .net_map
                    .take()
                    .ok_or("missing staged network profile")?;
                local.player.arrive(
                    local.sim.as_mut().map(|rt| &mut rt.sim.physics),
                    dest.position,
                    dest.angle,
                )?;
                if !client {
                    let server = local.server.as_mut().ok_or("missing authoritative world")?;
                    server.set_travel_focus(dest.position);
                    for peer in net.joined_peers() {
                        server.add_peer(peer)?;
                    }
                }
                net.travel_ready(map)
            })();
            if let Err(e) = prepare {
                log::warn!("network travel preparation: {e}");
                net.travel_abort();
                self.pending = None;
                return None;
            }
            if !net.travel_committed() {
                self.waiting = Some(scene);
                return None;
            }
        }
        let check = self
            .route_check
            .take()
            .filter(|w| w.is_finished())
            .and_then(|w| w.join().ok().flatten());
        let source = a.store.level()?.to_owned();
        let mut loot = Writer::new();
        a.items.as_ref()?.encode_state(&mut loot);
        if a.sim.is_some() {
            // Spawn before taking ownership so an OS thread limit cannot lose the live world.
            let (tx, rx) = std::sync::mpsc::channel::<SimRuntime>();
            let work = std::thread::Builder::new()
                .name("gwe-travel-pack".into())
                .spawn(move || {
                    let rt = rx.recv().expect("travel sender");
                    let t = Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let data = pack(&source, Some(&rt), loot, check)?;
                        let archive = t.elapsed();
                        let residents = Some(Traffic::prepare_residents(&rt));
                        log::info!(
                            "travel archive {} background=true pack_ms={:.3} worker_ms={:.3}",
                            source,
                            archive.as_secs_f64() * 1000.,
                            t.elapsed().as_secs_f64() * 1000.
                        );
                        Ok(Packed { data, residents })
                    }))
                    .unwrap_or_else(|_| Err("travel packing panicked".into()));
                    (rt, result)
                });
            match work {
                Ok(job) => {
                    tx.send(a.sim.take().unwrap()).expect("travel worker");
                    self.packing = Some((job, scene));
                }
                Err(e) => {
                    if let Some(net) = a.net.as_mut() {
                        net.travel_abort()
                    }
                    self.pending = None;
                    log::warn!("travel packing thread: {e}");
                }
            }
            return None;
        }
        let data = match pack(&source, None, loot, check) {
            Ok(data) => data,
            Err(e) => {
                log::warn!("travel archive failed: {e}");
                if let Some(net) = a.net.as_mut() {
                    net.travel_abort()
                }
                self.pending = None;
                return None;
            }
        };
        self.finish(
            loader,
            a,
            scene,
            Packed {
                data,
                residents: None,
            },
            client,
        )
    }
    fn finish(
        &mut self,
        loader: &mut super::neighbors::Neighbors,
        mut a: Active<'_>,
        mut scene: Scene,
        packed: Packed,
        client: bool,
    ) -> Option<u64> {
        let (dest, started, generation) = self.pending.take()?;
        let source = a.store.level()?.to_owned();
        let install = Instant::now();
        let server = scene.local.as_mut().and_then(|l| l.server.take());
        let result = self.install(&source, &dest, &mut scene, &mut a, generation, packed);
        if let Ok(e) = result {
            if let Some(net) = a.net.as_mut() {
                if let Err(e) = net.travel_finish(server) {
                    log::error!("network travel finish: {e}");
                    net.travel_abort();
                } else if !client {
                    if let Some(items) = a.items.as_ref() {
                        net.configure_items(items);
                    }
                }
            }
            self.installed = Some(e);
            loader.rebase(&dest.level, a.store.atlas().clone());
            self.traffic.reset_scene();
            log::info!(
                "travel committed {} -> {} epoch={} install_ms={:.3} total_ms={:.3}",
                source,
                dest.level,
                e,
                install.elapsed().as_secs_f64() * 1000.,
                started.elapsed().as_secs_f64() * 1000.
            );
        } else {
            if let Some(net) = a.net.as_mut() {
                net.travel_abort()
            }
            log::warn!("travel refused {} -> {}: {:?}", source, dest.level, result);
        }
        // Retiring a whole level can involve thousands of native handles.
        let _ = std::thread::Builder::new()
            .name("gwe-retire".into())
            .spawn(move || drop(scene));
        result.ok()
    }
    fn install(
        &mut self,
        source: &str,
        d: &Destination,
        scene: &mut Scene,
        a: &mut Active<'_>,
        generation: u64,
        packed: Packed,
    ) -> Result<u64, String> {
        let player = a.player.as_mut().ok_or("no local player")?;
        let items = a.items.as_mut().ok_or("no local inventory")?;
        let tracker = a.tracker.as_mut().ok_or("no active tracker")?;
        let focus = a.focus.as_mut().ok_or("no active scene")?;
        let mut guard = WorldSwitch::begin(a.world).map_err(|e| e.to_string())?;
        guard.drain().map_err(|e| e.to_string())?;
        let epoch = guard.to_epoch();
        guard
            .verify(generation, generation, guard.from_epoch())
            .map_err(|e| e.to_string())?;
        let Packed {
            data: snapshot,
            residents,
        } = packed;
        let mut next = scene.local.take().ok_or("missing staged world")?;
        let result = guard.commit(|| -> Result<(), String> {
            if next.sim.is_some() != a.sim.is_some() {
                return Err("incompatible simulation".into());
            }
            if let (Some(source), Some(target)) = (a.sim.as_ref(), next.sim.as_mut()) {
                target.sim.align_travel_clock(&source.sim)?;
            }
            if a.net.is_none() {
                next.player.arrive(
                    next.sim.as_mut().map(|rt| &mut rt.sim.physics),
                    d.position,
                    d.angle,
                )?;
            }
            let pos = next.player.controller.player.position;
            next.tracker.sample([pos.x, pos.y, pos.z]);
            a.renderer
                .exchange_level(&mut scene.renderer)
                .map_err(|e| e.to_string())?;
            std::mem::swap(a.details, &mut scene.details);
            std::mem::swap(player, &mut next.player);
            std::mem::swap(a.sim, &mut next.sim);
            if let Some(rt) = a.sim.as_mut() {
                rt.enter_epoch(epoch);
            }
            std::mem::swap(a.cull, &mut next.cull);
            std::mem::swap(tracker, &mut next.tracker);
            std::mem::swap(focus, &mut next.focus);
            items.swap_level(&mut next.items);
            std::mem::swap(&mut a.store.scene_bytes, &mut next.bytes);
            a.store.atlas_mut().remove(&d.level);
            a.store.atlas_mut().insert(source.to_owned(), snapshot);
            a.store.set_level(Some(&d.level));
            // The cache belongs to this exact staged scene. Failed, stale
            // and cancelled generations never publish it.
            if let Some((root, identity)) = next.identity.take() {
                a.store.install_travel_identity(&root, identity);
            }
            if let Some(old) = residents {
                self.traffic.exchanged_prepared(old, &d.level, a.store);
            }
            a.store.world_installed();
            Ok(())
        });
        scene.local = Some(next); // retire the previous physics world off the main thread
        result.map_err(|e| format!("{e:?}"))
    }
}
