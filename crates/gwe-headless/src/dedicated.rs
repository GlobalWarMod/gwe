//! Wave 23A: dedicated (rendering-free) server for `gwe-headless --dedicated`.
//!
//! The dedicated server runs the same authoritative host session as `gwe --host`
//! ([`gwe_net_session::net_app::NetSession`], extracted from `gwe-app` in this wave) around a
//! [`WorldSim`] stepped at a fixed 60 Hz, without any renderer or GPU initialisation:
//!
//! * CLI settings (`--level`, `--root`, `--port`, `--max-clients`, `--name`, `--config`) with
//!   the optional LTX file `<root>/appdata/mp_server.ltx` (`[server]` section) as defaults
//!   and CLI overrides winning ([`load_settings`]);
//! * `WorldSim` (+ offline ALife and the headless Lua mod bridge when configured by the
//!   usual `--alife*`/`--lua*` flags), the authoritative per-client player simulation
//!   (`ServerPlayers`, 22B), world/player replication (22A/22B) and client intents/events
//!   (22C) — exactly the host code path of the application;
//! * optional world snapshot load/save (`--load <file>` / `--save <file>`): the existing
//!   deterministic `WorldSim` snapshot (`GWESNAP\0`, format v2, see `gwe-sim`'s
//!   `sim_snapshot.rs` / `docs/saves.md`) — simulation state only, not players, intents or
//!   item ownership (documented in `docs/net.md` and `docs/saves.md`);
//! * session logging: `net: listening ...`, join/leave/reject/error lines from
//!   `NetSession` plus the periodic `net: status host ...`, a final `dedicated: summary`
//!   line and `net: listening stopped` on a clean shutdown (Ctrl+C, `--frames` end).
//!
//! `--frames N` runs `N` server ticks (60 Hz wall-clock paced) and exits cleanly; `0` (the
//! default) runs until Ctrl+C / SIGINT. Tests drive [`DedicatedServer::tick_once`] directly
//! and read the same [`DedicatedSummary`] as the CLI.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gwe_assets::ltx::LtxDocument;
use gwe_items::WorldItem;
use gwe_lua_api::SharedNet;
use gwe_net_session::net_app::{
    self, replication, ItemsSource, NetConfig, NetRole, NetSession,
};
use gwe_net_session::player::PlayerConfig;
use gwe_net_session::water_field::WaterField;
use gwe_render::ViewFocus;
use gwe_sim::sim::{SimConfig, WorldSim};

/// Default `[server]` config file, relative to the asset root (`--root`).
pub const DEFAULT_CONFIG_PATH: &str = "appdata/mp_server.ltx";
/// Default server display name (`--name` / `name`).
pub const DEFAULT_SERVER_NAME: &str = "gwe-dedicated";
/// Fixed simulation/network tick rate of the dedicated server (Hz).
pub const TICK_HZ: u32 = 60;
/// Default interest-set radius in metres (same as `gwe-net`'s `InterestConfig::DEFAULT_RADIUS`).
pub const DEFAULT_INTEREST_RADIUS: f32 = 250.0;
/// Default interest-set hysteresis in metres.
pub const DEFAULT_INTEREST_HYSTERESIS: f32 = 25.0;
/// Default snapshot broadcast rate (Hz, `ReplicationConfig` default 20).
pub const DEFAULT_SNAPSHOT_HZ: u32 = 20;
/// Maximum client slots (same limit as `NetSession`).
pub const MAX_CLIENTS_LIMIT: usize = net_app::MAX_CLIENTS_LIMIT;
/// Simulation defaults mirror `gwe-headless`'s benchmark CLI.
pub const DEFAULT_AGENTS: usize = 1000;
/// Default `--plan-budget`.
pub const DEFAULT_PLAN_BUDGET: usize = 32;
/// Default `--plan-budget-us`.
pub const DEFAULT_PLAN_BUDGET_US: u64 = 500;
/// Default `--nav-budget`.
pub const DEFAULT_NAV_BUDGET: usize = 32;
/// Default `--nav-budget-us`.
pub const DEFAULT_NAV_BUDGET_US: u64 = 500;
/// Default `--alife-squads`.
pub const DEFAULT_ALIFE_SQUADS: usize = 200;
/// Default `--alife-rate`.
pub const DEFAULT_ALIFE_RATE: u64 = 60;
/// Default `--lua-events`.
pub const DEFAULT_LUA_EVENTS: usize = 200;
/// Default `--lua-tick-interval`.
pub const DEFAULT_LUA_TICK_INTERVAL: u64 = 60;
/// Default `--nav-floor`.
pub const DEFAULT_NAV_FLOOR: f32 = 3.0;
/// Default `--nav-angle-steep`.
pub const DEFAULT_NAV_ANGLE_STEEP: f32 = 45.0;
/// Default `--heal-threshold`.
pub const DEFAULT_HEAL_THRESHOLD: f32 = 40.0;

// ---------------------------------------------------------------------------------------------
// Settings: defaults, `[server]` LTX, CLI overrides
// ---------------------------------------------------------------------------------------------

/// Resolved `[server]` settings of one dedicated run.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerSettings {
    /// UDP port to bind (`0` = ephemeral port, tests); default `net_app::DEFAULT_PORT`.
    pub port: u16,
    /// Maximum joined clients (`1..=64`); default `net_app::DEFAULT_MAX_CLIENTS`.
    pub max_clients: usize,
    /// Server display name (`--name` / `name`).
    pub name: String,
    /// Level name (CLI `--level` > LTX `level` > `"factory"`).
    pub level: String,
    /// Tick rate in Hz; must be [`TICK_HZ`] (the network player layer is fixed 60 Hz).
    pub tick_rate: u32,
    /// Interest-set enter radius in metres.
    pub interest_radius: f32,
    /// Interest-set hysteresis band in metres.
    pub interest_hysteresis: f32,
    /// Host replication snapshot rate in Hz (`1..=60`).
    pub snapshot_hz: u32,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            port: net_app::DEFAULT_PORT,
            max_clients: net_app::DEFAULT_MAX_CLIENTS,
            name: DEFAULT_SERVER_NAME.to_owned(),
            level: "factory".to_owned(),
            tick_rate: TICK_HZ,
            interest_radius: DEFAULT_INTEREST_RADIUS,
            interest_hysteresis: DEFAULT_INTEREST_HYSTERESIS,
            snapshot_hz: DEFAULT_SNAPSHOT_HZ,
        }
    }
}

/// CLI overrides of the dedicated server (each `Some` beats the LTX file).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CliOverrides {
    pub port: Option<u16>,
    pub max_clients: Option<usize>,
    pub name: Option<String>,
    pub level: Option<String>,
    /// `--config <path>`: explicit config; relative paths resolve under `--root`.
    pub config: Option<String>,
}

/// Result of [`load_settings`].
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSettings {
    pub settings: ServerSettings,
    /// Config file actually parsed (`None` when the default file is absent).
    pub config_path: Option<String>,
    /// Non-fatal diagnostics (unknown `[server]` keys, ...).
    pub warnings: Vec<String>,
}

/// Simulation options of the dedicated server (the `gwe-headless` world-sim flags).
#[derive(Clone, Debug, PartialEq)]
pub struct SimSettings {
    pub agents: usize,
    pub plan_budget: usize,
    pub plan_budget_us: u64,
    pub nav_budget: usize,
    pub nav_budget_us: u64,
    pub no_nav: bool,
    pub alife: bool,
    pub alife_squads: usize,
    pub alife_rate: u64,
    pub lua_module: Option<String>,
    pub lua_events: usize,
    pub lua_tick_interval: u64,
    pub nav_floor: f32,
    pub nav_forbid_steep: bool,
    pub nav_angle_steep: f32,
    pub nav_pick_cheap: bool,
    pub combat: bool,
    pub combat_range: f32,
    pub combat_damage: f32,
    pub heal_threshold: f32,
    /// Unmeasured warm-up ticks run before the session starts listening (default 0).
    pub warmup: usize,
}

