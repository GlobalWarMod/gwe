//! Level travel. Only a fully prepared world can replace the active scene.
use crate::moving_prop::{ragdolls::RagdollState, PhysicsState, Props};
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
use gwe_physics::PhysicsWorld;
use std::{collections::BTreeMap, sync::Arc};
pub type Archive = BTreeMap<String, Arc<Vec<u8>>>;
const MAGIC: u32 = u32::from_le_bytes(*b"LVL1");
const PHYSICS_MAGIC: u32 = u32::from_le_bytes(*b"LVL2");

struct LevelRecord<'a> {
    sim: &'a [u8],
    items: &'a [u8],
    physics: &'a [u8],
    ragdolls: &'a [u8],
}

fn parts<'a>(name: &str, data: &'a [u8]) -> Result<LevelRecord<'a>, String> {
    let mut r = Reader::new(data);
    let version = r.u32().map_err(|e| e.to_string())?;
    if !matches!(version, MAGIC | PHYSICS_MAGIC)
        || r.str_limited(128, "name").map_err(|e| e.to_string())? != name
    {
        return Err("archive identity mismatch".into());
    }
    let sim = r.bytes().map_err(|e| e.to_string())?;
    let items = r.bytes().map_err(|e| e.to_string())?;
    let (physics, ragdolls) = if version == PHYSICS_MAGIC {
        let physics = r.bytes().map_err(|e| e.to_string())?;
        let ragdolls = r.bytes().map_err(|e| e.to_string())?;
        if sim.is_empty() || physics.is_empty() {
            return Err("interactive level record requires simulation and physics".into());
        }
        (physics, ragdolls)
    } else {
        (&[][..], &[][..])
    };
    if !r.is_empty() {
        return Err("trailing level archive data".into());
    }
    Ok(LevelRecord {
        sim,
        items,
        physics,
        ragdolls,
    })
}
pub(crate) fn validate_archive(name: &str, data: &[u8]) -> Result<(), String> {
    if name == super::transit::KEY {
        return Traffic::decode(data).map(drop);
    }
    let LevelRecord {
        sim,
        items,
        physics,
        ragdolls,
    } = parts(name, data)?;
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
    if !physics.is_empty() {
        PhysicsState::validate_archive(physics)?;
    }
    if !ragdolls.is_empty() {
        RagdollState::decode(ragdolls)?;
    }
    Ok(())
}

fn network_prop_snapshot(store: &SaveStore, level: &str) -> Result<Vec<u8>, String> {
    let record = store.atlas().get(level).map(|data| parts(level, data)).transpose()?;
    let physics = match record {
        Some(record) if !record.ragdolls.is_empty() => {
            return Err("ragdolls cannot travel in a network door snapshot".into());
        }
        Some(record) if !record.physics.is_empty() => Some(record.physics),
        _ => None,
    };
    // Empty destination archives use the map's authored placements.
    let mut payload = b"PHY1".to_vec();
    if let Some(bytes) = physics {
        PhysicsState::validate_archive(bytes)?;
        payload.extend_from_slice(bytes);
    }
    Ok(payload)
}

struct PhysicsRecord {
    props: Vec<u8>,
    ragdolls: Vec<u8>,
}

#[derive(Default)]
struct StagedPhysics {
    props: PhysicsState,
    ragdolls: RagdollState,
    tick: u64,
}

impl StagedPhysics {
    fn decode(record: &LevelRecord<'_>, props: &Props, tick: u64) -> Result<Self, String> {
        Ok(Self {
            props: PhysicsState::decode(record.physics, props, true)?,
            ragdolls: if record.ragdolls.is_empty() {
                RagdollState::default()
            } else {
                RagdollState::decode(record.ragdolls)?
            },
            tick,
        })
    }

    fn restore(
        mut self,
        props: &mut Props,
        rt: &mut SimRuntime,
        actor: &gwe_lua_api::SharedActor,
    ) -> Result<(), String> {
        props.restore_state(&mut rt.sim.physics, self.props, Some(actor))?;
        props.sync_passages(&mut rt.sim);
        self.ragdolls.rebase(self.tick, rt.sim.tick);
        props.ragdolls.restore_state(&mut rt.sim, self.ragdolls);
        Ok(())
    }
}

impl PhysicsRecord {
    fn capture(props: &Props, rt: &SimRuntime) -> Result<Self, String> {
        Ok(Self {
            props: props.encode_state(&rt.sim.physics)?,
            ragdolls: props.ragdolls.encode_state(&rt.sim)?.unwrap_or_default(),
        })
    }
}

