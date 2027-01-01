use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gwe_lua_api::SharedNet;
use gwe_net_session::net_app::discovery::{Beacon, LanBeacon, DEFAULT_BEACON_INTERVAL_MS};
use gwe_net_session::net_app::server_save::DecodedServerSections;
use gwe_net_session::net_app::{self, replication, NetConfig, NetRole, NetSession};
use gwe_save::{JobId, JobOutcome, SaveKind, Section, SlotIo, SlotManager, WaitSlotError};
use gwe_net_session::player::PlayerConfig;
use gwe_net_session::water_field::WaterField;
use gwe_sim::sim::{SimConfig, WorldSim};

use super::config::*;
use super::items::*;
use super::save::{self, LoadedSaveInfo, SaveExpect, SaveWriteInfo};
use super::checkpoint::{CheckpointScheduler, CheckpointStats};
use super::lifecycle::{ServerState, ShutdownRequest};
use super::summary::*;

struct PendingWrite {
    id: JobId,
    started: Instant,
    info: SaveWriteInfo,
}

impl PendingWrite {
    fn complete(mut self, result: Result<Option<JobOutcome>, WaitSlotError>) -> Result<SaveWriteInfo, String> {
        let job = result.map_err(|e| e.to_string())?
            .ok_or_else(|| format!("save job {} lost its completion", self.id))?;
        let info = job.slot_info().ok_or_else(|| {
            format!("cannot write save slot '{}': {}", self.info.slot,
                job.error().map_or_else(|| "superseded".to_owned(), |e| e.to_string()))
        })?;
        self.info.path = info.path.display().to_string();
        self.info.bytes = info.size as usize;
        self.info.queue_ms = job.queue_wait_ms;
        self.info.encode_ms = job.encode_ms;
        self.info.write_ms = (job.write_ms - job.encode_ms).max(0.0);
        Ok(self.info)
    }
}

/// LAN beacon runtime of the dedicated server (only created when `[server] lan_beacon` is on).
struct DedicatedLan {
    sender: LanBeacon,
    beacon: Beacon,
    interval_ms: u64,
    packets: u64,
    bytes: u64,
    errors: u64,
}

/// The dedicated server: authoritative [`WorldSim`] + host [`NetSession`] stepped at 60 Hz.
pub struct DedicatedServer {
    migration: Option<migration::Link>,
    rotation: Option<Rotation>,
    handoff: Option<handoff::Offer>,
    settings: ServerSettings,
    root: String,
    level: String,
    sim: WorldSim,
    session: NetSession,
    lua_net: Option<SharedNet>,
    frames: u64,
    ticks: u64,
    save: Option<String>,
    /// Level identity of the running server (handshake + save fingerprint).
    identity: net_app::LevelIdentity,
    /// Wave 44E: unknown optional sections preserved from `--load` (written back on `--save`).
    unknown_sections: Vec<Section>,
    /// Wave 44E: summary of the loaded save (`--load`).
    loaded_save: Option<LoadedSaveInfo>,
    /// `--net-demo-item`: adds the demo item near the first joined client's spawn.
    demo_item_pending: bool,
    /// Wave 23C: LAN beacon runtime (`None` when `[server] lan_beacon` is off: zero cost).
    lan: Option<DedicatedLan>,
    /// Wave 23C: configured LAN beacon port (for the summary even when disabled).
    lan_port: u16,
    started: Instant,
    /// Plan 100A/S2b, S3: lifecycle state; only `Running` may mutate the world/session.
    state: ServerState,
    /// Plan 100A/S2b: orderly shutdown request (service/console command or another thread).
    shutdown: ShutdownRequest,
    /// Plan 100A/S3: tick attempts blocked after stopping/finish (never mutate).
    blocked_ticks: u64,
    /// Plan 100A/S2a: periodic checkpoint scheduling and counters.
    checkpoint: CheckpointScheduler,
    writer: Option<SlotIo>,
    pending: Option<PendingWrite>,
    // ---- timing samples ----
    tick_ms: Vec<f64>,
    poll_us: Vec<f64>,
    tick_sum_ms: f64,
    tick_max_ms: f64,
    poll_sum_us: f64,
    // ---- accumulated Lua bridge counters ----
    lua_rpcs: u64,
    lua_events: u64,
    // ---- finish state ----
    finished: Option<DedicatedSummary>,
}

fn emit(line: &str) {
    println!("{line}");
    log::info!("{line}");
}

/// Sample cap for the p95 tick/poll windows (unbounded runs keep the first 60k samples
/// ≈ 16 minutes at 60 Hz and the running average / max for the rest).
const SAMPLE_CAP: usize = 60_000;