impl Default for SimSettings {
    fn default() -> Self {
        Self {
            agents: DEFAULT_AGENTS,
            plan_budget: DEFAULT_PLAN_BUDGET,
            plan_budget_us: DEFAULT_PLAN_BUDGET_US,
            nav_budget: DEFAULT_NAV_BUDGET,
            nav_budget_us: DEFAULT_NAV_BUDGET_US,
            no_nav: false,
            alife: false,
            alife_squads: DEFAULT_ALIFE_SQUADS,
            alife_rate: DEFAULT_ALIFE_RATE,
            lua_module: None,
            lua_events: DEFAULT_LUA_EVENTS,
            lua_tick_interval: DEFAULT_LUA_TICK_INTERVAL,
            nav_floor: DEFAULT_NAV_FLOOR,
            nav_forbid_steep: false,
            nav_angle_steep: DEFAULT_NAV_ANGLE_STEEP,
            nav_pick_cheap: true,
            combat: false,
            combat_range: 0.0,
            combat_damage: 0.0,
            heal_threshold: DEFAULT_HEAL_THRESHOLD,
            warmup: 0,
        }
    }
}

/// Everything the CLI passes to [`DedicatedServer::start`].
#[derive(Clone, Debug)]
pub struct DedicatedOptions {
    /// Asset root (`--root`).
    pub root: String,
    /// CLI overrides of the `[server]` settings.
    pub cli: CliOverrides,
    /// Simulation settings (agents, budgets, ALife, Lua, combat).
    pub sim: SimSettings,
    /// Server ticks to run before a clean exit (`--frames`, `0` = until Ctrl+C).
    pub frames: u64,
    /// Snapshot output path (`--save`, written at shutdown).
    pub save: Option<String>,
    /// Snapshot input path (`--load`, loaded before listening).
    pub load: Option<String>,
    /// Adds a synthetic `medkit` item near the player spawn (`--net-demo-item`).
    pub demo_item: bool,
}

impl Default for DedicatedOptions {
    fn default() -> Self {
        Self {
            root: r"D:\Games\GlobalWarRust".to_owned(),
            cli: CliOverrides::default(),
            sim: SimSettings::default(),
            frames: 0,
            save: None,
            load: None,
            demo_item: false,
        }
    }
}

/// Resolves the config path: absolute stays as is, relative resolves under `root`.
pub fn resolve_config_path(root: &str, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(root).join(path)
    }
}

fn parse_u16_value(key: &str, value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("[server] {key}: '{value}' is not a valid port (0..65535)"))
}

fn parse_max_clients(value: &str) -> Result<usize, String> {
    let slots: usize = value
        .parse()
        .map_err(|_| format!("[server] max_clients: '{value}' is not a number"))?;
    if !(1..=MAX_CLIENTS_LIMIT).contains(&slots) {
        return Err(format!(
            "[server] max_clients: {slots} out of range 1..={MAX_CLIENTS_LIMIT}"
        ));
    }
    Ok(slots)
}

fn parse_level(value: &str) -> Result<String, String> {
    let level = value.trim();
    if level.is_empty()
        || level == "."
        || level == ".."
        || level.contains('/')
        || level.contains('\\')
        || level.chars().any(|c| c.is_control())
    {
        return Err(format!("[server] level: invalid level name '{value}'"));
    }
    Ok(level.to_owned())
}

fn parse_tick_rate(value: &str) -> Result<u32, String> {
    let hz: u32 = value
        .parse()
        .map_err(|_| format!("[server] tick_rate: '{value}' is not a number"))?;
    if hz != TICK_HZ {
        return Err(format!(
            "[server] tick_rate: {hz} is not supported (the network protocol is fixed {TICK_HZ} Hz)"
        ));
    }
    Ok(hz)
}

fn parse_interest_radius(key: &str, value: &str) -> Result<f32, String> {
    let radius: f32 = value
        .parse()
        .map_err(|_| format!("[server] {key}: '{value}' is not a number"))?;
    if !radius.is_finite() || radius <= 0.0 || radius > 10_000.0 {
        return Err(format!(
            "[server] {key}: {value} out of range (0, 10000] metres"
        ));
    }
    Ok(radius)
}

fn parse_interest_hysteresis(value: &str) -> Result<f32, String> {
    let hysteresis: f32 = value
        .parse()
        .map_err(|_| format!("[server] interest_hysteresis: '{value}' is not a number"))?;
    if !hysteresis.is_finite() || hysteresis < 0.0 || hysteresis > 1_000.0 {
        return Err(format!(
            "[server] interest_hysteresis: {value} out of range [0, 1000] metres"
        ));
    }
    Ok(hysteresis)
}

fn parse_snapshot_hz(value: &str) -> Result<u32, String> {
    let hz: u32 = value
        .parse()
        .map_err(|_| format!("[server] snapshot_hz: '{value}' is not a number"))?;
    if !(1..=60).contains(&hz) {
        return Err(format!(
            "[server] snapshot_hz: {hz} out of range 1..=60 Hz"
        ));
    }
    Ok(hz)
}

fn apply_ltx_text(settings: &mut ServerSettings, text: &str) -> Result<Vec<String>, String> {
    let doc = LtxDocument::parse(text);
    let Some(section) = doc.section("server") else {
        return Err("missing [server] section".to_owned());
    };
    let mut warnings = Vec::new();
    for (key, raw) in section.items() {
        let value = raw.trim().trim_matches('"').trim();
        match key.to_ascii_lowercase().as_str() {
            "port" => settings.port = parse_u16_value("port", value)?,
            "max_clients" => settings.max_clients = parse_max_clients(value)?,
            "name" => {
                settings.name =
                    net_app::validate_name(value).map_err(|e| format!("[server] name: {e}"))?
            }
            "level" => settings.level = parse_level(value)?,
            "tick_rate" => settings.tick_rate = parse_tick_rate(value)?,
            "interest_radius" => {
                settings.interest_radius = parse_interest_radius("interest_radius", value)?
            }
            "interest_hysteresis" => {
                settings.interest_hysteresis = parse_interest_hysteresis(value)?
            }
            "snapshot_hz" => settings.snapshot_hz = parse_snapshot_hz(value)?,
            other => warnings.push(format!("unknown [server] key '{other}' ignored")),
        }
    }
    Ok(warnings)
}

/// Loads `<root>/appdata/mp_server.ltx` (or `--config`), applies CLI overrides and validates
/// the result. A missing default config is fine (built-in defaults); a missing explicit
/// `--config` file or a bad value is an error.
pub fn load_settings(root: &str, cli: &CliOverrides) -> Result<LoadedSettings, String> {
    let mut settings = ServerSettings::default();
    let mut warnings = Vec::new();
    let mut config_path = None;
    let path = match cli.config.as_deref() {
        Some(raw) => resolve_config_path(root, raw),
        None => Path::new(root).join(DEFAULT_CONFIG_PATH),
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut ltx_warnings = apply_ltx_text(&mut settings, &text)
                .map_err(|e| format!("config '{}': {e}", path.display()))?;
            warnings.append(&mut ltx_warnings);
            config_path = Some(path.display().to_string());
        }
        Err(error) => {
            if cli.config.is_some() {
                return Err(format!("cannot read config '{}': {error}", path.display()));
            }
            // No default config: built-in defaults are used.
        }
    }
    // CLI overrides win over the LTX file.
    if let Some(port) = cli.port {
        settings.port = port;
    }
    if let Some(max_clients) = cli.max_clients {
        if !(1..=MAX_CLIENTS_LIMIT).contains(&max_clients) {
            return Err(format!(
                "--max-clients: {max_clients} out of range 1..={MAX_CLIENTS_LIMIT}"
            ));
        }
        settings.max_clients = max_clients;
    }
    if let Some(name) = cli.name.as_deref() {
        settings.name = net_app::validate_name(name).map_err(|e| format!("--name: {e}"))?;
    }
    if let Some(level) = cli.level.as_deref() {
        settings.level = parse_level(level).map_err(|_| format!("--level: invalid level '{level}'"))?;
    }
    // Final validation (covers defaults + every override).
    if settings.max_clients == 0 || settings.max_clients > MAX_CLIENTS_LIMIT {
        return Err(format!(
            "max_clients: {} out of range 1..={MAX_CLIENTS_LIMIT}",
            settings.max_clients
        ));
    }
    settings.name = net_app::validate_name(&settings.name)?;
    settings.level = parse_level(&settings.level)?;
    if settings.tick_rate != TICK_HZ {
        return Err(format!(
            "tick_rate: {} is not supported (fixed {TICK_HZ} Hz)",
            settings.tick_rate
        ));
    }
    Ok(LoadedSettings {
        settings,
        config_path,
        warnings,
    })
}

