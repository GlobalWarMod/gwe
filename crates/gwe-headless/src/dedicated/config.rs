use std::path::{Path, PathBuf};

use gwe_assets::ltx::LtxDocument;

use gwe_net_session::net_app::{self, discovery, reconnect, replication};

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
/// Default per-client outbound snapshot budget in KiB/s (wave 23B; mirrors
/// `ReplicationConfig::DEFAULT_SEND_BUDGET_KBPS`).
pub const DEFAULT_SEND_BUDGET_KBPS: f32 = replication::DEFAULT_SEND_BUDGET_KBPS;
/// Default near-tier fraction of the interest radius (wave 23B).
pub const DEFAULT_NEAR_FRACTION: f32 = replication::DEFAULT_NEAR_FRACTION;
/// Default far moving/changed cadence divisor (wave 23B; every 2nd snapshot).
pub const DEFAULT_FAR_RATE_DIVISOR: u32 = replication::DEFAULT_FAR_RATE_DIVISOR;
/// Default far idle/static cadence divisor (wave 23B; every 4th snapshot).
pub const DEFAULT_IDLE_RATE_DIVISOR: u32 = replication::DEFAULT_IDLE_RATE_DIVISOR;
/// Default reconnect grace window in seconds (`[server] reconnect_grace_s`, wave 23C).
pub const DEFAULT_RECONNECT_GRACE_S: u32 = reconnect::DEFAULT_RECONNECT_GRACE_S;
/// Maximum accepted reconnect grace window in seconds (wave 23C).
pub const MAX_RECONNECT_GRACE_S: u32 = reconnect::MAX_RECONNECT_GRACE_S;
/// Default periodic checkpoint interval in seconds (`[server] save_interval_s`, plan 100A).
/// `0` disables periodic checkpoints; an initial rollback of at most 60 s is the target.
pub const DEFAULT_SAVE_INTERVAL_S: u32 = 60;
/// Maximum accepted periodic checkpoint interval in seconds.
pub const MAX_SAVE_INTERVAL_S: u32 = 3_600;
/// Default LAN beacon switch (`[server] lan_beacon`): off unless the server opts in (wave 23C).
pub const DEFAULT_LAN_BEACON: bool = false;
/// Default LAN beacon/discovery UDP port (`[server] lan_port`, wave 23C).
pub const DEFAULT_LAN_PORT: u16 = discovery::DEFAULT_LAN_PORT;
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
    /// Per-client outbound snapshot budget in KiB/s (`0` = unlimited; wave 23B).
    pub send_budget_kbps: f32,
    /// Fraction of the interest radius that counts as the near tier (`0..=1`).
    pub near_fraction: f32,
    /// Far moving/changed entity cadence divisor (`1..=8`).
    pub far_rate_divisor: u32,
    /// Far idle/static entity cadence divisor (`1..=8`).
    pub idle_rate_divisor: u32,
    /// Reconnect grace window in seconds (`0` = no session holding; wave 23C).
    pub reconnect_grace_s: u32,
    /// Periodic checkpoint interval in seconds (`0` = off, default 60; plan 100A). A
    /// checkpoint writes the `--save` slot while the server runs; without `--save` it is off.
    pub save_interval_s: u32,
    /// LAN discovery beacon enabled (`[server] lan_beacon`, default off; wave 23C).
    pub lan_beacon: bool,
    /// LAN discovery beacon UDP port (`[server] lan_port`, wave 23C).
    pub lan_port: u16,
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
            send_budget_kbps: DEFAULT_SEND_BUDGET_KBPS,
            near_fraction: DEFAULT_NEAR_FRACTION,
            far_rate_divisor: DEFAULT_FAR_RATE_DIVISOR,
            idle_rate_divisor: DEFAULT_IDLE_RATE_DIVISOR,
            reconnect_grace_s: DEFAULT_RECONNECT_GRACE_S,
            save_interval_s: DEFAULT_SAVE_INTERVAL_S,
            lan_beacon: DEFAULT_LAN_BEACON,
            lan_port: DEFAULT_LAN_PORT,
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
    /// `--send-budget-kbps <kbps>`: per-client outbound budget override (`0` = unlimited).
    pub send_budget_kbps: Option<f32>,
    /// `--reconnect-grace-s <N>`: reconnect grace window override (`0` = disabled).
    pub reconnect_grace_s: Option<u32>,
    /// `--lan-beacon` / `--no-lan-beacon`: LAN beacon switch override.
    pub lan_beacon: Option<bool>,
    /// `--lan-port <N>`: LAN beacon/discovery port override.
    pub lan_port: Option<u16>,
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
    pub travel_route: Vec<String>,
    pub travel_wait_peers: usize,
        pub travel_squad: Vec<usize>,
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
        travel_route: Vec::new(),
        travel_wait_peers: 1,
        travel_squad: Vec::new(),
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