impl DedicatedServer {
    /// Resolves settings, builds the world and starts the host session (binds the UDP
    /// socket and logs `net: listening ...`). No renderer / GPU object is created.
    pub fn start(options: &DedicatedOptions) -> Result<Self, String> {
        let started = Instant::now();
        let loaded = load_settings(&options.root, &options.cli)?;
        for warning in &loaded.warnings {
            log::warn!("dedicated: {warning}");
            println!("dedicated: warning: {warning}");
        }
        match loaded.config_path.as_deref() {
            Some(path) => emit(&format!("dedicated: config '{path}' loaded")),
            None => emit(&format!(
                "dedicated: no config at '{}' (built-in defaults)",
                Path::new(&options.root).join(DEFAULT_CONFIG_PATH).display()
            )),
        }
        let settings = loaded.settings;
        let level = settings.level.clone();
        let root = options.root.clone();
        if let Some(slot) = options.save.as_deref() {
            save::validate_save_slot(slot).map_err(|e| format!("--save: {e}"))?;
        }        emit(&format!(
            "dedicated: name='{}' port={} max_clients={} level='{}' root='{}' tick={} Hz | interest {:.0} m / hysteresis {:.0} m | snapshot {} Hz | budget {} KiB/s | near {:.2} | far 1/{} idle 1/{} | frames {} | demo_item {}",
            settings.name,
            settings.port,
            settings.max_clients,
            level,
            root,
            settings.tick_rate,
            settings.interest_radius,
            settings.interest_hysteresis,
            settings.snapshot_hz,
            if settings.send_budget_kbps <= 0.0 {
                "unlimited".to_owned()
            } else {
                format!("{:.0}", settings.send_budget_kbps)
            },
            settings.near_fraction,
            settings.far_rate_divisor,
            settings.idle_rate_divisor,
            if options.frames == 0 { "until Ctrl+C".to_owned() } else { options.frames.to_string() },
            options.demo_item
        ));
        // ---- simulation world ----
        let mut migration = migration::Link::open(&root, &level,
            !options.travel_route.is_empty() || !options.travel_squad.is_empty())?;
        let sim_cfg = SimConfig {
            root: root.clone(),
            level: level.clone(),
            agents: options.sim.agents.checked_add(if options.travel_squad.is_empty() && migration.is_none(){0}else{32}).ok_or("too many agents")?,
            hz: settings.tick_rate,
            plan_budget: options.sim.plan_budget,
            plan_budget_us: options.sim.plan_budget_us,
            nav_budget: options.sim.nav_budget,
            nav_budget_us: options.sim.nav_budget_us,
            no_nav: options.sim.no_nav,
            alife: options.sim.alife,
            alife_squads: options.sim.alife_squads,
            alife_rate: options.sim.alife_rate,
            lua_module: options.sim.lua_module.clone(),
            lua_events: options.sim.lua_events,
            lua_tick_interval: options.sim.lua_tick_interval,
            lua_root: None,
            nav_floor_tolerance: options.sim.nav_floor,
            nav_forbid_steep: options.sim.nav_forbid_steep,
            nav_steep_max_angle_deg: options.sim.nav_angle_steep,
            nav_pick_cheap: options.sim.nav_pick_cheap,
            combat: options.sim.combat,
            combat_range: options.sim.combat_range,
            combat_damage: options.sim.combat_damage,
            heal_threshold: options.sim.heal_threshold,
            allow_overlap_spawn: false,
        };
        let mut sim = WorldSim::new(&sim_cfg).map_err(|e| format!("world init: {e}"))?;
        emit(&format!(
            "dedicated: world initialized level='{}' agents={} alife={} lua={} combat={} | load {:.1} ms",
            level,
            sim.agent_count(),
            sim.alife().is_some(),
            sim.lua().map(|lua| lua.module.as_str()).unwrap_or("off"),
            sim.combat_enabled(),
            started.elapsed().as_secs_f64() * 1e3
        ));
        if !options.travel_squad.is_empty() && options.load.is_none() {
            sim.reserve_travel_slots(32)?;
            sim.form_travel_party(&options.travel_squad)?;
        }
        if let Some(link) = migration.as_ref().filter(|_| options.load.is_none()) {
            link.seed(&mut sim)?;
        }
        for _ in 0..options.sim.warmup {
            sim.tick();
        }
        // ---- level identity for the handshake and the save fingerprint (same files as `gwe --host`) ----
        let map = net_app::session_map(&root, &net_app::WorldMap::ready(&level))
            .map_err(|e| format!("level identity: {e}"))?;
        let identity = map.identity().clone();
        let network_identity = map.network_identity();
        let level_hash = network_identity.combined_hash();
        // ---- wave 44E: optional server save load (GWESAVE slot or legacy GWESNAP path) ----
        let mut unknown_sections: Vec<Section> = Vec::new();
        let mut pending_sections: Option<DecodedServerSections> = None;
        let mut loaded_save: Option<LoadedSaveInfo> = None;
        let mut load_raw: Option<String> = None;
        if let Some(raw) = options.load.as_deref() {
            let expect = SaveExpect {
                level: &level,
                fingerprint: save::save_fingerprint(&identity),
                agents: sim.agent_count(),
                hz: settings.tick_rate,
                alife: sim.alife().is_some(),
                lua_module: sim.lua().map(|lua| lua.module.clone()),
                combat: sim.combat_enabled(),
                tick_rate: settings.tick_rate,
            };
            let loaded = save::load_save(&root, raw, &expect, &mut sim)
                .map_err(|e| format!("--load {raw}: {e}"))?;
            if let Some(reason) = &loaded.recovered_from {
                emit(&format!("dedicated: rolling back slot '{raw}' to '{}': {reason}", loaded.path));
            }
            if loaded.legacy {
                emit(&format!(
                    "dedicated: legacy GWESNAP snapshot loaded path='{}' bytes={} tick={} agents={} | world only: players/items/intents are not restored",
                    loaded.path, loaded.bytes, loaded.tick, loaded.agents
                ));
            } else {
                emit(&format!(
                    "dedicated: save loaded slot='{}' path='{}' bytes={} sections={} [{}] tick={} players={} items={} unknown={} [{}] | read={:.2} ms decode={:.2} ms world={:.2} ms",
                    loaded.slot,
                    loaded.path,
                    loaded.bytes,
                    loaded.sections.len(),
                    loaded.sections.join(", "),
                    loaded.tick,
                    loaded.players,
                    loaded.items,
                    loaded.unknown_sections.len(),
                    loaded.unknown_sections.join(", "),
                    loaded.read_ms,
                    loaded.decode_ms,
                    loaded.apply_world_ms
                ));
            }
            loaded_save = Some(loaded.info());
            unknown_sections = loaded.unknown;
            pending_sections = loaded.server_sections;
            load_raw = Some(raw.to_owned());
        }
        if let Some(link) = migration.as_mut() { link.restore(&mut sim, &mut unknown_sections)?; }
        // ---- host session with the shared replication config ----
        let rep_config = replication::ReplicationConfig::default()
            .with_snapshot_hz(settings.snapshot_hz)
            .with_interest(settings.interest_radius, settings.interest_hysteresis)
            .with_send_budget_kbps(settings.send_budget_kbps)
            .with_near_fraction(settings.near_fraction)
            .with_rate_divisors(settings.far_rate_divisor, settings.idle_rate_divisor);
        let mut session = NetSession::start_restored_host(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port: settings.port,
                max_clients: settings.max_clients,
                name: settings.name.clone(),
                identity: network_identity,
            },
            rep_config,
            |session| {
                session.sync_world_clock(sim.tick, sim.hz);
                // ---- wave 23C: reconnect grace window ----
                session.set_reconnect_grace(Duration::from_secs(u64::from(settings.reconnect_grace_s)));
                emit(&format!(
                    "dedicated: reconnect grace {:.0} s (resume tokens issued on request; 0 = disabled)",
                    settings.reconnect_grace_s
                ));
                // ---- authoritative player layer (22B) ----
                let player_cfg = PlayerConfig::from_root(&root);
                let focus = level_focus(&root, &level);
                session
                    .configure_players(&root, &level, player_cfg, focus, WaterField::default())
                    .map_err(|e| format!("player layer: {e}"))?;
                emit(&format!(
                    "dedicated: player layer enabled (tick {} Hz, state {} Hz, spawn [{:.2}, {:.2}, {:.2}])",
                    net_app::PLAYER_TICK_HZ,
                    net_app::PLAYER_STATE_HZ,
                    focus.center.x,
                    focus.center.y - player_cfg.capsule_center_offset(),
                    focus.center.z
                ));
                // ---- authoritative items (22C): level.spawn items, no static visuals ----
                let (world_items, item_warning) = load_level_items(&root, &level);
                let item_count = world_items.len();
                let items = DedicatedItems { world: world_items };
                session.configure_items(&items);
                if let Some(warning) = item_warning {
                    emit(&format!("dedicated: items: level.spawn unavailable ({warning})"));
                }
                emit(&format!(
                    "dedicated: items {item_count} world item(s) replicated as kind {}",
                    replication::KIND_ITEM
                ));
                // ---- wave 44E: apply the decoded server sections to the session ----
                if let Some(mut decoded) = pending_sections {
                    let cursor = unknown_sections.iter().find(|s| s.name=="TravelInventory");
                    if cursor.is_some_and(|s|s.version!=1){return Err("unsupported inventory cursor".into());}
                    session.restore_inventory_cursor(cursor.map(|s|s.bytes.as_slice()), &mut decoded)?;
                    let apply_started = Instant::now();
                    let applied = session.apply_server_sections(decoded).map_err(|e| {
                        format!(
                            "--load {}: server sections: {e}",
                            load_raw.as_deref().unwrap_or("?")
                        )
                    })?;
                    if let Some(i) = unknown_sections.iter().position(|s| s.name == "PlayerOrders") {
                        let section = unknown_sections.remove(i);
                        if section.version != 1 { return Err("unsupported player journal version".into()); }
                        session.restore_orders(&section.bytes)?;
                    }
                    let apply_session_ms = apply_started.elapsed().as_secs_f64() * 1e3;
                    emit(&format!(
                        "dedicated: save session restored players={} held={} dropped={} items={} authority_peers={} | apply={:.2} ms",
                        applied.peers,
                        applied.held,
                        applied.dropped,
                        applied.items,
                        applied.authority_peers,
                        apply_session_ms
                    ));
                    if let Some(info) = loaded_save.as_mut() {
                        info.held_players = applied.held;
                        info.dropped_players = applied.dropped;
                        info.apply_session_ms = apply_session_ms;
                    }
                }
                Ok(())
            },
        )
        .map_err(|e| format!("host session: {e}"))?;
        // ---- wave 23C: optional LAN beacon (no socket / timer when disabled) ----
        let actual_port = session
            .local_addr()
            .and_then(|addr| addr.rsplit(':').next()?.parse::<u16>().ok())
            .unwrap_or(settings.port);
        let mut lan = None;
        let mut lan_error = None;
        let configured_lan_port = settings.lan_port;
        if settings.lan_beacon {
            match LanBeacon::start(settings.lan_port) {
                Ok(sender) => {
                    let seed = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(0)
                        ^ (u64::from(std::process::id()) << 17);
                    let instance = gwe_net::SplitMix64::new(seed).next_u64().max(1);
                    let beacon = Beacon::new(
                        actual_port,
                        settings.max_clients,
                        0,
                        level_hash,
                        instance,
                        &settings.name,
                        &level,
                    );
                    emit(&format!(
                        "dedicated: LAN beacon enabled on udp {} (broadcast 255.255.255.255 + loopback 127.0.0.1,{} B, {} ms interval, advertised port {})",
                        settings.lan_port,
                        beacon.encode().len(),
                        DEFAULT_BEACON_INTERVAL_MS,
                        actual_port
                    ));
                    lan = Some(DedicatedLan {
                        sender,
                        beacon,
                        interval_ms: DEFAULT_BEACON_INTERVAL_MS,
                        packets: 0,
                        bytes: 0,
                        errors: 0,
                    });
                }
                Err(error) => {
                    lan_error = Some(error);
                }
            }
        }
        if let Some(error) = lan_error {
            log::error!("dedicated: LAN beacon disabled: {error}");
            println!("dedicated: LAN beacon disabled: {error}");
        }
        if options.demo_item && loaded_save.is_some() {
            emit("dedicated: --net-demo-item ignored for a loaded save (the saved Items section already holds the demo item if it existed)");
        }
        let demo_item_pending = options.demo_item && loaded_save.is_none();        // ---- Lua network bridge (`gwe.net.*`) when the world sim runs a Lua module ----
        let lua_net = sim.lua().map(|lua| {
            let shared = lua.api.net().clone();
            session.install_net_shared(shared.clone());
            shared
        });
        if lua_net.is_some() {
            emit("dedicated: Lua gwe.net bridge installed");
        }
        let writer = options.save.as_ref().map(|_| {
            let manager = SlotManager::for_appdata_kind(&root, gwe_save::slot::SlotKind::Server);
            SlotIo::with_limits(manager, 1, gwe_save::DEFAULT_MAX_PENDING_BYTES)
        });
        let rotation = Rotation::new(options, sim_cfg, &settings)?;
        if rotation.is_some() && (options.save.is_some() || options.load.is_some()) {
            sim.warm_travel_graph();
        }
        emit(&format!(
            "dedicated: protocol v{} | ready for {} client(s) | tick={} startup_ms={:.2}",
            gwe_net::PROTOCOL_VERSION,
            settings.max_clients,
            sim.tick,
            started.elapsed().as_secs_f64() * 1e3
        ));
        let checkpoint = CheckpointScheduler::new(
            settings.save_interval_s,
            options.save.is_some(),
            // The checkpoint interval counts from server readiness, not from world loading.
            Instant::now(),
        );
        Ok(Self {
            handoff: handoff::Offer::load(&root,&level,rotation.is_some())?,
            migration,
            rotation,
            settings,
            root,
            level,
            sim,
            session,
            lua_net,
            frames: options.frames,
            ticks: 0,
            save: options.save.clone(),
            identity,
            unknown_sections,
            loaded_save,
            demo_item_pending,
            lan,
            lan_port: configured_lan_port,
            started,
            state: ServerState::Running,
            shutdown: ShutdownRequest::new(),
            blocked_ticks: 0,
            checkpoint,
            writer,
            pending: None,
            tick_ms: Vec::new(),
            poll_us: Vec::new(),
            tick_sum_ms: 0.0,
            tick_max_ms: 0.0,
            poll_sum_us: 0.0,
            lua_rpcs: 0,
            lua_events: 0,
            finished: None,
        })
    }

    /// Resolved `[server]` settings.
    pub fn settings(&self) -> &ServerSettings {
        &self.settings
    }

    /// Current lifecycle state (plan 100A/S3).
    pub fn state(&self) -> ServerState {
        self.state
    }

    /// Clonable orderly-shutdown request (plan 100A/S2b): triggering it moves the server to
    /// `Stopping` and finishes through the normal save/summary path.
    pub fn shutdown_request(&self) -> ShutdownRequest {
        self.shutdown.clone()
    }

    /// Requests an orderly shutdown from the owner/service/console command.
    pub fn request_shutdown(&mut self) {
        self.shutdown.request();
        self.begin_stopping("shutdown requested");
    }

    /// Tick attempts blocked after `finish` (or while stopping); the world is unchanged.
    pub fn blocked_ticks(&self) -> u64 {
        self.blocked_ticks
    }

    /// Periodic checkpoint counters (plan 100A/S2a).
    pub fn checkpoint_stats(&self) -> CheckpointStats {
        self.checkpoint.stats()
    }

    /// Asset root.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Level name.
    pub fn level(&self) -> &str {
        &self.level
    }

    /// Bound UDP address (as reported by the transport; `0.0.0.0:<port>`).
    pub fn local_addr(&self) -> Option<String> {
        self.session.local_addr()
    }

    /// Address a local client connects to (`127.0.0.1:<port>` for the wildcard bind).
    pub fn connect_addr(&self) -> Option<String> {
        self.session
            .local_addr()
            .map(|addr| addr.replace("0.0.0.0", "127.0.0.1"))
    }

    /// The simulated world.
    pub fn sim(&self) -> &WorldSim {
        &self.sim
    }

    /// Wave 44E: summary of the loaded save (`--load`), when one was loaded.
    pub fn loaded_save(&self) -> Option<&LoadedSaveInfo> {
        self.loaded_save.as_ref()
    }

    /// The shared host session.
    pub fn session(&self) -> &NetSession {
        &self.session
    }

    /// Mutable access to the shared host session (host-side tests/diagnostics: e.g.
    /// `ServerPlayers::set_peer_state` to place a client for a scripted shot).
    pub fn session_mut(&mut self) -> &mut NetSession {
        &mut self.session
    }

    /// Lua network bridge handle when a Lua module is loaded.
    pub fn lua_net(&self) -> Option<&SharedNet> {
        self.lua_net.as_ref()
    }

    /// Server ticks executed so far.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Places the `--net-demo-item` `medkit` next to the first joined client's authoritative
    /// spawn (the server player spawn is resolved by `find_spawn_center` from the level
    /// geometry, so it is only known once a peer joined); no-op without pending flag/clients.
    fn place_pending_demo_item(&mut self) {
        if !self.demo_item_pending {
            return;
        }
        let position = match self.session.server_players() {
            Some(server) => server
                .player_states()
                .into_iter()
                .find(|state| state.peer != gwe_net::PeerId::SERVER)
                .map(|state| {
                    [
                        state.position[0] + 1.0,
                        state.position[1],
                        state.position[2],
                    ]
                }),
            None => None,
        };
        let Some(position) = position else {
            return;
        };
        self.demo_item_pending = false;
        if let Some(key) = self.session.add_demo_item("medkit", position) {
            log::info!("dedicated: demo item key {key} at [{:.2}, {:.2}, {:.2}]", position[0], position[1], position[2]);
        }
    }

    /// One fixed 60 Hz server tick: poll the socket (handshake/ping/input/player pump),
    /// apply queued intents against the world, pump the Lua network bridge, step `WorldSim`
    /// and publish replication snapshots, then run a due periodic checkpoint. Mirrors the
    /// application headless loop order.
    ///
    /// Plan 100A/S3: once the server is stopping or finished no step may mutate the world or
    /// the session; the blocked attempt is counted and the call returns immediately.
    pub fn tick_once(&mut self) {
        if self.state != ServerState::Running {
            self.blocked_ticks += 1;
            return;
        }
        if self.shutdown.is_requested() {
            self.begin_stopping("shutdown requested");
            self.blocked_ticks += 1;
            return;
        }
        let _z = gwe_profiler::zone!("server/tick");
        let tick_started = Instant::now();
        let poll_started = Instant::now();
        self.session.poll_for_world();
        if let Some(fatal) = self.session.take_fatal() {
            // Host sessions never fail fatally on their own; keep serving and log it.
            log::error!("dedicated: session fatal: {fatal}");
        }
        let poll_s = poll_started.elapsed().as_secs_f64() * 1e6;
        if let Some(mut offer) = self.handoff.take() {
            match offer.try_send(&mut self.session, &self.level, self.sim.tick) {
                Ok(false) => self.handoff = Some(offer),
                Ok(true) => emit("dedicated: single-player travel offered"),
                Err(e) => emit(&format!("dedicated: single-player travel refused: {e}")),
            }
        }
        if let Some(mut link) = self.migration.take() {
            match link.poll(&mut self.sim, &mut self.unknown_sections) {
                Ok(()) => self.migration = Some(link),
                Err(e) => emit(&format!("dedicated: migration suspended: {e}")),
            }
        }
        if let Some(mut rotation) = self.rotation.take() {
            match rotation.advance(self) {
                Ok(true) => self.rotation = Some(rotation),
                Ok(false) => emit("dedicated: route complete"),
                Err(error) => {
                    self.session.travel_abort();
                    emit(&format!("dedicated: route aborted: {error}"));
                }
            }
        }
        self.place_pending_demo_item();
        let _ = self.session.begin_world_tick(None, &mut self.sim);
        if let Some(shared) = self.lua_net.as_ref() {
            // Drain queued outgoing RPCs and publish session state to Lua (`poll` also
            // calls `sync_net_shared`; this is a cheap idempotent sync for the first tick).
            let _ = shared;
        }
        if let Some(lua) = self.sim.lua() {
            let report = lua.api.pump_net();
            self.lua_rpcs += report.rpcs as u64;
            self.lua_events += report.events as u64;
        }
        self.sim.tick();
        if let Some(lua) = self.sim.lua().filter(|lua| lua.module == "gwe_campaign") {
            let dialogs = lua.api.dialogs();
            dialogs.advance_quest_clock(self.sim.campaign_time().map(|t| {
                u128::from(t.day) * 86_400_000 + u128::from(t.day_ms)
            }));
            dialogs.observe_quest_actors(&self.level, |id| {
                let sim = &self.sim;
                let matches = |i: usize| sim.agent_identity(i).is_some_and(|a| a.0 == id);
                let idx = if matches(id as usize) {
                    id as usize
                } else {
                    (0..sim.agent_count()).find(|&i| matches(i))?
                };
                if sim.agent_removed(idx) {
                    return None;
                }
                Some((sim.agent_identity(idx)?.1, sim.agent_alive(idx)))
            });
        }
        self.session.commit_world_tick(&mut self.sim);
        self.tick_lan_beacon();
        self.ticks += 1;
        // The owner pays for snapshot capture and queue submission. Include
        // both in the tick latency, even though disk publication is detached.
        self.maybe_checkpoint();
        let tick_ms = tick_started.elapsed().as_secs_f64() * 1e3;
        self.tick_sum_ms += tick_ms;
        if tick_ms > self.tick_max_ms {
            self.tick_max_ms = tick_ms;
        }
        self.poll_sum_us += poll_s;
        // A rolling sample window keeps late stalls visible after 60k ticks.
        if self.tick_ms.len() < SAMPLE_CAP {
            self.tick_ms.push(tick_ms);
            self.poll_us.push(poll_s);
        } else {
            let slot = ((self.ticks - 1) % SAMPLE_CAP as u64) as usize;
            self.tick_ms[slot] = tick_ms;
            self.poll_us[slot] = poll_s;
        }
    }

    /// Runs the server at the fixed 60 Hz wall-clock pace until `stop` is set, the server's
    /// own [`ShutdownRequest`] is triggered, the `--frames` limit is reached or the server is
    /// already stopping, then shuts down cleanly (disconnects clients, saves the snapshot
    /// when `--save` was given, logs `dedicated: summary`) and returns the summary.
    /// Plan 100A/S3: a completed server returns the cached summary before entering the loop.
    pub fn run_paced(&mut self, stop: &AtomicBool) -> DedicatedSummary {
        if let Some(summary) = &self.finished {
            return summary.clone();
        }
        if self.state == ServerState::Running {
            let frame = Duration::from_secs_f64(1.0 / f64::from(self.settings.tick_rate.max(1)));
            let mut next = Instant::now();
            while self.state == ServerState::Running {
                if stop.load(Ordering::Relaxed) {
                    self.begin_stopping("stop flag set");
                    break;
                }
                if self.shutdown.is_requested() {
                    self.begin_stopping("shutdown requested");
                    break;
                }
                if self.frames != 0 && self.ticks >= self.frames {
                    self.begin_stopping("frame limit reached");
                    break;
                }
                let now = Instant::now();
                if now < next {
                    let _z = gwe_profiler::tracy_zone!("server/wait");
                    std::thread::sleep(next - now);
                }
                self.tick_once();
                gwe_profiler::frame_mark!();
                next += frame;
                let after = Instant::now();
                if next < after {
                    // Fell behind (hitch/start): drop the lost ticks instead of bursting.
                    next = after;
                }
            }
        }
        self.finish()
    }

    /// Moves a running server into [`ServerState::Stopping`] once and reports the reason.
    fn begin_stopping(&mut self, reason: &str) {
        if self.state == ServerState::Running {
            self.state = ServerState::Stopping;
            emit(&format!(
                "dedicated: stopping ({reason}) at tick {}",
                self.ticks
            ));
        }
    }

    #[cfg(test)]
    pub(crate) fn durable_test_checkpoint(&self) {
        let timeout = Duration::from_secs(30);
        let write = self.submit_snapshot(SaveKind::Autosave, timeout).unwrap();
        let receipt = self.writer.as_ref().unwrap().wait_timeout(write.id, timeout);
        write.complete(receipt).unwrap();
    }

    fn submit_snapshot(&self, kind: SaveKind, timeout: Duration) -> Result<PendingWrite, String> {
        let started = Instant::now();
        let writer = self.writer.as_ref().ok_or("save writer unavailable")?;
        let slot = self.save.as_deref().ok_or("missing save slot")?;
        let (file, info) = save::capture_save(
            &self.settings, &self.level, &self.identity, &self.sim,
            &self.session, self.ticks, slot, &self.unknown_sections,
        )?;
        let id = writer.submit_captured(kind, file, timeout.saturating_sub(started.elapsed()))?;
        Ok(PendingWrite { id, started, info })
    }

    /// Keep a single immutable capture in flight. Start the next interval
    /// after observation of a terminal result, including failed writes.
    fn maybe_checkpoint(&mut self) {
        if self.state != ServerState::Running || self.shutdown.is_requested() {
            return;
        }
        self.poll_checkpoint(Duration::ZERO);
        if self.pending.is_some() || !self.checkpoint.due(Instant::now()) {
            return;
        }
        let started = Instant::now();
        match self.submit_snapshot(SaveKind::Autosave, Duration::ZERO) {
            Ok(pending) => self.pending = Some(pending),
            Err(error) => self.record_checkpoint(started, Err(error)),
        }
    }

    fn poll_checkpoint(&mut self, timeout: Duration) {
        let Some(pending) = self.pending.take() else { return };
        let writer = self.writer.as_ref().expect("pending checkpoint has a writer");
        let outcome = writer.wait_timeout(pending.id, timeout);
        if timeout.is_zero() && matches!(outcome, Err(WaitSlotError::Timeout { .. })) {
            self.pending = Some(pending);
            return;
        }
        self.record_checkpoint(pending.started, pending.complete(outcome));
    }

    fn record_checkpoint(&mut self, started: Instant, result: Result<SaveWriteInfo, String>) {
        let slot = self.save.as_deref().unwrap_or_default();
        let duration_ms = started.elapsed().as_secs_f64() * 1e3;
        let completed = Instant::now();
        match result {
            Ok(info) => {
                self.checkpoint
                    .record_success(completed, info.tick, duration_ms);
                emit(&format!(
                    "dedicated: checkpoint slot='{}' path='{}' bytes={} sections={} [{}] tick={} players={} items={} | capture={:.2} ms queue={:.2} ms encode={:.2} ms write={:.2} ms total={:.2} ms",
                    info.slot,
                    info.path,
                    info.bytes,
                    info.sections.len(),
                    info.sections.join(", "),
                    info.tick,
                    info.players,
                    info.items,
                    info.capture_ms,
                    info.queue_ms,
                    info.encode_ms,
                    info.write_ms,
                    duration_ms
                ));
            }
            Err(error) => {
                self.checkpoint
                    .record_failure(completed, duration_ms, error.clone());
                log::error!(
                    "dedicated: periodic checkpoint slot '{}' failed: {error}",
                    slot
                );
                println!("dedicated: periodic checkpoint slot '{slot}' failed: {error}");
            }
        }
    }

    /// Periodic and final writes share one deadline. Only the mandatory
    /// job's own receipt can acknowledge the last completed world tick.
    fn finish_writer(&mut self) -> Result<SaveWriteInfo, String> {
        let timeout = self.writer.as_ref().ok_or("save writer unavailable")?.shutdown_timeout();
        let deadline = Instant::now() + timeout;
        let remaining = || deadline.saturating_duration_since(Instant::now());
        self.poll_checkpoint(remaining());
        let result = if remaining().is_zero() {
            Err("save deadline expired draining periodic publication".to_owned())
        } else {
            self.submit_snapshot(SaveKind::Mandatory, remaining()).and_then(|pending| {
                let writer = self.writer.as_ref().expect("writer retained through finish");
                let outcome = writer.wait_timeout(pending.id, remaining());
                pending.complete(outcome)
            })
        };
        let mut writer = self.writer.take().expect("writer retained through finish");
        writer.set_shutdown_timeout(remaining());
        if let gwe_save::ShutdownOutcome::Detached { pending_commit: Some(id), .. } = writer.shutdown() {
            return Err(format!("save deadline expired, pending_commit={id}, publication unconfirmed"));
        }
        result
    }

    /// Clean shutdown: stops the session (sends `Disconnect` to joined clients, logs the
    /// final status and `net: listening stopped`), writes the `--save` snapshot and logs the
    /// `dedicated: summary`. Idempotent: a repeated call returns the same summary,
    /// including a refused `--save` (`save_failure`, plan 66 §8 C6). The process exit code
    /// is decided by the caller (`run_cli` returns an error for a refused mandatory save).
    /// Plan 100A/S3: after the first call the server is in the terminal `Finished` state;
    /// world, session and summary never change again.
    pub fn finish(&mut self) -> DedicatedSummary {
        if let Some(summary) = &self.finished {
            return summary.clone();
        }
        if self.state == ServerState::Running {
            self.state = ServerState::Stopping;
        }
        if let Some(lua) = self.sim.lua() {
            let report = lua.api.pump_net();
            self.lua_rpcs += report.rpcs as u64;
            self.lua_events += report.events as u64;
        }
        let clients_at_shutdown = self.session.joined_count();
        // Save after the session is shut down (no tick runs in between).
        let last_rtt = self.session.transport_stats().rtt_ms_estimate;
        self.session.shutdown();
        let mut save_written: Option<SaveWriteInfo> = None;
        let mut save_failure: Option<SaveFailure> = None;
        if let Some(slot) = self.save.clone() {
            match self.finish_writer() {
                Ok(info) => {
                    emit(&format!(
                        "dedicated: save written slot='{}' path='{}' bytes={} sections={} [{}] tick={} players={} items={} unknown={} [{}] | capture={:.2} ms queue={:.2} ms encode={:.2} ms write={:.2} ms",
                        info.slot,
                        info.path,
                        info.bytes,
                        info.sections.len(),
                        info.sections.join(", "),
                        info.tick,
                        info.players,
                        info.items,
                        info.unknown_sections.len(),
                        info.unknown_sections.join(", "),
                        info.capture_ms,
                        info.queue_ms,
                        info.encode_ms,
                        info.write_ms
                    ));
                    save_written = Some(info);
                }
                Err(error) => {
                    log::error!("dedicated: {error}");
                    println!("dedicated: error: {error}");
                    save_failure = Some(SaveFailure {
                        slot: slot.to_owned(),
                        error,
                    });
                }
            }
        }
        let mut summary = self.build_summary(clients_at_shutdown, save_written, save_failure);
        summary.rtt_ms = last_rtt;
        emit(&format_summary(&summary, &self.settings));
        self.state = ServerState::Finished;
        self.finished = Some(summary.clone());
        summary
    }

    /// Wave 23C: sends the LAN beacon when due (1 Hz) with the current player count.
    /// Zero cost when `[server] lan_beacon` is off (`lan` is `None`: one branch per tick).
    fn tick_lan_beacon(&mut self) {
        let now_ms = self.started.elapsed().as_millis() as u64;
        // Plan 66B C4: the LAN beacon advertises joined and held (reserved) slots
        // separately so a fresh client is not told there is room when a grace
        // session holds it.
        let Some(lan) = self.lan.as_mut() else {
            return;
        };
        let slots = self.session.slot_availability();
        lan.beacon.set_slots(slots.joined, slots.reserved);
        let before_sent = lan.sender.sent();
        let before_errors = lan.sender.errors();
        match lan.sender.tick(&lan.beacon, now_ms, lan.interval_ms) {
            Ok(written) => {
                let packets = lan.sender.sent() - before_sent;
                lan.errors += lan.sender.errors() - before_errors;
                if written > 0 {
                    lan.packets += packets;
                    lan.bytes += written as u64;
                }
            }
            Err(error) => {
                lan.errors += lan.sender.errors() - before_errors;
                log::debug!("dedicated: LAN beacon send failed at {} ms: {error}", now_ms);
            }
        }
    }

    fn build_summary(
        &self,
        clients_at_shutdown: usize,
        save: Option<SaveWriteInfo>,
        save_failure: Option<SaveFailure>,
    ) -> DedicatedSummary {
        let transport = self.session.transport_stats();
        let (joins, leaves, rejects) = self.session.host_session_counts();
        let intents = self.session.intent_stats();
        let (events_sent, event_packets) = self.session.host_game_event_stats();
        let repl = self.session.host_replication_stats();
        let reconnect_stats = self.session.reconnect_stats();
        let player_stats = self.session.server_player_stats();
        let ticks = self.ticks.max(1);
        let checkpoint = self.checkpoint.stats();
        let mut sorted_ticks = self.tick_ms.clone();
        sorted_ticks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut sorted_polls = self.poll_us.clone();
        sorted_polls.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        DedicatedSummary {
            ticks: self.ticks,
            blocked_ticks: self.blocked_ticks,
            checkpoints_written: checkpoint.written,
            checkpoint_failures: checkpoint.failures,
            sim_tick: self.sim.tick,
            agents: self.sim.agent_count(),
            joins,
            leaves,
            rejects,
            clients: clients_at_shutdown,
            intents_received: intents.received,
            intents_accepted: intents.accepted,
            intents_rejected: intents.rejected,
            intents_by_kind: [
                intents.fire,
                intents.reload,
                intents.interact,
                intents.use_item,
                intents.pickup,
            ],
            damage: intents.damage,
            kills: intents.kills,
            events_sent,
            event_packets,
            snapshots_sent: repl.snapshots_sent,
            full_snapshots: repl.full_snapshots_sent,
            replication_spawns: repl.spawns_sent,
            replication_despawns: repl.despawns_sent,
            replication_dropped: repl.dropped_records,
            replication_coalesced: repl.coalesced,
            replication_rate_skipped: repl.rate_skipped,
            replication_epsilon_skipped: repl.epsilon_skipped,
            reconnect_grace_s: self.settings.reconnect_grace_s,
            reconnect_resumed: reconnect_stats.resumed,
            reconnect_expired: reconnect_stats.expired,
            lan_beacon: self.settings.lan_beacon,
            lan_port: self.lan_port,
            beacon_packets: self.lan.as_ref().map_or(0, |lan| lan.packets),
            beacon_bytes: self.lan.as_ref().map_or(0, |lan| lan.bytes),
            player_ticks: player_stats.map(|s| s.ticks).unwrap_or(0),
            player_avg_tick_us: player_stats.map(|s| s.avg_tick_us()).unwrap_or(0.0),
            lua_rpcs: self.lua_rpcs,
            lua_events: self.lua_events,
            tick_avg_ms: self.tick_sum_ms / ticks as f64,
            tick_p95_ms: percentile(&sorted_ticks, 0.95),
            tick_max_ms: self.tick_max_ms,
            poll_avg_us: self.poll_sum_us / ticks as f64,
            poll_p95_us: percentile(&sorted_polls, 0.95),
            packets_tx: transport.packets_sent,
            packets_rx: transport.packets_recv,
            bytes_tx: transport.bytes_sent,
            bytes_rx: transport.bytes_recv,
            retransmits: transport.retransmits,
            drops: transport.dropped,
            rtt_ms: transport.rtt_ms_estimate,
            elapsed_s: self.started.elapsed().as_secs_f64(),
            save,
            save_failure,
        }
    }
}

#[path = "rotation.rs"]
mod rotation;
use rotation::Rotation;

#[path = "handoff.rs"]
mod handoff;

#[path = "migration.rs"]
mod migration;