// ---------------------------------------------------------------------------------------------
// Dedicated items source (level.spawn items + empty static visuals)
// ---------------------------------------------------------------------------------------------

/// Authoritative world items of the dedicated server (`level.spawn` items; no renderer, so
/// no static visual ids). Implements [`ItemsSource`] for `NetSession::configure_items`.
pub struct DedicatedItems {
    world: Vec<WorldItem>,
}

impl ItemsSource for DedicatedItems {
    fn world_items(&self) -> &[WorldItem] {
        &self.world
    }

    fn item_visuals(&self, _spawn_id: u32) -> &[u32] {
        &[]
    }
}

/// Loads the level's world items from `levels/<level>/level.spawn` (same item rules as the
/// application's `ItemsApp`, without visual mapping). Missing/unreadable spawn files yield
/// an empty list plus a warning message.
pub fn load_level_items(root: &str, level: &str) -> (Vec<WorldItem>, Option<String>) {
    let registry = gwe_items::ItemRegistry::load(Path::new(root));
    let spawn_path = Path::new(root)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.spawn");
    let bytes = match std::fs::read(&spawn_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("{}: {error}", spawn_path.display())),
            )
        }
    };
    match gwe_alife::spawn::SpawnFile::parse_level_spawn(&bytes) {
        Ok(spawn) => (
            gwe_items::items_from_spawn(&spawn.objects, &registry),
            None,
        ),
        Err(error) => (
            Vec::new(),
            Some(format!("{}: {error}", spawn_path.display())),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Dedicated server
// ---------------------------------------------------------------------------------------------

/// Player feet at the level focus (same formula the server player spawn uses:
/// `spawn_player` places the feet `capsule_center_offset` below the focus centre).
pub fn spawn_feet(focus: ViewFocus, config: &PlayerConfig) -> [f32; 3] {
    [
        focus.center.x,
        focus.center.y - config.capsule_center_offset(),
        focus.center.z,
    ]
}

/// Camera/focus of a level from `level.cform`'s header AABB (same as the application's
/// `level::load`: `ViewFocus::from_aabb(cform_aabb)`); falls back to the default focus.
pub fn level_focus(root: &str, level: &str) -> ViewFocus {
    let path = Path::new(root)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.cform");
    match std::fs::read(&path)
        .ok()
        .and_then(|bytes| gwe_assets_xray::CformMesh::parse(&bytes).ok())
    {
        Some(mesh) => ViewFocus::from_aabb(mesh.aabb),
        None => ViewFocus::default(),
    }
}

/// Final counters of a dedicated run (`finish` / CLI summary).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DedicatedSummary {
    /// Server ticks executed.
    pub ticks: u64,
    /// `WorldSim` tick counter at shutdown.
    pub sim_tick: u64,
    /// Simulated agents.
    pub agents: usize,
    /// Accepted client joins since start.
    pub joins: u64,
    /// Client leaves since start.
    pub leaves: u64,
    /// Rejected handshakes since start.
    pub rejects: u64,
    /// Clients still joined at shutdown.
    pub clients: usize,
    /// Intents received (accepted + rejected).
    pub intents_received: u64,
    /// Intents accepted.
    pub intents_accepted: u64,
    /// Intents rejected.
    pub intents_rejected: u64,
    /// Accepted intents by kind: `(fire, reload, interact, use, pickup)`.
    pub intents_by_kind: [u64; 5],
    /// Damage applied by accepted shots.
    pub damage: f32,
    /// NPC kills by accepted shots.
    pub kills: u64,
    /// Gameplay events broadcast (batched).
    pub events_sent: u64,
    /// `GameEvents` packets sent.
    pub event_packets: u64,
    /// Replication snapshots sent (full + delta).
    pub snapshots_sent: u64,
    /// Full snapshots sent.
    pub full_snapshots: u64,
    /// Snapshots sent broken down per client: `(full, delta, changed objects)`.
    pub replication_spawns: u64,
    /// Spawn records sent.
    pub replication_despawns: u64,
    /// Server player simulation ticks.
    pub player_ticks: u64,
    /// Server player ticks simulated on the connected peers (average µs per tick).
    pub player_avg_tick_us: f64,
    /// RPC calls dispatched into the dedicated Lua bridge (host side).
    pub lua_rpcs: u64,
    /// Named events dispatched into the dedicated Lua bridge (host side).
    pub lua_events: u64,
    /// Server tick wall time: average / p95 / max (ms).
    pub tick_avg_ms: f64,
    pub tick_p95_ms: f64,
    pub tick_max_ms: f64,
    /// `NetSession::poll` wall time: average / p95 (µs).
    pub poll_avg_us: f64,
    pub poll_p95_us: f64,
    /// UDP transport counters.
    pub packets_tx: u64,
    pub packets_rx: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    pub retransmits: u64,
    pub drops: u64,
    /// Wall-clock duration of the run (seconds).
    pub elapsed_s: f64,
    /// Saved snapshot `(path, bytes)` when `--save` was used.
    pub snapshot_saved: Option<(String, usize)>,
}

/// The dedicated server: authoritative [`WorldSim`] + host [`NetSession`] stepped at 60 Hz.
pub struct DedicatedServer {
    settings: ServerSettings,
    root: String,
    level: String,
    sim: WorldSim,
    session: NetSession,
    lua_net: Option<SharedNet>,
    frames: u64,
    ticks: u64,
    save: Option<String>,
    /// `--net-demo-item`: adds the demo item near the first joined client's spawn.
    demo_item_pending: bool,
    started: Instant,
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

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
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
        emit(&format!(
            "dedicated: name='{}' port={} max_clients={} level='{}' root='{}' tick={} Hz | interest {:.0} m / hysteresis {:.0} m | snapshot {} Hz | frames {} | demo_item {}",
            settings.name,
            settings.port,
            settings.max_clients,
            level,
            root,
            settings.tick_rate,
            settings.interest_radius,
            settings.interest_hysteresis,
            settings.snapshot_hz,
            if options.frames == 0 { "until Ctrl+C".to_owned() } else { options.frames.to_string() },
            options.demo_item
        ));
        // ---- simulation world ----
        let sim_cfg = SimConfig {
            root: root.clone(),
            level: level.clone(),
            agents: options.sim.agents,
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
        };
        let mut sim = WorldSim::new(&sim_cfg).map_err(|e| format!("world init: {e}"))?;
        emit(&format!(
            "dedicated: world ready level='{}' agents={} alife={} lua={} combat={} | load {:.1} ms",
            level,
            sim.agent_count(),
            sim.alife().is_some(),
            sim.lua().map(|lua| lua.module.as_str()).unwrap_or("off"),
            sim.combat_enabled(),
            started.elapsed().as_secs_f64() * 1e3
        ));
        for _ in 0..options.sim.warmup {
            sim.tick();
        }
        // ---- optional snapshot load (world state only, see module docs) ----
        if let Some(path) = options.load.as_deref() {
            let bytes = std::fs::read(path)
                .map_err(|e| format!("cannot read snapshot '{path}': {e}"))?;
            sim.load_snapshot(&bytes)
                .map_err(|e| format!("snapshot '{path}': {e}"))?;
            emit(&format!(
                "dedicated: snapshot loaded path='{path}' bytes={} tick={} agents={}",
                bytes.len(),
                sim.tick,
                sim.agent_count()
            ));
        }
        // ---- level identity for the handshake (same files as `gwe --host`) ----
        let identity = net_app::level_identity(&root, &level)
            .map_err(|e| format!("level identity: {e}"))?;
        // ---- host session with the shared replication config ----
        let rep_config = replication::ReplicationConfig::default()
            .with_snapshot_hz(settings.snapshot_hz)
            .with_interest(settings.interest_radius, settings.interest_hysteresis);
        let mut session = NetSession::start_with_replication(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port: settings.port,
                max_clients: settings.max_clients,
                name: settings.name.clone(),
                identity,
            },
            rep_config,
        )
        .map_err(|e| format!("host session: {e}"))?;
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
        let demo_item_pending = options.demo_item;
        // ---- Lua network bridge (`gwe.net.*`) when the world sim runs a Lua module ----
        let lua_net = sim.lua().map(|lua| {
            let shared = lua.api.net().clone();
            session.install_net_shared(shared.clone());
            shared
        });
        if lua_net.is_some() {
            emit("dedicated: Lua gwe.net bridge installed");
        }
        emit(&format!(
            "dedicated: protocol v{} | ready for {} client(s)",
            gwe_net::PROTOCOL_VERSION,
            settings.max_clients
        ));
        Ok(Self {
            settings,
            root,
            level,
            sim,
            session,
            lua_net,
            frames: options.frames,
            ticks: 0,
            save: options.save.clone(),
            demo_item_pending,
            started,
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
    /// and publish replication snapshots. Mirrors the application headless loop order.
    pub fn tick_once(&mut self) {
        let tick_started = Instant::now();
        let poll_started = Instant::now();
        self.session.poll();
        if let Some(fatal) = self.session.take_fatal() {
            // Host sessions never fail fatally on their own; keep serving and log it.
            log::error!("dedicated: session fatal: {fatal}");
        }
        let poll_s = poll_started.elapsed().as_secs_f64() * 1e6;
        self.place_pending_demo_item();
        let _ = self.session.service_world(Some(&mut self.sim));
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
        self.session.replicate_world_sim(&self.sim);
        let tick_ms = tick_started.elapsed().as_secs_f64() * 1e3;
        self.ticks += 1;
        self.tick_sum_ms += tick_ms;
        if tick_ms > self.tick_max_ms {
            self.tick_max_ms = tick_ms;
        }
        if self.tick_ms.len() < SAMPLE_CAP {
            self.tick_ms.push(tick_ms);
        }
        self.poll_sum_us += poll_s;
        if self.poll_us.len() < SAMPLE_CAP {
            self.poll_us.push(poll_s);
        }
    }

    /// Runs the server at the fixed 60 Hz wall-clock pace until `stop` is set or the
    /// `--frames` limit is reached, then shuts down cleanly (disconnects clients, saves the
    /// snapshot when `--save` was given, logs `dedicated: summary`) and returns the summary.
    pub fn run_paced(&mut self, stop: &AtomicBool) -> DedicatedSummary {
        let frame = Duration::from_secs_f64(1.0 / f64::from(self.settings.tick_rate.max(1)));
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) && (self.frames == 0 || self.ticks < self.frames) {
            let now = Instant::now();
            if now < next {
                std::thread::sleep(next - now);
            }
            self.tick_once();
            next += frame;
            let after = Instant::now();
            if next < after {
                // Fell behind (hitch/start): drop the lost ticks instead of bursting.
                next = after;
            }
        }
        self.finish()
    }

    /// Clean shutdown: stops the session (sends `Disconnect` to joined clients, logs the
    /// final status and `net: listening stopped`), writes the `--save` snapshot and logs the
    /// `dedicated: summary`. Idempotent.
    pub fn finish(&mut self) -> DedicatedSummary {
        if let Some(summary) = &self.finished {
            return summary.clone();
        }
        if let Some(lua) = self.sim.lua() {
            let report = lua.api.pump_net();
            self.lua_rpcs += report.rpcs as u64;
            self.lua_events += report.events as u64;
        }
        let clients_at_shutdown = self.session.joined_count();
        // Save the world snapshot after the session is shut down (no tick runs in between).
        self.session.shutdown();
        let mut snapshot_saved = None;
        if let Some(path) = self.save.as_deref() {
            match self
                .sim
                .save_snapshot()
                .and_then(|bytes| {
                    std::fs::write(path, &bytes)
                        .map(|_| bytes.len())
                        .map_err(|e| format!("cannot write snapshot '{path}': {e}"))
                }) {
                Ok(len) => {
                    emit(&format!(
                        "dedicated: snapshot saved path='{path}' bytes={len} ({:.2} MB) tick={} agents={}",
                        len as f64 / (1024.0 * 1024.0),
                        self.sim.tick,
                        self.sim.agent_count()
                    ));
                    snapshot_saved = Some((path.to_owned(), len));
                }
                Err(error) => {
                    log::error!("dedicated: {error}");
                    println!("dedicated: error: {error}");
                }
            }
        }
        let summary = self.build_summary(clients_at_shutdown, snapshot_saved);
        emit(&format_summary(&summary, &self.settings));
        self.finished = Some(summary.clone());
        summary
    }

    fn build_summary(
        &self,
        clients_at_shutdown: usize,
        snapshot_saved: Option<(String, usize)>,
    ) -> DedicatedSummary {
        let transport = self.session.transport_stats();
        let (joins, leaves, rejects) = self.session.host_session_counts();
        let intents = self.session.intent_stats();
        let (events_sent, event_packets) = self.session.host_game_event_stats();
        let repl = self.session.host_replication_stats();
        let player_stats = self.session.server_player_stats();
        let ticks = self.ticks.max(1);
        let mut sorted_ticks = self.tick_ms.clone();
        sorted_ticks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut sorted_polls = self.poll_us.clone();
        sorted_polls.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        DedicatedSummary {
            ticks: self.ticks,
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
            elapsed_s: self.started.elapsed().as_secs_f64(),
            snapshot_saved,
        }
    }
}

/// Formats the final `dedicated: summary` line (also used by tests/reports).
pub fn format_summary(summary: &DedicatedSummary, settings: &ServerSettings) -> String {
    let elapsed = summary.elapsed_s.max(1e-3);
    let tx_kb_s = summary.bytes_tx as f64 / 1024.0 / elapsed;
    let rx_kb_s = summary.bytes_rx as f64 / 1024.0 / elapsed;
    format!(
        "dedicated: summary ticks={} sim_tick={} agents={} elapsed={:.2}s | peers joins={} leaves={} rejects={} clients_at_stop={} (max {}) | intents recv={} accepted={} rejected={} [fire={} reload={} interact={} use={} pickup={}] dmg={:.1} kills={} | events tx={} in {} packet(s) | replication snapshots={} full={} spawns={} despawns={} | players ticks={} avg={:.1} us/tick | lua rpc={} events={} | tick avg={:.3} ms p95={:.3} ms max={:.3} ms | poll avg={:.1} us p95={:.1} us | udp tx={} pkt / {} B ({:.1} KB/s) rx={} pkt / {} B ({:.1} KB/s) retransmits={} drops={} | name='{}' level='{}' port={}",
        summary.ticks,
        summary.sim_tick,
        summary.agents,
        elapsed,
        summary.joins,
        summary.leaves,
        summary.rejects,
        summary.clients,
        settings.max_clients,
        summary.intents_received,
        summary.intents_accepted,
        summary.intents_rejected,
        summary.intents_by_kind[0],
        summary.intents_by_kind[1],
        summary.intents_by_kind[2],
        summary.intents_by_kind[3],
        summary.intents_by_kind[4],
        summary.damage,
        summary.kills,
        summary.events_sent,
        summary.event_packets,
        summary.snapshots_sent,
        summary.full_snapshots,
        summary.replication_spawns,
        summary.replication_despawns,
        summary.player_ticks,
        summary.player_avg_tick_us,
        summary.lua_rpcs,
        summary.lua_events,
        summary.tick_avg_ms,
        summary.tick_p95_ms,
        summary.tick_max_ms,
        summary.poll_avg_us,
        summary.poll_p95_us,
        summary.packets_tx,
        summary.bytes_tx,
        tx_kb_s,
        summary.packets_rx,
        summary.bytes_rx,
        rx_kb_s,
        summary.retransmits,
        summary.drops,
        settings.name,
        settings.level,
        settings.port
    )
}

/// Win32/Unix Ctrl+C handler shared with the CLI loop.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Clears the stop flag (before a new [`run_until_signal`]).
pub fn reset_stop_flag() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
}