fn parse_send_budget_kbps(value: &str) -> Result<f32, String> {
    let kbps: f32 = value
        .parse()
        .map_err(|_| format!("[server] send_budget_kbps: '{value}' is not a number"))?;
    if !kbps.is_finite() || kbps < 0.0 || kbps > 100_000.0 {
        return Err(format!(
            "[server] send_budget_kbps: {value} out of range 0..=100000 KiB/s (0 = unlimited)"
        ));
    }
    Ok(kbps)
}

fn parse_near_fraction(value: &str) -> Result<f32, String> {
    let fraction: f32 = value
        .parse()
        .map_err(|_| format!("[server] near_fraction: '{value}' is not a number"))?;
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(format!(
            "[server] near_fraction: {value} out of range 0..=1"
        ));
    }
    Ok(fraction)
}

fn parse_rate_divisor(key: &str, value: &str) -> Result<u32, String> {
    let divisor: u32 = value
        .parse()
        .map_err(|_| format!("[server] {key}: '{value}' is not a number"))?;
    if !(1..=8).contains(&divisor) {
        return Err(format!("[server] {key}: {divisor} out of range 1..=8"));
    }
    Ok(divisor)
}

fn parse_reconnect_grace_s(value: &str) -> Result<u32, String> {
    let seconds: u32 = value
        .parse()
        .map_err(|_| format!("[server] reconnect_grace_s: '{value}' is not a number"))?;
    if seconds > MAX_RECONNECT_GRACE_S {
        return Err(format!(
            "[server] reconnect_grace_s: {seconds} out of range 0..={MAX_RECONNECT_GRACE_S}"
        ));
    }
    Ok(seconds)
}

fn parse_save_interval_s(value: &str) -> Result<u32, String> {
    let seconds: u32 = value
        .parse()
        .map_err(|_| format!("[server] save_interval_s: '{value}' is not a number"))?;
    if seconds > MAX_SAVE_INTERVAL_S {
        return Err(format!(
            "[server] save_interval_s: {seconds} out of range 0..={MAX_SAVE_INTERVAL_S}"
        ));
    }
    Ok(seconds)
}

fn parse_lan_beacon(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "[server] lan_beacon: '{value}' is not a boolean (true/false/1/0/yes/no/on/off)"
        )),
    }
}

fn parse_lan_port(value: &str) -> Result<u16, String> {
    let port: u16 = value
        .parse()
        .map_err(|_| format!("[server] lan_port: '{value}' is not a valid port (1..65535)"))?;
    if port == 0 {
        return Err("[server] lan_port: port must be in 1..=65535".to_owned());
    }
    Ok(port)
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
            "send_budget_kbps" => {
                settings.send_budget_kbps = parse_send_budget_kbps(value)?
            }
            "near_fraction" => settings.near_fraction = parse_near_fraction(value)?,
            "far_rate_divisor" => {
                settings.far_rate_divisor = parse_rate_divisor("far_rate_divisor", value)?
            }
            "idle_rate_divisor" => {
                settings.idle_rate_divisor = parse_rate_divisor("idle_rate_divisor", value)?
            }
            "reconnect_grace_s" => {
                settings.reconnect_grace_s = parse_reconnect_grace_s(value)?
            }
            "save_interval_s" => {
                settings.save_interval_s = parse_save_interval_s(value)?
            }
            "lan_beacon" => settings.lan_beacon = parse_lan_beacon(value)?,
            "lan_port" => settings.lan_port = parse_lan_port(value)?,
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
    if let Some(kbps) = cli.send_budget_kbps {
        if !kbps.is_finite() || kbps < 0.0 || kbps > 100_000.0 {
            return Err(format!(
                "--send-budget-kbps: {kbps} out of range 0..=100000 KiB/s (0 = unlimited)"
            ));
        }
        settings.send_budget_kbps = kbps;
    }
    if let Some(seconds) = cli.reconnect_grace_s {
        if seconds > MAX_RECONNECT_GRACE_S {
            return Err(format!(
                "--reconnect-grace-s: {seconds} out of range 0..={MAX_RECONNECT_GRACE_S}"
            ));
        }
        settings.reconnect_grace_s = seconds;
    }
    if let Some(lan_beacon) = cli.lan_beacon {
        settings.lan_beacon = lan_beacon;
    }
    if let Some(lan_port) = cli.lan_port {
        if lan_port == 0 {
            return Err("--lan-port: port must be in 1..=65535".to_owned());
        }
        settings.lan_port = lan_port;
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
    if settings.reconnect_grace_s > MAX_RECONNECT_GRACE_S {
        return Err(format!(
            "reconnect_grace_s: {} out of range 0..={MAX_RECONNECT_GRACE_S}",
            settings.reconnect_grace_s
        ));
    }
    if settings.lan_port == 0 {
        return Err("lan_port: port must be in 1..=65535".to_owned());
    }
    Ok(LoadedSettings {
        settings,
        config_path,
        warnings,
    })
}