fn pack(
    name: &str,
    sim: Option<&SimRuntime>,
    loot: Writer,
    check: Option<gwe_headless::sim::RouteFileCheck>,
    physics: Option<PhysicsRecord>,
) -> Result<Arc<Vec<u8>>, String> {
    let mut header = Writer::new();
    header.u32(if physics.is_some() {
        PHYSICS_MAGIC
    } else {
        MAGIC
    });
    header.str(name);
    let size_at = header.len();
    header.u32(0);
    let start = header.len();
    let tail = 4 + loot.len()
        + physics
            .as_ref()
            .map_or(0, |p| 8 + p.props.len() + p.ragdolls.len());
    let mut bytes = match sim {
        Some(rt) => rt
            .sim
            .append_travel_snapshot(check, header.into_vec(), tail)?,
        None => header.into_vec(),
    };
    if bytes.len() + tail + name.len() + 8 > gwe_save::MAX_SECTION_BYTES {
        return Err("level exceeds archive record limit".into());
    }
    let size = (bytes.len() - start) as u32;
    bytes[size_at..start].copy_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&(loot.len() as u32).to_le_bytes());
    bytes.extend_from_slice(loot.as_slice());
    if let Some(physics) = physics {
        for field in [physics.props, physics.ragdolls] {
            bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&field);
        }
    }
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
    props: Option<Props>,
    physics: StagedPhysics,
    network_props_staged: bool,
    offline_deaths: Vec<(u32, u32)>,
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
        props: Option<Props>,
    ) -> Result<Box<Self>, String> {
        let name = &a.level_name;
        let root = &cfg.root;
        let bytes = a.payload_bytes();
        let prepare_ice = cfg.prepare_local_ice && !a.underground;
        let saved = archive.map(|data| parts(name, data)).transpose()?;
        if saved
            .as_ref()
            .is_some_and(|record| record.sim.is_empty() == cfg.sim)
        {
            return Err("level simulation mode mismatch".into());
        }
        let mut sim = if cfg.sim {
            let build = || SimRuntime::new_with_cform_and_ice(
                root,
                name,
                cfg.sim_agents,
                cfg.sim_combat,
                cfg.travel_alife,
                cfg.lua_campaign,
                a.collision.as_ref().map(|(m, b)| (m, *b)),
                prepare_ice,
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
            if let Some(record) = &saved {
                rt.sim.load_snapshot(record.sim)?;
                rt.restore_clock_state(rt.sim.tick, 0.);
            } else {
                rt.sim
                    .reserve_travel_slots(super::transit::RESERVE.min(rt.sim.agent_count()))?;
            }
            if prepare_ice {
                rt.sim.physics.optimize_split_liquid(cfg.optimize_water);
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
            None => PlayerSystem::new_standalone_with_ice(
                root,
                name,
                pc,
                focus,
                a.water.clone(),
                a.collision.as_ref().map(|(m, _)| m),
                prepare_ice,
            )?,
        };
        let mut items = ItemsApp::install(root, Some(name), &a.static_visuals, registry, spawn);
        let mut physics = StagedPhysics::default();
        if let Some(record) = saved {
            items.decode_state(&mut Reader::new(record.items))?;
            if !record.physics.is_empty() {
                let props = props
                    .as_ref()
                    .ok_or("archived level requires interactive physics")?;
                let sim = sim.as_ref().ok_or("archived physics requires simulation")?;
                physics = StagedPhysics::decode(&record, props, sim.sim.tick)?;
            }
            log::info!(
                "atlas restored {name} taken={} sim={}",
                items.taken(),
                sim.is_some()
            );
        }

        let net_map = if cfg.net_host || cfg.net_connect.is_some() {
            let map = crate::net_app::session_map(
                root,
                &crate::net_app::WorldMap::ready(name),
            )?;
            Some(if props.is_some() { map.with_props() } else { map })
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
            props,
            physics,
            network_props_staged: false,
            offline_deaths: Vec::new(),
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
    pub campaign_fx: Option<&'a crate::campaign_fx::CampaignFx>,
    pub dialogs: Option<gwe_lua_api::SharedDialogs>,
    pub player: &'a mut Option<PlayerSystem>,
    pub sim: &'a mut Option<SimRuntime>,
    pub props: &'a mut Option<Props>,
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
                    let result = match a.props.as_ref() {
                        Some(props) if props.persistent() => {
                            network_prop_snapshot(a.store, &dest.level).and_then(|bytes| {
                                net.travel_begin_with_physics(&dest.level, gate, bytes)
                            })
                        }
                        Some(_) => Err("source contains unsupported network travel physics".into()),
                        None => net.travel_begin(&dest.level, gate),
                    };
                    if let Err(e) = result {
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
                            let local = scene.local.as_mut().ok_or("missing offline world")?;
                            let rt = local.sim.as_mut().ok_or("missing offline sim")?;
                            if let Some(props) = local.props.as_mut() {
                                props.stage_offline_doors(&mut rt.sim, &local.physics.props)?;
                            }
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
                            local.offline_deaths = rt.sim.advance_offline_with_deaths(debt)?;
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
                let peers = net.joined_peers();
                let has_props = local.props.is_some();
                let mut prepare_arrival = |physics: Option<&[u8]>| {
                    if let Some(bytes) = physics {
                        let props = local.props.as_mut().ok_or("missing destination props")?;
                        let bytes = bytes.strip_prefix(b"PHY1").ok_or("invalid travel prop version")?;
                        let state = if bytes.is_empty() { PhysicsState::default() }
                            else { PhysicsState::decode(bytes, props, false)? };
                        if client {
                            let world = local.player.physics_world_mut(None).ok_or("missing client prediction world")?;
                            props.restore_state(world, state, None)?;
                            props.install_network_colliders(world)?;
                        } else {
                            let rt = local.sim.as_mut().ok_or("missing destination simulation")?;
                            props.restore_state(&mut rt.sim.physics, state, None)?;
                            props.sync_passages(&mut rt.sim);
                            rt.sim.physics.step(1. / 60.);
                            let server = local.server.as_mut().ok_or("missing authoritative world")?;
                            props.sync_server_colliders(&rt.sim.physics, server.world_mut())?;
                        }
                        local.network_props_staged = true;
                    }
                    local.player.arrive(
                        local.sim.as_mut().map(|rt| &mut rt.sim.physics),
                        dest.position,
                        dest.angle,
                    )?;
                    if !client {
                        let server = local.server.as_mut().ok_or("missing authoritative world")?;
                        server.set_travel_focus(dest.position);
                        for &peer in &peers {
                            server.add_peer(peer)?;
                        }
                    }
                    Ok(())
                };
                if has_props {
                    net.travel_ready_with_physics(map, |bytes| prepare_arrival(Some(bytes)))
                } else {
                    prepare_arrival(None)?;
                    net.travel_ready(map)
                }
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
        let physics = match (a.props.as_ref().filter(|_| !client), a.sim.as_ref()) {
            (Some(props), Some(rt)) => match PhysicsRecord::capture(props, rt) {
                Ok(record) => Some(record),
                Err(e) => {
                    if let Some(net) = a.net.as_mut() {
                        net.travel_abort();
                    }
                    self.pending = None;
                    log::warn!("travel physics capture failed: {e}");
                    return None;
                }
            },
            _ => None,
        };
        if a.sim.is_some() {
            // Spawn before taking ownership so an OS thread limit cannot lose the live world.
            let (tx, rx) = std::sync::mpsc::channel::<SimRuntime>();
            let work = std::thread::Builder::new()
                .name("gwe-travel-pack".into())
                .spawn(move || {
                    let rt = rx.recv().expect("travel sender");
                    let t = Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let data = pack(&source, Some(&rt), loot, check, physics)?;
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
        let data = match pack(&source, None, loot, check, None) {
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
        let deaths = scene.local.as_mut().map(|local| std::mem::take(&mut local.offline_deaths));
        let result = self.install(&source, &dest, &mut scene, &mut a, generation, packed);
        if let Ok(e) = result {
            let mut published = true;
            if let Some(net) = a.net.as_mut() {
                if let Err(e) = net.travel_finish(server) {
                    log::error!("network travel finish: {e}");
                    published = false;
                    net.travel_abort();
                } else if !client {
                    if let Some(items) = a.items.as_ref() {
                        net.configure_items(items);
                    }
                }
            }
            if let (false, Some(deaths)) = (client || !published, deaths) {
                let now = a.sim.as_ref().map(|rt| super::campaign_stamp(rt).1);
                let mut by_home = BTreeMap::<_, Vec<_>>::new();
                for death in deaths {
                    let (home, identity) = self.traffic.quest_actor_origin(&dest.level, death);
                    // A job accepted after migration can still name the local slot.
                    if (home, identity) != (dest.level.as_str(), death) {
                        by_home.entry(dest.level.as_str()).or_default().push(death);
                    }
                    by_home.entry(home).or_default().push(identity);
                }
                if let Some(net) = a.net.as_mut() {
                    by_home.entry(dest.level.as_str()).or_default();
                    for (home, identities) in by_home {
                        net.travel_orders(home, &identities, now);
                    }
                } else if let Some(dialogs) = a.dialogs.as_ref() {
                    dialogs.advance_quest_clock(now);
                    for (home, identities) in by_home {
                        dialogs.observe_quest_actor_deaths(home, &identities);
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
            if next.sim.is_some() != a.sim.is_some() || next.props.is_some() != a.props.is_some() {
                return Err("incompatible simulation".into());
            }
            if let (Some(origin), Some(target)) = (a.sim.as_ref(), next.sim.as_mut()) {
                target.sim.align_travel_clock(&origin.sim)?;
                if origin.sim.lua().is_some() || target.sim.lua().is_some() {
                    target.sim.stage_campaign_from(&origin.sim, parts(source, &snapshot)?.sim)?;
                }
            }
            if let (false, Some(props)) = (next.network_props_staged, next.props.as_mut()) {
                let rt = next.sim.as_mut().ok_or("missing staged simulation")?;
                std::mem::take(&mut next.physics).restore(props, rt, &items.shared_actor())?;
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
            if a.net.is_none() {
                player.set_snow_tracks(a.renderer.snow_tracks());
            }
            std::mem::swap(a.sim, &mut next.sim);
            std::mem::swap(a.props, &mut next.props);
            if let Some(rt) = a.sim.as_mut() {
                rt.enter_epoch(epoch);
                if let Some(fx) = a.campaign_fx {
                    fx.clear();
                    if let Some(bridge) = rt.sim.lua() { fx.attach(&bridge.api); }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::PhysicsWorld;

    fn empty_loot() -> Writer {
        let mut loot = Writer::new();
        for _ in 0..3 {
            loot.u32(0);
        }
        loot
    }

    #[test]
    fn legacy_level_archive_has_no_interactive_physics() {
        let data = pack("factory", None, empty_loot(), None, None).unwrap();
        validate_archive("factory", &data).unwrap();
        let record = parts("factory", &data).unwrap();
        assert!(record.physics.is_empty());
        assert!(record.ragdolls.is_empty());
        assert!(validate_archive("other", &data).is_err());
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_travel_archive_restores_ragdoll_after_offline_catchup() {
        use crate::level::{load_with_options, LoadOptions};
        use glam::Mat4;

        let root = std::env::var("GWE_ROOT").unwrap();
        let name = "factory";
        let mut assets = load_with_options(&root, Some(name), LoadOptions {
            prop_doors: true,
            ..Default::default()
        }).unwrap();
        let template = Props::prepare(&mut assets, "interactive").unwrap();
        let actor = ItemsApp::install(
            &root, Some(name), &assets.static_visuals, assets.registry.take(), assets.spawn.take(),
        ).shared_actor();
        let mut source = SimRuntime::new(&root, name, 3).unwrap();
        let mut props = template.clone();
        StagedPhysics::default().restore(&mut props, &mut source, &actor).unwrap();
        assert!(source.sim.apply_net_damage(0, 100.0).unwrap().killed);
        props.after_tick(&mut source.sim);
        for _ in 0..10 {
            source.tick_once();
            props.after_tick(&mut source.sim);
        }
        let identity = source.sim.agent_identity(0).unwrap();
        let pose = props.ragdolls.pose(0, identity, source.sim.tick, 1.0).unwrap()
            .translate_model(Mat4::IDENTITY);
        let body_count = source.sim.physics.body_count();
        let joint_count = source.sim.physics.joint_count();
        assert_eq!(joint_count, 6);
        let physics = PhysicsRecord::capture(&props, &source).unwrap();
        let data = pack(name, Some(&source), empty_loot(), None, Some(physics)).unwrap();
        validate_archive(name, &data).unwrap();
        assert!(validate_archive(name, &data[..data.len() - 1]).is_err());
        assert_eq!(source.sim.physics.body_count(), body_count);
        assert_eq!(source.sim.physics.joint_count(), joint_count);
        drop((source, props));

        let record = parts(name, &data).unwrap();
        let mut returned = SimRuntime::new(&root, name, 3).unwrap();
        returned.sim.load_snapshot(record.sim).unwrap();
        let archived_tick = returned.sim.tick;
        let mut props = template;
        let staged = StagedPhysics::decode(&record, &props, archived_tick).unwrap();
        props.stage_offline_doors(&mut returned.sim, &staged.props).unwrap();
        returned.sim.advance_offline(300).unwrap();
        for _ in 0..2 {
            let staged = StagedPhysics::decode(&record, &props, archived_tick).unwrap();
            staged.restore(&mut props, &mut returned, &actor).unwrap();
            let restored = props.ragdolls.pose(0, identity, returned.sim.tick, 1.0).unwrap()
                .translate_model(Mat4::IDENTITY);
            assert!(restored.abs_diff_eq(pose, 1e-5));
            props.after_tick(&mut returned.sim);
            assert_eq!(returned.sim.physics.body_count(), body_count);
            assert_eq!(returned.sim.physics.joint_count(), joint_count);
        }
        assert!(returned.sim.remove_agent(0));
        assert!(returned.sim.respawn_agent(0, None));
        StagedPhysics::decode(&record, &props, archived_tick).unwrap()
            .restore(&mut props, &mut returned, &actor).unwrap();
        assert!(props.ragdolls.pose(0, identity, returned.sim.tick, 1.0).is_none());
        assert_eq!(returned.sim.physics.joint_count(), 0);
        assert_eq!(returned.sim.physics.body_count(), body_count - 7);
    }
}