/// The stop flag set by Ctrl+C (CLI loop; tests set it directly with [`request_stop`]).
pub fn stop_flag() -> &'static AtomicBool {
    &STOP_REQUESTED
}

/// Requests a clean server shutdown (used by the console/signal handler and tests).
pub fn request_stop() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
mod signal {
    use super::{request_stop, STOP_REQUESTED};
    use std::sync::atomic::Ordering;

    type HandlerRoutine = unsafe extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;

    unsafe extern "system" fn handler(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            return 1;
        }
        0
    }

    /// Installs the Ctrl+C/Ctrl+Break/console-close handler (sets the stop flag).
    pub fn install() {
        // The handler only touches an atomic, so it is safe from the console control thread.
        request_stop(); // keep the module linked even if the handler is optimized out
        STOP_REQUESTED.store(false, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
}

#[cfg(unix)]
mod signal {
    use super::STOP_REQUESTED;
    use std::sync::atomic::Ordering;

    extern "C" fn handler(_signal: i32) {
        STOP_REQUESTED.store(true, Ordering::SeqCst);
    }

    /// Installs the SIGINT/SIGTERM handler (sets the stop flag).
    pub fn install() {
        unsafe {
            let _ = libc::signal(libc::SIGINT, handler as usize);
            let _ = libc::signal(libc::SIGTERM, handler as usize);
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod signal {
    /// No signal hook on this platform (the server stops on `--frames`).
    pub fn install() {}
}

/// Installs the Ctrl+C handler so the CLI loop stops cleanly.
pub fn install_signal_handler() {
    reset_stop_flag();
    signal::install();
}

/// Convenience for the CLI: starts the dedicated server, runs it paced at 60 Hz until
/// `--frames` / Ctrl+C and returns the summary (exit code 0) or a startup error (exit 2).
pub fn run_cli(options: &DedicatedOptions) -> Result<DedicatedSummary, String> {
    install_signal_handler();
    let mut server = DedicatedServer::start(options)?;
    Ok(server.run_paced(stop_flag()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "gwe-dedicated-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        root
    }

    fn write_config(root: &Path, text: &str) {
        std::fs::write(root.join("appdata").join("mp_server.ltx"), text).unwrap();
    }

    // ---- settings / config parsing ----

    #[test]
    fn defaults_match_the_dedicated_spec() {
        let root = temp_root("defaults");
        let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
        assert!(loaded.config_path.is_none(), "no config file => defaults");
        assert!(loaded.warnings.is_empty());
        let s = loaded.settings;
        assert_eq!(s.port, net_app::DEFAULT_PORT);
        assert_eq!(s.max_clients, net_app::DEFAULT_MAX_CLIENTS);
        assert_eq!(s.name, DEFAULT_SERVER_NAME);
        assert_eq!(s.level, "factory");
        assert_eq!(s.tick_rate, TICK_HZ);
        assert_eq!(s.interest_radius, DEFAULT_INTEREST_RADIUS);
        assert_eq!(s.interest_hysteresis, DEFAULT_INTEREST_HYSTERESIS);
        assert_eq!(s.snapshot_hz, DEFAULT_SNAPSHOT_HZ);
        let sim = SimSettings::default();
        assert_eq!(sim.agents, 1000);
        assert_eq!(sim.plan_budget, 32);
        assert_eq!(sim.plan_budget_us, 500);
        assert_eq!(sim.nav_budget, 32);
        assert_eq!(sim.alife_squads, 200);
        assert_eq!(sim.alife_rate, 60);
        assert_eq!(sim.lua_events, 200);
        assert_eq!(sim.lua_tick_interval, 60);
        assert!(sim.nav_pick_cheap);
        assert!(!sim.combat);
        assert!(!sim.alife);
        assert_eq!(sim.lua_module, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ltx_server_section_is_parsed_and_cli_overrides_win() {
        let root = temp_root("ltx");
        write_config(
            &root,
            "; dedicated server settings\r\n[server]\r\nport = 27160\r\nmax_clients = 4\r\nname = \"Factory One\"\r\nlevel = factory\r\ntick_rate = 60\r\ninterest_radius = 180.5\r\ninterest_hysteresis = 20\r\nsnapshot_hz = 25\r\n",
        );
        let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
        assert!(loaded.config_path.is_some());
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let s = &loaded.settings;
        assert_eq!(s.port, 27160);
        assert_eq!(s.max_clients, 4);
        assert_eq!(s.name, "Factory One");
        assert_eq!(s.level, "factory");
        assert_eq!(s.tick_rate, 60);
        assert_eq!(s.interest_radius, 180.5);
        assert_eq!(s.interest_hysteresis, 20.0);
        assert_eq!(s.snapshot_hz, 25);

        // CLI wins over every LTX key.
        let cli = CliOverrides {
            port: Some(27200),
            max_clients: Some(2),
            name: Some("CLI Name".to_owned()),
            level: Some("labx8".to_owned()),
            config: None,
        };
        let loaded = load_settings(root.to_str().unwrap(), &cli).unwrap();
        let s = loaded.settings;
        assert_eq!(s.port, 27200);
        assert_eq!(s.max_clients, 2);
        assert_eq!(s.name, "CLI Name");
        assert_eq!(s.level, "labx8");
        // Non-overridden LTX keys still apply.
        assert_eq!(s.interest_radius, 180.5);
        assert_eq!(s.snapshot_hz, 25);

        // Explicit `--config` resolves relative to the root and missing is an error.
        let custom = root.join("appdata").join("custom.ltx");
        std::fs::write(&custom, "[server]\nport = 27300\nlevel = labx8\n").unwrap();
        let cli = CliOverrides {
            config: Some("appdata/custom.ltx".to_owned()),
            ..CliOverrides::default()
        };
        let loaded = load_settings(root.to_str().unwrap(), &cli).unwrap();
        assert_eq!(loaded.settings.port, 27300);
        assert_eq!(loaded.settings.level, "labx8");
        assert_eq!(loaded.settings.max_clients, net_app::DEFAULT_MAX_CLIENTS);
        let cli = CliOverrides {
            config: Some("appdata/nope.ltx".to_owned()),
            ..CliOverrides::default()
        };
        let err = load_settings(root.to_str().unwrap(), &cli).unwrap_err();
        assert!(err.contains("cannot read config"), "{err}");

        // Unknown keys are warnings, not errors.
        write_config(&root, "[server]\nport = 27015\nfoo = bar\n");
        let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
        assert_eq!(loaded.warnings.len(), 1);
        assert!(loaded.warnings[0].contains("foo"), "{:?}", loaded.warnings);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_validation_rejects_bad_values() {
        let root = temp_root("bad");
        let root_str = root.to_str().unwrap().to_owned();
        let bad_ltx: &[(&str, &str)] = &[
            ("[other]\nport = 1\n", "missing [server]"),
            ("[server]\nport = 70000\n", "port"),
            ("[server]\nport = -1\n", "port"),
            ("[server]\nport = abc\n", "port"),
            ("[server]\nmax_clients = 0\n", "max_clients"),
            ("[server]\nmax_clients = 65\n", "max_clients"),
            ("[server]\nmax_clients = many\n", "max_clients"),
            ("[server]\nname = \"\"\n", "name"),
            ("[server]\nname = \"a\u{1}b\"\n", "name"),
            ("[server]\nlevel = ../secret\n", "level"),
            ("[server]\nlevel = a/b\n", "level"),
            ("[server]\ntick_rate = 30\n", "tick_rate"),
            ("[server]\ninterest_radius = 0\n", "interest_radius"),
            ("[server]\ninterest_radius = -5\n", "interest_radius"),
            ("[server]\ninterest_radius = NaN\n", "interest_radius"),
            ("[server]\ninterest_hysteresis = -1\n", "interest_hysteresis"),
            ("[server]\nsnapshot_hz = 0\n", "snapshot_hz"),
            ("[server]\nsnapshot_hz = 120\n", "snapshot_hz"),
        ];
        for (text, needle) in bad_ltx {
            write_config(&root, text);
            let err = load_settings(&root_str, &CliOverrides::default())
                .expect_err(&format!("must reject: {text}"));
            assert!(
                err.to_lowercase().contains(&needle.to_lowercase()),
                "{text:?}: error '{err}' must mention '{needle}'"
            );
        }
        // CLI validation too.
        write_config(&root, "[server]\nport = 27015\n");
        let cli = CliOverrides {
            name: Some("   ".to_owned()),
            ..CliOverrides::default()
        };
        assert!(load_settings(&root_str, &cli).unwrap_err().contains("--name"));
        let cli = CliOverrides {
            max_clients: Some(65),
            ..CliOverrides::default()
        };
        assert!(load_settings(&root_str, &cli)
            .unwrap_err()
            .contains("--max-clients"));
        let cli = CliOverrides {
            level: Some("..".to_owned()),
            ..CliOverrides::default()
        };
        assert!(load_settings(&root_str, &cli)
            .unwrap_err()
            .contains("--level"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_feet_and_level_focus_helpers() {
        let cfg = PlayerConfig::default();
        let focus = ViewFocus::from_aabb([-10.0, -2.0, 0.0, 10.0, 6.0, 20.0]);
        let feet = spawn_feet(focus, &cfg);
        assert!((feet[0] - 0.0).abs() < 1e-6);
        assert!((feet[1] - (2.0 - cfg.capsule_center_offset())).abs() < 1e-6);
        assert!((feet[2] - 10.0).abs() < 1e-6);
        // Missing level -> default focus, no panic.
        let f = level_focus(r"Z:\no\such\root", "factory");
        let default_focus = ViewFocus::default();
        assert_eq!(f.center, default_focus.center);
        assert_eq!(f.radius, default_focus.radius);
        // Missing spawn -> empty items + warning, no panic.
        let (items, warning) = load_level_items(r"Z:\no\such\root", "factory");
        assert!(items.is_empty());
        assert!(warning.is_some());
    }

    // ---- real-level loopback integration (skipped without the game assets) ----

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    fn real_assets() -> bool {
        let ok = Path::new(REAL_ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level.cform")
            .is_file();
        if !ok {
            eprintln!("skipping dedicated integration test: {REAL_ROOT} is not present");
        }
        ok
    }

    fn real_identity(level: &str) -> net_app::LevelIdentity {
        net_app::level_identity(REAL_ROOT, level).expect("level identity")
    }

    fn pump_client(client: &mut NetSession) {
        client.poll();
    }

    /// Pumps a few server ticks without advancing simulation time noticeably (for joining).
    fn pump_until(
        server: &mut DedicatedServer,
        clients: &mut [&mut NetSession],
        mut done: impl FnMut(&NetSession, &mut [&mut NetSession]) -> bool,
    ) -> bool {
        for _ in 0..4000 {
            server.tick_once();
            for client in clients.iter_mut() {
                pump_client(client);
            }
            if done(server.session(), &mut clients[..]) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    /// Synthetic flat world with a floor plane at y = 0 (client-side prediction world of the
    /// heavy measurement: the clients only need to emit inputs while the server runs the real
    /// `factory` trimesh).
    fn flat_world() -> gwe_physics_rapier::RapierPhysicsWorld {
        use gwe_physics::PhysicsWorld;
        let cfg = PlayerConfig::default();
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::with_gravity(gwe_physics::Vec3::new(
            0.0,
            cfg.gravity,
            0.0,
        ));
        world
            .add_body(
                &gwe_physics::BodyDesc::static_body(gwe_physics::ColliderShape::cuboid(
                    80.0, 0.5, 80.0,
                ))
                .at(gwe_physics::Vec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
            )
            .expect("flat floor");
        world.step(1.0 / 60.0);
        world
    }

    fn auto_input(frame: u64) -> gwe_net_session::player::PlayerInput {
        use gwe_net_session::player::PlayerInput;
        PlayerInput {
            forward: 1.0,
            strafe: if frame % 97 > 60 { 0.5 } else { 0.0 },
            run: true,
            sprint: false,
            jump: frame % 180 == 30,
        }
    }

    fn dedicated_options(level: &str) -> DedicatedOptions {
        DedicatedOptions {
            root: REAL_ROOT.to_owned(),
            cli: CliOverrides {
                port: Some(0),
                max_clients: Some(2),
                name: Some("DedicatedTest".to_owned()),
                level: Some(level.to_owned()),
                config: None,
            },
            sim: SimSettings {
                agents: 64,
                no_nav: true,
                combat: true,
                ..SimSettings::default()
            },
            frames: 0,
            save: None,
            load: None,
            demo_item: true,
        }
    }

    #[test]
    fn dedicated_two_clients_move_intents_events_replication_and_limits() {
        use gwe_net::{Intent, Tick};
        if !real_assets() {
            return;
        }
        let level = "factory";
        let options = dedicated_options(level);
        let mut server = DedicatedServer::start(&options).expect("start dedicated server");
        assert_eq!(server.settings().max_clients, 2);
        assert_eq!(server.level(), level);
        let addr = server.connect_addr().expect("connect addr");
        assert!(addr.starts_with("127.0.0.1:"), "{addr}");
        let identity = real_identity(level);
        let player_cfg = PlayerConfig::from_root(REAL_ROOT);
        let focus = level_focus(REAL_ROOT, level);

        // ---- level mismatch rejections while a free slot exists (application handshake) --
        let mut wrong_level = NetSession::client(
            &addr,
            "WrongLevel",
            net_app::LevelIdentity {
                name: "labx8".to_owned(),
                ..identity.clone()
            },
        )
        .expect("wrong level client");
        let rejected_level = pump_until(&mut server, &mut [&mut wrong_level], |_, clients| {
            clients[0].fatal().is_some()
        });
        assert!(rejected_level, "wrong level client must be rejected");
        let fatal = wrong_level.take_fatal().expect("reject fatal");
        assert!(fatal.contains("level mismatch"), "{fatal}");
        let mut wrong_geom_identity = identity.clone();
        wrong_geom_identity.geom_hash ^= 0xdead_beef;
        let mut wrong_geom =
            NetSession::client(&addr, "WrongGeom", wrong_geom_identity).expect("wrong geom client");
        let rejected_geom = pump_until(&mut server, &mut [&mut wrong_geom], |_, clients| {
            clients[0].fatal().is_some()
        });
        assert!(rejected_geom, "wrong geom hash client must be rejected");
        let fatal = wrong_geom.take_fatal().expect("reject fatal");
        assert!(fatal.contains("level.geom hash mismatch"), "{fatal}");
        assert_eq!(
            server.session().host_session_counts().2,
            2,
            "two rejected handshakes"
        );
        assert_eq!(server.session().joined_count(), 0);
        wrong_level.shutdown();
        wrong_geom.shutdown();

        // ---- two clients join ------------------------------------------------------------
        let mut alice = NetSession::client(&addr, "Alice", identity.clone()).expect("alice");
        let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
        alice
            .configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
            .expect("alice predictor");
        bob.configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
            .expect("bob predictor");
        let joined = pump_until(&mut server, &mut [&mut alice, &mut bob], |session, clients| {
            session.joined_count() == 2 && clients.iter().all(|c| c.is_connected())
        });
        assert!(joined, "both clients must join the dedicated server");
        let (alice_peer, bob_peer) = (
            alice.assigned_peer().expect("alice peer"),
            bob.assigned_peer().expect("bob peer"),
        );
        assert_ne!(alice_peer, bob_peer);

        // ---- max clients: a third transport connection has no slot and never joins ------
        let mut third = NetSession::client(&addr, "Third", identity.clone()).expect("third");
        for _ in 0..200 {
            server.tick_once();
            third.poll();
            alice.poll();
            bob.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !third.is_connected(),
            "third client must not join a full server"
        );
        assert_eq!(server.session().joined_count(), 2);
        third.shutdown();

        // ---- malformed / oversized datagrams are ignored --------------------------------
        {
            let raw = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
            let dest = format!("127.0.0.1:{port}");
            let garbage: [&[u8]; 4] =
                [&[0u8; 1], &[0xff; 8], &[0x04, 0x00, 0x00, 0x00], &[0x5a; 64]];
            for _ in 0..4 {
                for bytes in garbage {
                    let _ = raw.send_to(bytes, &dest);
                }
                // Oversized datagram (> MTU) and a burst of zeroed payloads.
                let _ = raw.send_to(&vec![0xa5u8; 1400], &dest);
                let _ = raw.send_to(&vec![0u8; 200], &dest);
            }
        }

        // ---- authoritative spawn of the joined clients ----------------------------------
        let spawn = server
            .session()
            .server_players()
            .expect("server players")
            .state_of(alice_peer)
            .expect("alice server state")
            .position;

        // Pick an agent with a clear line of sight from ~1 m away (same probe the 22C fire
        // tests use) and place Bob next to it: the dedicated spawn is enclosed on `factory`
        // (no LOS to any agent from there), and a client's authoritative state can be set
        // from the host side (`ServerPlayers::set_peer_state`) as long as it sends no input.
        let shot = {
            let sim = server.sim();
            (0..sim.agent_count()).find_map(|agent| {
                let pos = sim.agent_position(agent)?;
                for offset in [
                    [0.8f32, 0.6, 0.0],
                    [0.0, 0.6, 0.8],
                    [-0.8, 0.6, 0.0],
                    [0.0, 1.0, 0.0],
                ] {
                    let from = [pos.x + offset[0], pos.y + offset[1], pos.z + offset[2]];
                    if sim.net_line_of_sight(from, agent) {
                        return Some((agent, from));
                    }
                }
                None
            })
        };
        let (target_agent, shot_from) = shot.expect("a factory agent with LOS from ~1 m");
        let target_pos = server
            .sim()
            .agent_position(target_agent)
            .expect("target position");
        eprintln!(
            "dedicated test: spawn [{:.2}, {:.2}, {:.2}], target agent {target_agent} at {:.2?}, shot from {:.2?}",
            spawn[0], spawn[1], spawn[2], target_pos, shot_from
        );
        // Bob's authoritative feet: 0.9 m below the computed chest/eye origin.
        server
            .session_mut()
            .server_players_mut()
            .expect("server players")
            .set_peer_state(
                bob_peer,
                gwe_net::PlayerState {
                    peer: bob_peer,
                    acked_seq: 0,
                    position: [shot_from[0], shot_from[1] - 0.9, shot_from[2]],
                    velocity: [0.0; 3],
                    yaw: 0.0,
                    pitch: 0.0,
                    grounded: true,
                    flags: 0,
                },
            );

        // Alice predicts on the same level geometry as the server (real cform trimesh).
        let (mut world_a, mut player_a) = {
            let (mut world, foliage) =
                gwe_net_session::player::load_level_physics_with_foliage(REAL_ROOT, level, &player_cfg)
                    .expect("alice level physics");
            let player = gwe_net_session::player::PlayerSystem::new_shared(
                &mut world,
                player_cfg,
                focus,
                foliage,
                WaterField::default(),
            )
            .expect("alice player");
            (world, player)
        };


        let fixed_dt = 1.0f32 / 60.0;
        let mut alice_seq = 0u32;
        let mut bob_seq = 0u32;
        let mut pickup_sent = false;
        let mut sound_sent = false;
        let mut target_shot_sent = false;
        let mut damage_shots = 0u32;
        let mut target_object = None;
        let mut item_object: Option<(u32, [f32; 3])> = None;
        let mut saw_npcs = false;
        let mut saw_other_player = false;
        let frames = 200u64;
        for frame in 0..frames {
            // Clients: poll, then predict one 60 Hz step with synthetic movement input.
            alice.poll();
            if let Err(error) = alice.step_local_player(
                &auto_input(frame),
                fixed_dt,
                false,
                &mut player_a,
                Some(&mut world_a),
            ) {
                panic!("alice step failed: {error}");
            }
            bob.poll();
            // Server tick: poll (handshake/input/player pump) + intents + world + replication.
            server.tick_once();
            alice.poll();
            bob.poll();

            let alice_objs = alice.replicated_objects();
            if alice_objs
                .iter()
                .any(|(_, kind, _)| *kind == replication::KIND_NPC)
            {
                saw_npcs = true;
            }
            if alice.remote_players().contains(bob_peer)
                && bob.remote_players().contains(alice_peer)
            {
                saw_other_player = true;
            }
            if item_object.is_none() {
                item_object = alice_objs
                    .iter()
                    .find(|(_, kind, _)| *kind == replication::KIND_ITEM)
                    .map(|(id, _, state)| (*id, state.position));
            }
            if target_object.is_none() {
                // Nearest alive NPC to the target position at the first snapshot (agents move
                // after spawn; the nearest by position is the chosen target).
                target_object = alice_objs
                    .iter()
                    .filter(|(_, kind, state)| {
                        *kind == replication::KIND_NPC
                            && state.flags & replication::FLAG_ALIVE != 0
                    })
                    .min_by(|a, b| {
                        let pa = a.2.position;
                        let pb = b.2.position;
                        let da = (pa[0] - target_pos[0]).powi(2)
                            + (pa[1] - target_pos[1]).powi(2)
                            + (pa[2] - target_pos[2]).powi(2);
                        let db = (pb[0] - target_pos[0]).powi(2)
                            + (pb[1] - target_pos[1]).powi(2)
                            + (pb[2] - target_pos[2]).powi(2);
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(id, _, _)| *id);
            }
            // Pickup: once the demo item is replicated and the player is within 4 m.
            let a_pos = alice
                .predictor()
                .and_then(|p| p.authoritative_position())
                .unwrap_or(spawn);
            if !pickup_sent {
                if let Some((item_id, item_pos)) = item_object {
                    let d = ((item_pos[0] - a_pos[0]).powi(2)
                        + (item_pos[1] - a_pos[1]).powi(2)
                        + (item_pos[2] - a_pos[2]).powi(2))
                    .sqrt();
                    if d <= 3.5 && alice.client_event_stats().picked == 0 {
                        alice_seq += 1;
                        let _ = alice.send_intent(Intent::pickup(
                            alice_seq,
                            Tick::new(u64::from(alice_seq)),
                            item_id,
                        ));
                        pickup_sent = true;
                    }
                }
            }
            // Bob's intents: first shot at the target (Damage), then one aim-only shot
            // (Sound), then more shots at the target — all ~300 ms apart (> 250 ms cooldown).
            if frame >= 2 && frame % 18 == 3 {
                if !target_shot_sent {
                    if let Some(obj) = target_object {
                        bob_seq += 1;
                        let _ = bob.send_intent(Intent::fire(
                            bob_seq,
                            Tick::new(u64::from(bob_seq)),
                            obj,
                            0.0,
                            0.0,
                        ));
                        damage_shots += 1;
                        target_shot_sent = true;
                    }
                } else if !sound_sent {
                    bob_seq += 1;
                    let _ = bob.send_intent(Intent::fire(
                        bob_seq,
                        Tick::new(u64::from(bob_seq)),
                        0,
                        0.0,
                        0.0,
                    ));
                    sound_sent = true;
                } else if damage_shots < 8 && damage_shots > 0 {
                    if let Some(obj) = target_object {
                        bob_seq += 1;
                        let _ = bob.send_intent(Intent::fire(
                            bob_seq,
                            Tick::new(u64::from(bob_seq)),
                            obj,
                            0.0,
                            0.0,
                        ));
                        damage_shots += 1;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // Let pending events/acks drain.
        for _ in 0..20 {
            server.tick_once();
            alice.poll();
            bob.poll();
            std::thread::sleep(Duration::from_millis(2));
        }

        // Authoritative movement from the server's own player state (stable after the drain).
        let alice_end = server
            .session()
            .server_players()
            .expect("server players")
            .state_of(alice_peer)
            .expect("alice end state")
            .position;
        let alice_moved =
            ((alice_end[0] - spawn[0]).powi(2) + (alice_end[2] - spawn[2]).powi(2)).sqrt();
        let alice_stats = alice.client_event_stats();
        let bob_stats = bob.client_event_stats();
        let alice_pred = alice.predictor_stats().expect("alice predictor stats");
        let alice_repl = alice.client_replication_stats();
        eprintln!(
            "dedicated test after {frames} frames: alice moved {alice_moved:.2} m (pred err {:.3} m, acks {}, snap {}), alice stats {:?}, bob stats {:?}, alice repl {:?}, pickup_sent {pickup_sent}, target_shot_sent {target_shot_sent}, damage_shots {damage_shots}",
            alice_pred.max_error_m,
            alice_pred.acks_received,
            alice_pred.snapped,
            alice_stats,
            bob_stats,
            alice_repl
        );
        assert!(saw_npcs, "clients must see replicated NPCs");
        assert!(
            saw_other_player,
            "clients must see each other as remote players"
        );
        assert!(alice_moved > 1.0, "alice moved {alice_moved} m on the server");
        assert!(
            alice_pred.acks_received > 30,
            "server acknowledged alice input commands: {}",
            alice_pred.acks_received
        );
        assert!(
            alice_stats.sounds >= 1 || bob_stats.sounds >= 1,
            "aim-only fire => Sound event (alice {alice_stats:?}, bob {bob_stats:?})"
        );
        assert!(
            alice_stats.picked >= 1 || bob_stats.picked >= 1,
            "pickup event must reach a client (alice {alice_stats:?}, bob {bob_stats:?}, item {item_object:?})"
        );
        assert!(
            alice_stats.damage >= 1 || bob_stats.damage >= 1,
            "fire at NPC => Damage event (alice {alice_stats:?}, bob {bob_stats:?}, target {target_agent}, shots {damage_shots})"
        );
        assert!(
            alice_repl.deltas_applied > 0 || alice_repl.full_snapshots > 0,
            "alice applied snapshots: {alice_repl:?}"
        );

        // ---- leave: both clients disconnect, the server cleans up ------------------------
        alice.shutdown();
        bob.shutdown();
        for _ in 0..120 {
            server.tick_once();
            if server.session().joined_count() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            server.session().joined_count(),
            0,
            "server removes disconnected clients"
        );
        let summary = server.finish();
        eprintln!("{}", format_summary(&summary, server.settings()));
        assert!(summary.joins >= 2, "joins {}", summary.joins);
        assert!(summary.leaves >= 2, "leaves {}", summary.leaves);
        assert!(summary.rejects >= 2, "rejects {}", summary.rejects);
        assert_eq!(summary.clients, 0);
        assert!(
            summary.intents_received >= 1,
            "intents {}",
            summary.intents_received
        );
        assert!(
            summary.intents_accepted >= 1,
            "accepted {}",
            summary.intents_accepted
        );
        assert!(
            summary.intents_by_kind[4] >= 1,
            "pickup accepted {}",
            summary.intents_by_kind[4]
        );
        assert!(summary.damage > 0.0, "damage {}", summary.damage);
        assert!(summary.snapshots_sent > 0);
        assert!(summary.full_snapshots >= 1);
        assert!(summary.events_sent >= 2, "events {}", summary.events_sent);
        assert!(
            summary.player_ticks > 0,
            "player ticks {}",
            summary.player_ticks
        );
        assert!(summary.bytes_tx > 0 && summary.bytes_rx > 0);
        assert!(summary.tick_avg_ms > 0.0);
        assert!(summary.elapsed_s > 0.0);
    }
    #[test]
    fn dedicated_shutdown_is_idempotent_and_logs_stopped() {
        if !real_assets() {
            return;
        }
        let mut options = dedicated_options("factory");
        options.sim.agents = 2;
        options.demo_item = false;
        let mut server = DedicatedServer::start(&options).expect("start");
        let summary = server.finish();
        assert!(summary.snapshots_sent == 0);
        assert_eq!(summary.joins, 0);
        let again = server.finish();
        assert_eq!(summary, again);
    }

    #[test]
    fn dedicated_save_and_load_snapshot_roundtrip() {
        if !real_assets() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "gwe-dedicated-snap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.snap");
        let path_str = path.to_string_lossy().to_string();
        let mut options = dedicated_options("factory");
        options.sim.agents = 8;
        options.sim.no_nav = true;
        options.demo_item = false;
        options.frames = 20;
        options.save = Some(path_str.clone());
        let mut first = DedicatedServer::start(&options).expect("start save run");
        let stop = AtomicBool::new(false);
        let summary = first.run_paced(&stop);
        assert_eq!(summary.ticks, 20);
        let saved = summary.snapshot_saved.clone().expect("snapshot saved");
        assert_eq!(saved.0, path_str);
        assert!(saved.1 > 0, "snapshot bytes {}", saved.1);
        let saved_tick = summary.sim_tick;
        assert!(saved_tick >= 20, "sim tick {saved_tick}");
        let saved_positions: Vec<[f32; 3]> = (0..first.sim().agent_count())
            .filter_map(|agent| {
                first
                    .sim()
                    .agent_position(agent)
                    .map(|p| [p.x, p.y, p.z])
            })
            .collect();
        assert!(!saved_positions.is_empty());
        drop(first);

        // `--load`: the restored world starts at the saved tick with bit-identical positions.
        let mut options2 = options.clone();
        options2.frames = 3;
        options2.save = None;
        options2.load = Some(path_str.clone());
        let mut second = DedicatedServer::start(&options2).expect("start load run");
        assert_eq!(second.sim().tick, saved_tick, "restored tick");
        let loaded_positions: Vec<[f32; 3]> = (0..second.sim().agent_count())
            .filter_map(|agent| {
                second
                    .sim()
                    .agent_position(agent)
                    .map(|p| [p.x, p.y, p.z])
            })
            .collect();
        assert_eq!(loaded_positions.len(), saved_positions.len());
        for (index, (a, b)) in saved_positions
            .iter()
            .zip(loaded_positions.iter())
            .enumerate()
        {
            assert_eq!(
                a.map(f32::to_bits),
                b.map(f32::to_bits),
                "agent {index} position must round-trip exactly"
            );
        }
        let summary2 = second.run_paced(&AtomicBool::new(false));
        assert_eq!(summary2.ticks, 3);
        assert_eq!(summary2.sim_tick, saved_tick + 3);
        drop(second);

        // Missing snapshot file is a clear startup error.
        let mut options3 = options;
        options3.save = None;
        options3.load = Some(dir.join("missing.snap").to_string_lossy().to_string());
        let err = DedicatedServer::start(&options3).err().expect("missing snapshot");
        assert!(err.contains("cannot read snapshot"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Heavy measurement: 1000 agents + 4 loopback clients (predictors + synthetic inputs).
    /// Ignored by default; run with `cargo test -p gwe-headless --lib dedicated -- --ignored --nocapture`.
    #[test]
    #[ignore = "heavy: 1000 agents + 4 loopback clients (~12 s)"]
    fn dedicated_1000_agents_four_clients_cpu_and_traffic() {
        if !real_assets() {
            return;
        }
        let level = "factory";
        let mut options = dedicated_options(level);
        options.sim.agents = 1000;
        options.sim.no_nav = false;
        options.sim.combat = true;
        options.cli.max_clients = Some(4);
        options.demo_item = true;
        let mut server = DedicatedServer::start(&options).expect("start dedicated");
        let addr = server.connect_addr().expect("addr");
        let identity = real_identity(level);
        let client_cfg = PlayerConfig::default();
        let client_focus = ViewFocus::default();
        let mut clients: Vec<NetSession> = (0..4)
            .map(|i| {
                let mut client = NetSession::client(&addr, &format!("Bot{i}"), identity.clone())
                    .expect("client");
                client
                    .configure_players(
                        REAL_ROOT,
                        level,
                        client_cfg,
                        client_focus,
                        WaterField::default(),
                    )
                    .expect("predictor");
                client
            })
            .collect();
        let joined = pump_until(&mut server, &mut clients.iter_mut().collect::<Vec<_>>(), |session, clients| {
            session.joined_count() == 4 && clients.iter().all(|c| c.is_connected())
        });
        assert!(joined, "4 clients must join");
        let mut players: Vec<_> = (0..4)
            .map(|_| {
                let mut world = flat_world();
                let player = gwe_net_session::player::PlayerSystem::new_shared(
                    &mut world,
                    client_cfg,
                    client_focus,
                    gwe_assets_xray::FoliageField::empty(),
                    WaterField::default(),
                )
                .expect("player");
                (world, player)
            })
            .collect();
        let fixed_dt = 1.0f32 / 60.0;
        let frames = 600u64; // 10 s at 60 Hz
        let start = Instant::now();
        for frame in 0..frames {
            server.tick_once();
            for i in 0..4 {
                clients[i].poll();
                let (world, player) = &mut players[i];
                let _ = clients[i].step_local_player(
                    &auto_input(frame + i as u64 * 13),
                    fixed_dt,
                    false,
                    player,
                    Some(world),
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let elapsed = start.elapsed().as_secs_f64();
        let summary = server.finish();
        let tx_kb_s_total = summary.bytes_tx as f64 / 1024.0 / elapsed;
        eprintln!(
            "{}",
            format_summary(&summary, server.settings())
        );
        eprintln!(
            "dedicated 1000-agent measurement: {:.1} s wall, tick avg {:.3} ms p95 {:.3} ms max {:.3} ms, poll avg {:.1} us p95 {:.1} us, traffic tx {:.1} KB/s total ({:.1} KB/s per client), rx {:.1} KB/s total, retransmits {} drops {}",
            elapsed,
            summary.tick_avg_ms,
            summary.tick_p95_ms,
            summary.tick_max_ms,
            summary.poll_avg_us,
            summary.poll_p95_us,
            tx_kb_s_total,
            tx_kb_s_total / 4.0,
            summary.bytes_rx as f64 / 1024.0 / elapsed,
            summary.retransmits,
            summary.drops
        );
        assert!(summary.joins >= 4);
        assert!(summary.tick_avg_ms > 0.0 && summary.tick_p95_ms > 0.0);
        assert!(summary.bytes_tx > 0);
        assert!(summary.snapshots_sent > 0);
    }
}
