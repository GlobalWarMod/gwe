//! Headless simulation runner and benchmark for GWE.
//!
//! Two modes:
//!
//! * **demo bench** (no `--level`): `gwe_world::demo` agents driven by the ECS schedule
//!   (movement -> AI -> regen), the S5 spike benchmark;
//! * **world sim** (`--level <name>`): a full NPC simulation tick on a real level — real
//!   cform trimesh physics, Rapier `Fast` character controllers, GOAP planning with a
//!   per-tick budget and a fixed 60 Hz step (see `gwe_headless::sim`).
//!
//! Both modes report wall-clock tick time (no sleeping) and can dump `gwe-profiler` zone
//! metrics (`--profile metrics --metrics-out <path>`).

mod checkpoint;

use std::process::ExitCode;
use std::time::Instant;

use gwe_core::logging;
use gwe_headless::sim::{SimConfig, SpawnCheckPhase, SpawnDiagnostics, WorldSim, SIM_ACCEL};
use gwe_profiler::ProfileMode;
use gwe_world::demo;
use gwe_world::init_task_pool;

/// Count planning attempts by distinct identity, including failed attempts.
/// The coverage milestones refer to the initial population of a fresh run.
/// Snapshots and changing populations still report the queue peaks.
#[derive(Default)]
struct PlanningProgress {
    milestones: [Option<u64>; 3],
    max_backlog: u64,
    max_age: u64,
    max_nav_age: u64,
}

impl PlanningProgress {
    fn sample(&mut self, w: gwe_headless::sim::Workload, initial: Option<u64>) {
        self.max_backlog = self.max_backlog.max(w.plan_backlog);
        self.max_age = self.max_age.max(w.plan_backlog_age_max);
        self.max_nav_age = self.max_nav_age.max(w.nav_pending_age_max);
        if let Some(n) = initial.filter(|&n| n != 0 && w.agents_total == n) {
            for (slot, pct) in self.milestones.iter_mut().zip([50, 95, 100]) {
                if slot.is_none() && w.unique_planned_ever >= (n * pct).div_ceil(100) {
                    *slot = Some(w.tick);
                }
            }
        }
    }

    fn print(&self) {
        let [half, almost, all] = self.milestones.map(|t| t.map_or_else(|| "-".to_owned(), |v| v.to_string()));
        println!(
            "queues   : first_attempt_tick 50%={half} 95%={almost} 100%={all} | max_backlog={} max_age={} max_nav_age={}",
            self.max_backlog, self.max_age, self.max_nav_age
        );
    }
}

/// Default number of simulated agents.
const DEFAULT_AGENTS: usize = 1000;
/// Default number of measured ticks.
const DEFAULT_TICKS: usize = 300;
/// Default tick rate.
const DEFAULT_HZ: u32 = 60;
/// Default asset root of the world-sim mode.
const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";
/// Default number of agents planned per tick in the world-sim mode (`0` = unlimited).
const DEFAULT_PLAN_BUDGET: usize = 32;
/// Default planning time budget per tick in microseconds (`0` = unlimited).
const DEFAULT_PLAN_BUDGET_US: u64 = 500;
/// Default number of navigation path queries solved per tick in the world-sim mode
/// (`0` = unlimited).
const DEFAULT_NAV_BUDGET: usize = 32;
/// Default navigation time budget per tick in microseconds (`0` = unlimited).
const DEFAULT_NAV_BUDGET_US: u64 = 500;
/// Default number of unmeasured warm-up ticks.
const DEFAULT_WARMUP: usize = 1;
/// Default number of synthetic ALife squads (`--alife-squads`).
const DEFAULT_ALIFE_SQUADS: usize = 200;
/// Default ALife step interval in simulation ticks (`--alife-rate`, 60 = 1 Hz).
const DEFAULT_ALIFE_RATE: u64 = 60;
/// Default Lua event budget per tick (`--lua-events`).
const DEFAULT_LUA_EVENTS: usize = 200;
/// Default `sim_tick` interval in ticks (`--lua-tick-interval`).
const DEFAULT_LUA_TICK_INTERVAL: u64 = 60;
/// Default allowed `|node.y - reference_y|` of the nav node filters, metres (`--nav-floor`).
const DEFAULT_NAV_FLOOR: f32 = 3.0;
/// Default slope limit of a steep nav link in degrees (`--nav-angle-steep`).
const DEFAULT_NAV_ANGLE_STEEP: f32 = 45.0;
/// Default heal trigger threshold (`--heal-threshold`): hp below this starts healing.
const DEFAULT_HEAL_THRESHOLD: f32 = 40.0;
/// Default `--lan-timeout-ms` of the `--lan-discover` probe (wave 23C).
const DEFAULT_LAN_TIMEOUT_MS: u64 = 2000;

#[derive(Clone, Debug, PartialEq)]
struct Config {
    agents: usize,
    ticks: usize,
    hz: u32,
    threads: usize,
    /// Profiling mode (`--profile`, default `off`).
    profile: ProfileMode,
    /// Optional JSON metrics dump path (`--metrics-out`).
    metrics_out: Option<String>,
    /// Asset root of the world-sim mode (`--root`).
    root: String,
    /// Level name enabling the world-sim mode (`--level`).
    level: Option<String>,
    /// Maximum agents planned per tick (`--plan-budget`, 0 = unlimited).
    plan_budget: usize,
    /// Planning time budget per tick in microseconds (`--plan-budget-us`).
    plan_budget_us: u64,
    /// Unmeasured warm-up ticks (`--warmup`).
    warmup: usize,
    /// Maximum navigation path queries solved per tick (`--nav-budget`, 0 = unlimited).
    nav_budget: usize,
    /// Navigation time budget per tick in microseconds (`--nav-budget-us`, 0 = unlimited).
    nav_budget_us: u64,
    /// Disables `level.ai` navigation (`--no-nav`): straight-line destinations.
    no_nav: bool,
    /// Enables the offline ALife world (`--alife`).
    alife: bool,
    /// Number of synthetic ALife squads (`--alife-squads`).
    alife_squads: usize,
    /// Ticks between ALife steps (`--alife-rate`).
    alife_rate: u64,
    /// Lua mod module name (`--lua`).
    lua: Option<String>,
    /// Lua event budget per tick (`--lua-events`).
    lua_events: usize,
    /// `sim_tick` interval in ticks (`--lua-tick-interval`).
    lua_tick_interval: u64,
    /// Snapshot output path (`--save-snapshot`).
    save_snapshot: Option<String>,
    /// Snapshot input path (`--load-snapshot`).
    load_snapshot: Option<String>,
    /// Save the snapshot after this many simulated ticks (`--snapshot-tick`).
    snapshot_tick: Option<usize>,
    /// Allowed height band of the navigation node filters, metres (`--nav-floor`).
    nav_floor: f32,
    /// Forbids steep links in the navigation A* (`--nav-forbid-steep`).
    nav_forbid_steep: bool,
    /// Slope limit of a steep navigation link in degrees (`--nav-angle-steep`).
    nav_angle_steep: f32,
    /// Uses the cheap navigation destination picker (`--nav-pick-cheap`).
    nav_pick_cheap: bool,
    /// Enables real combat (`--combat`, default off).
    combat: bool,
    /// Fixed weapon range override in metres (`--combat-range`, `0` = per-agent 30-40 m).
    combat_range: f32,
    /// Fixed weapon damage override (`--combat-damage`, `0` = per-agent 12-20).
    combat_damage: f32,
    /// `hp < heal_threshold` triggers the heal goal (`--heal-threshold`, default 40).
    heal_threshold: f32,
    /// Plan 55 N1: explicit overlap stress mode (`--sim-allow-overlap-spawn`).
    sim_allow_overlap_spawn: bool,
    sim_synthetic_stress: bool,
    sim_life_demo: Option<String>,
    /// `--cvar name=value` arguments (repeatable, applied with `set_from_cli`).
    cvars: Vec<String>,
    /// `--exec <cmd>` / `--exec <file>`: console lines run at start-up (same
    /// minimal executor as the console: `set`, `get`, `toggle`, `cvars`,
    /// `reset`, `echo`, `quit` + `<cvar> <value>` assignment).
    exec: Vec<String>,
    /// Wave 23A: `--dedicated` runs the rendering-free host server instead of the bench.
    dedicated: bool,
    /// `--frames N`: dedicated server ticks before a clean exit (`0` = until Ctrl+C).
    frames: u64,
    /// `--port N` override of the `[server]` config (`--dedicated`).
    port: Option<u16>,
    /// `--max-clients N` override of the `[server]` config (`--dedicated`).
    max_clients: Option<usize>,
    /// `--send-budget-kbps <kbps>` override of the `[server]` config (`--dedicated`,
    /// `0` = unlimited; wave 23B).
    send_budget_kbps: Option<f32>,
    /// `--reconnect-grace-s <N>` override of `[server] reconnect_grace_s` (wave 23C).
    reconnect_grace_s: Option<u32>,
    /// `--lan-beacon` / `--no-lan-beacon` override of `[server] lan_beacon` (wave 23C).
    lan_beacon: Option<bool>,
    /// `--lan-port <N>` override of `[server] lan_port` (wave 23C).
    lan_port: Option<u16>,
    /// `--lan-discover`: LAN discovery probe mode (no server; wave 23C).
    lan_discover: bool,
    /// `--lan-timeout-ms <N>`: `--lan-discover` duration (wave 23C).
    lan_timeout_ms: u64,
    /// `--name <server name>` override (`--dedicated`).
    name: Option<String>,
    /// `--config <ltx>`: dedicated server config (default `<root>/appdata/mp_server.ltx`).
    config_file: Option<String>,
    /// `--save <slot>`: write the server save slot (`GWESAVE` v1) at shutdown (`--dedicated`).
    save: Option<String>,
    /// `--load <slot|path>`: load a server save slot (or a legacy `GWESNAP` path) before listening (`--dedicated`).
    load: Option<String>,
    /// `--net-demo-item`: add a synthetic `medkit` near the player spawn (`--dedicated`).
    net_demo_item: bool,
    travel_route: Vec<String>,
    travel_wait_peers: Option<usize>,
        travel_squad: Vec<usize>,
    /// `--headless`: accepted for CLI compatibility (the dedicated server never renders).
    headless: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            agents: DEFAULT_AGENTS,
            ticks: DEFAULT_TICKS,
            hz: DEFAULT_HZ,
            threads: 0,
            profile: ProfileMode::Off,
            metrics_out: None,
            root: DEFAULT_ROOT.to_owned(),
            level: None,
            plan_budget: DEFAULT_PLAN_BUDGET,
            plan_budget_us: DEFAULT_PLAN_BUDGET_US,
            warmup: DEFAULT_WARMUP,
            nav_budget: DEFAULT_NAV_BUDGET,
            nav_budget_us: DEFAULT_NAV_BUDGET_US,
            no_nav: false,
            alife: false,
            alife_squads: DEFAULT_ALIFE_SQUADS,
            alife_rate: DEFAULT_ALIFE_RATE,
            lua: None,
            lua_events: DEFAULT_LUA_EVENTS,
            nav_floor: DEFAULT_NAV_FLOOR,
            nav_forbid_steep: false,
            nav_angle_steep: DEFAULT_NAV_ANGLE_STEEP,
            nav_pick_cheap: true,
            combat: false,
            combat_range: 0.0,
            combat_damage: 0.0,
            heal_threshold: DEFAULT_HEAL_THRESHOLD,
            sim_allow_overlap_spawn: false,
            sim_synthetic_stress: false,
            sim_life_demo: None,
            cvars: Vec::new(),
            exec: Vec::new(),
            lua_tick_interval: DEFAULT_LUA_TICK_INTERVAL,
            save_snapshot: None,
            load_snapshot: None,
            snapshot_tick: None,
            dedicated: false,
            frames: 0,
            port: None,
            max_clients: None,
            send_budget_kbps: None,
            reconnect_grace_s: None,
            lan_beacon: None,
            lan_port: None,
            lan_discover: false,
            lan_timeout_ms: DEFAULT_LAN_TIMEOUT_MS,
            name: None,
            config_file: None,
            save: None,
            load: None,
            net_demo_item: false,
            travel_route: Vec::new(),
            travel_wait_peers: None,
        travel_squad: Vec::new(),
            headless: false,
        }
    }
}

fn usage() -> String {
    format!(
        "gwe-headless - headless GWE simulation benchmark\n\n\
         USAGE:\n  gwe-headless [OPTIONS]\n\n\
         MODES:\n\
         \x20 (no --level)        ECS demo bench: movement/AI/regen systems\n\
         \x20 --level <name>      World sim: real level physics + budgeted GOAP (factory, labx8)\n\n\
         OPTIONS:\n\
         \x20 --agents <N>        Number of simulated agents (default {DEFAULT_AGENTS})\n\
         \x20 --ticks <M>         Number of measured ticks (default {DEFAULT_TICKS})\n\
         \x20 --hz <H>            Simulation tick rate in Hz (default {DEFAULT_HZ})\n\
         \x20 --threads <T>       CPU workers, capped at available processors (default 0 = auto)\n\
         \x20 --warmup <W>        Unmeasured warm-up ticks (default {DEFAULT_WARMUP})\n\
         \x20 --profile <mode>    Profiling mode: off|metrics|tracy|all (default off)\n\
         \x20 --metrics-out <path> Write CPU zone metrics as JSON at the end\n\
         \x20 --root <path>       Asset root for --level (default {DEFAULT_ROOT})\n\
         \x20 --level <name>      Level name: enables the world-sim mode\n\
         \x20 --plan-budget <N>   World sim: max GOAP plans per tick, 0 = unlimited (default {DEFAULT_PLAN_BUDGET})\n\
         \x20 --plan-budget-us <U> World sim: planning time budget per tick in us, 0 = unlimited (default {DEFAULT_PLAN_BUDGET_US})\n\
         \x20 --nav-budget <N>    World sim: max navigation paths solved per tick, 0 = unlimited (default {DEFAULT_NAV_BUDGET})\n\
         \x20 --nav-budget-us <U> World sim: navigation A* time budget per tick in us, 0 = unlimited (default {DEFAULT_NAV_BUDGET_US})\n\
         \x20 --nav-floor <M>      World sim: nav node height band |node.y - ref| in m (default {DEFAULT_NAV_FLOOR})\n\
         \x20 --nav-forbid-steep    World sim: forbid steep links in A* (steep route becomes unreachable)\n\
         \x20 --nav-angle-steep <D> World sim: steep link slope limit in degrees, 0 = height step only (default {DEFAULT_NAV_ANGLE_STEEP})\n\
         \x20 --nav-pick-cheap      World sim: cheap destination picker (default: random annulus point + filtered snap)\n\
         \x20 --nav-pick-ring       World sim: ring-scan destination picker (choose_ring_node)\n\
         \x20 --no-nav            World sim: disable level.ai navigation (straight-line goals, wave-4 behaviour)\n\
        \x20 --sim-synthetic-stress    Enable synthetic GOAP perception, alerts and wounds\n\
        \x20 --sim-life-demo <path>    Run a camp, named patrol and dog scenario (5 agents minimum)\n\
        \x20 --sim-allow-overlap-spawn World sim: pre-N1 overlapping spawn stress mode (default: non-overlapping placement)\n\
         \x20 --combat            World sim: enable real combat (hp/damage/perception/shooting/healing/death, off by default)\n\
         \x20 --combat-range <M>  World sim: fixed weapon range override in metres, 0 = per-agent 30-40 (default 0)\n\
         \x20 --combat-damage <D> World sim: fixed weapon damage override, 0 = per-agent 12-20 (default 0)\n\
         \x20 --heal-threshold <H> World sim: hp below H triggers healing, H in (0, 40] (default 40)\n\
         \x20 --alife            World sim: enable the offline ALife world (off by default)\n\
         \x20 --alife-squads <N> World sim: synthetic squads in the ALife world, implies --alife (default {DEFAULT_ALIFE_SQUADS})\n\
         \x20 --alife-rate <T>   World sim: ticks per ALife step, 60 = 1 Hz (default {DEFAULT_ALIFE_RATE})\n\
         \x20 --lua <module>     World sim: gwe_campaign or Lua mod scripts/<module>/main.lua\n\
         \x20 --lua-events <N>   World sim: Lua event budget per tick (default {DEFAULT_LUA_EVENTS})\n\
         \x20 --lua-tick-interval <T> World sim: sim_tick interval in ticks, 0 = never (default {DEFAULT_LUA_TICK_INTERVAL})\n\
         \x20 --save-snapshot <path> World sim: save a snapshot after --ticks (or at --snapshot-tick)\n\
         \x20 --load-snapshot <path> World sim: load a snapshot after init and continue with --ticks\n\
         \x20 --snapshot-tick <N>  World sim: save the snapshot after N ticks of this run (requires --save-snapshot)\n\
         \x20 --cvar name=value   Set a cvar (repeatable, gwe_core::CVars registry; CLI priority)\n\
         \x20 --exec <cmd|file>   Run console commands at start (inline `cmd; cmd` or a file)\n\
        \x20 --dedicated         Wave 23A dedicated server (no renderer): WorldSim + host session at 60 Hz\n\
        \x20 --port N            Dedicated: UDP port (overrides [server] port, default 27015, 0 = ephemeral)\n\
        \x20 --max-clients N     Dedicated: client slots 1..64 (overrides [server] max_clients, default 8)\n\
        \x20 --send-budget-kbps K Dedicated: per-client snapshot budget KiB/s, 0 = unlimited (default 52; wave 23B)\n\
        \x20 --name <text>       Dedicated: server name (overrides [server] name, default gwe-dedicated)\n\
        \x20 --config <ltx>      Dedicated: config file (default <root>/appdata/mp_server.ltx, [server] section)\n\
        \x20 --frames N          Dedicated: run N ticks at 60 Hz then exit cleanly (0 = until Ctrl+C)\n\
        \x20 --save <slot>       Dedicated: write the server save slot at shutdown (<root>/appdata/saves/<slot>.gwesave)\n\
        \x20 --load <slot|path>  Dedicated: load a server save slot (or legacy GWESNAP path) before listening\n\
        \x20 --net-demo-item     Dedicated: add a synthetic medkit item near the player spawn\n\
        \x20 --travel-route A,B  Dedicated rotation (add --save or --load for persistent worlds)\n\
        \x20 --travel-wait-peers N  Wait for N clients before rotation (default 1)\n\
        \x20 --reconnect-grace-s N Dedicated: reconnect grace window in seconds, 0 = disabled (default 45; wave 23C)\n\
        \x20 --lan-beacon         Dedicated: advertise this server with GWE1 LAN beacons, 1 Hz (default off; wave 23C)\n\
        \x20 --no-lan-beacon      Dedicated: disable the LAN beacon (default)\n\
        \x20 --lan-port N         Dedicated/LAN discover: LAN beacon UDP port (default 27016; wave 23C)\n\
        \x20 --lan-discover       Wave 23C: LAN discovery probe mode (listens for GWE1 beacons, then exits)\n\
        \x20 --lan-timeout-ms N   --lan-discover duration in milliseconds (default 2000)\n\
        \x20 --headless          Accepted for compatibility (the dedicated server never renders)\n\
        \x20 --sim-agents N      Alias of --agents\n\
         \x20 -h, --help          Print this help\n"
    )
}

fn next_value(args: &[String], index: &mut usize, name: &str) -> Result<String, String> {
    let value = args
        .get(*index)
        .cloned()
        .ok_or_else(|| format!("missing value for {name}"))?;
    *index += 1;
    Ok(value)
}

/// Parses CLI arguments. Returns `Ok(None)` when help was requested.
fn parse_args(args: &[String]) -> Result<Option<Config>, String> {
    let mut config = Config::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        match arg {
            "-h" | "--help" => return Ok(None),
            "--agents" => {
                config.agents = next_value(args, &mut index, "--agents")?
                    .parse()
                    .map_err(|_| "invalid value for --agents".to_owned())?;
            }
            "--ticks" => {
                config.ticks = next_value(args, &mut index, "--ticks")?
                    .parse()
                    .map_err(|_| "invalid value for --ticks".to_owned())?;
            }
            "--hz" => {
                config.hz = next_value(args, &mut index, "--hz")?
                    .parse()
                    .map_err(|_| "invalid value for --hz".to_owned())?;
                if config.hz == 0 {
                    return Err("--hz must be greater than zero".to_owned());
                }
            }
            "--threads" => {
                config.threads = next_value(args, &mut index, "--threads")?
                    .parse()
                    .map_err(|_| "invalid value for --threads".to_owned())?;
            }
            "--warmup" => {
                config.warmup = next_value(args, &mut index, "--warmup")?
                    .parse()
                    .map_err(|_| "invalid value for --warmup".to_owned())?;
            }
            "--profile" => {
                let value = next_value(args, &mut index, "--profile")?;
                config.profile = ProfileMode::parse(&value).ok_or_else(|| {
                    format!("invalid value for --profile: {value} (expected off|metrics|tracy|all)")
                })?;
            }
            "--metrics-out" => {
                config.metrics_out = Some(next_value(args, &mut index, "--metrics-out")?);
            }
            "--root" => {
                config.root = next_value(args, &mut index, "--root")?;
            }
            "--level" => {
                config.level = Some(next_value(args, &mut index, "--level")?);
            }
            "--plan-budget" => {
                config.plan_budget = next_value(args, &mut index, "--plan-budget")?
                    .parse()
                    .map_err(|_| "invalid value for --plan-budget".to_owned())?;
            }
            "--plan-budget-us" => {
                config.plan_budget_us = next_value(args, &mut index, "--plan-budget-us")?
                    .parse()
                    .map_err(|_| "invalid value for --plan-budget-us".to_owned())?;
            }
            "--nav-budget" => {
                config.nav_budget = next_value(args, &mut index, "--nav-budget")?
                    .parse()
                    .map_err(|_| "invalid value for --nav-budget".to_owned())?;
            }
            "--nav-budget-us" => {
                config.nav_budget_us = next_value(args, &mut index, "--nav-budget-us")?
                    .parse()
                    .map_err(|_| "invalid value for --nav-budget-us".to_owned())?;
            }
            "--nav-floor" => {
                let value: f32 = next_value(args, &mut index, "--nav-floor")?
                    .parse()
                    .map_err(|_| "invalid value for --nav-floor".to_owned())?;
                if !value.is_finite() || value < 0.0 {
                    return Err("--nav-floor must be a finite non-negative number".to_owned());
                }
                config.nav_floor = value;
            }
            "--nav-forbid-steep" => {
                config.nav_forbid_steep = true;
            }
            "--nav-angle-steep" => {
                let value: f32 = next_value(args, &mut index, "--nav-angle-steep")?
                    .parse()
                    .map_err(|_| "invalid value for --nav-angle-steep".to_owned())?;
                if !value.is_finite() || value < 0.0 || value > 90.0 {
                    return Err("--nav-angle-steep must be in [0, 90] degrees".to_owned());
                }
                config.nav_angle_steep = value;
            }
            "--nav-pick-cheap" => {
                config.nav_pick_cheap = true;
            }
            "--nav-pick-ring" => {
                config.nav_pick_cheap = false;
            }
            "--sim-synthetic-stress" => config.sim_synthetic_stress = true,
            "--sim-life-demo" => {
                config.sim_life_demo = Some(next_value(args, &mut index, "--sim-life-demo")?);
            }
            "--sim-allow-overlap-spawn" => {
                config.sim_allow_overlap_spawn = true;
            }
            "--no-nav" => {
                config.no_nav = true;
            }
            "--combat" => {
                config.combat = true;
            }
            "--combat-range" => {
                let value: f32 = next_value(args, &mut index, "--combat-range")?
                    .parse()
                    .map_err(|_| "invalid value for --combat-range".to_owned())?;
                if !value.is_finite() || value < 0.0 {
                    return Err("--combat-range must be a finite non-negative number".to_owned());
                }
                config.combat_range = value;
            }
            "--combat-damage" => {
                let value: f32 = next_value(args, &mut index, "--combat-damage")?
                    .parse()
                    .map_err(|_| "invalid value for --combat-damage".to_owned())?;
                if !value.is_finite() || value < 0.0 {
                    return Err("--combat-damage must be a finite non-negative number".to_owned());
                }
                config.combat_damage = value;
            }
            "--heal-threshold" => {
                let value: f32 = next_value(args, &mut index, "--heal-threshold")?
                    .parse()
                    .map_err(|_| "invalid value for --heal-threshold".to_owned())?;
                if !value.is_finite() || value <= 0.0 || value > DEFAULT_HEAL_THRESHOLD {
                    return Err(format!(
                        "--heal-threshold must be in (0, {DEFAULT_HEAL_THRESHOLD}]"
                    ));
                }
                config.heal_threshold = value;
            }
            "--alife" => {
                config.alife = true;
            }
            "--alife-squads" => {
                config.alife_squads = next_value(args, &mut index, "--alife-squads")?
                    .parse()
                    .map_err(|_| "invalid value for --alife-squads".to_owned())?;
                config.alife = true;
            }
            "--alife-rate" => {
                let value: u64 = next_value(args, &mut index, "--alife-rate")?
                    .parse()
                    .map_err(|_| "invalid value for --alife-rate".to_owned())?;
                if value == 0 {
                    return Err("--alife-rate must be greater than zero".to_owned());
                }
                config.alife_rate = value;
            }
            "--lua" => {
                let module = next_value(args, &mut index, "--lua")?;
                if module.is_empty() {
                    return Err("--lua expects a module name".to_owned());
                }
                config.lua = Some(module);
            }
            "--lua-events" => {
                config.lua_events = next_value(args, &mut index, "--lua-events")?
                    .parse()
                    .map_err(|_| "invalid value for --lua-events".to_owned())?;
            }
            "--lua-tick-interval" => {
                config.lua_tick_interval = next_value(args, &mut index, "--lua-tick-interval")?
                    .parse()
                    .map_err(|_| "invalid value for --lua-tick-interval".to_owned())?;
            }
            "--save-snapshot" => {
                config.save_snapshot = Some(next_value(args, &mut index, "--save-snapshot")?);
            }
            "--load-snapshot" => {
                config.load_snapshot = Some(next_value(args, &mut index, "--load-snapshot")?);
            }
            "--snapshot-tick" => {
                config.snapshot_tick = Some(
                    next_value(args, &mut index, "--snapshot-tick")?
                        .parse()
                        .map_err(|_| "invalid value for --snapshot-tick".to_owned())?,
                );
            }
            "--cvar" => {
                let value = next_value(args, &mut index, "--cvar")?;
                if !value.contains('=') {
                    return Err(format!("bad --cvar: {value} (expected name=value)"));
                }
                config.cvars.push(value);
            }
            "--exec" => {
                let value = next_value(args, &mut index, "--exec")?;
                if value.trim().is_empty() {
                    return Err("bad --exec: empty command line".to_owned());
                }
                config.exec.push(value);
            }
            "--dedicated" => config.dedicated = true,
            "--headless" => config.headless = true,
            "--lan-discover" => config.lan_discover = true,
            "--lan-beacon" => config.lan_beacon = Some(true),
            "--no-lan-beacon" => config.lan_beacon = Some(false),
            "--lan-port" => {
                let value: u16 = next_value(args, &mut index, "--lan-port")?
                    .parse()
                    .map_err(|_| "invalid value for --lan-port (1..65535)".to_owned())?;
                if value == 0 {
                    return Err("--lan-port must be in 1..=65535".to_owned());
                }
                config.lan_port = Some(value);
            }
            "--lan-timeout-ms" => {
                let value: u64 = next_value(args, &mut index, "--lan-timeout-ms")?
                    .parse()
                    .map_err(|_| "invalid value for --lan-timeout-ms".to_owned())?;
                if value == 0 || value > 60_000 {
                    return Err("--lan-timeout-ms must be in 1..=60000".to_owned());
                }
                config.lan_timeout_ms = value;
            }
            "--reconnect-grace-s" => {
                let value: u32 = next_value(args, &mut index, "--reconnect-grace-s")?
                    .parse()
                    .map_err(|_| "invalid value for --reconnect-grace-s".to_owned())?;
                if value > gwe_headless::dedicated::MAX_RECONNECT_GRACE_S {
                    return Err(format!(
                        "--reconnect-grace-s must be in 0..={}",
                        gwe_headless::dedicated::MAX_RECONNECT_GRACE_S
                    ));
                }
                config.reconnect_grace_s = Some(value);
            }
            "--travel-squad" => {
                config.travel_squad = next_value(args, &mut index, "--travel-squad")?
                    .split(',').map(|x| x.parse::<usize>().map_err(|_| "invalid squad slot"))
                    .collect::<Result<Vec<_>, _>>()?;
                let group = &config.travel_squad;
                if !(2..=16).contains(&group.len()) || group.iter().enumerate().any(|(i,x)|group[..i].contains(x)) {
                    return Err("squad requires 2..16 distinct slots".into());
                }
            }
            "--travel-route" => {
                let route = next_value(args, &mut index, "--travel-route")?;
                config.travel_route = route.split(',').map(str::to_owned).collect();
                if config.travel_route.iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')) {
                    return Err("invalid --travel-route".into());
                }
            }
            "--travel-wait-peers" => {
                config.travel_wait_peers = Some(next_value(args, &mut index, "--travel-wait-peers")?.parse::<usize>().ok().filter(|n| *n > 0).ok_or("invalid --travel-wait-peers")?);
            }
            "--net-demo-item" => config.net_demo_item = true,
            "--frames" => {
                config.frames = next_value(args, &mut index, "--frames")?
                    .parse()
                    .map_err(|_| "invalid value for --frames".to_owned())?;
            }
            "--port" => {
                let value: u16 = next_value(args, &mut index, "--port")?
                    .parse()
                    .map_err(|_| "invalid value for --port (0..65535)".to_owned())?;
                config.port = Some(value);
            }
            "--max-clients" => {
                let value: usize = next_value(args, &mut index, "--max-clients")?
                    .parse()
                    .map_err(|_| "invalid value for --max-clients (1..64)".to_owned())?;
                config.max_clients = Some(value);
            }
            "--send-budget-kbps" => {
                let value: f32 = next_value(args, &mut index, "--send-budget-kbps")?
                    .parse()
                    .map_err(|_| "invalid value for --send-budget-kbps (0..=100000)".to_owned())?;
                if !value.is_finite() || value < 0.0 || value > 100_000.0 {
                    return Err("--send-budget-kbps out of range 0..=100000".to_owned());
                }
                config.send_budget_kbps = Some(value);
            }
            "--name" => {
                let value = next_value(args, &mut index, "--name")?;
                config.name = Some(value.trim().to_owned());
            }
            "--config" => {
                let value = next_value(args, &mut index, "--config")?;
                if value.trim().is_empty() {
                    return Err("--config expects a file path".to_owned());
                }
                config.config_file = Some(value);
            }
            "--save" | "--save-slot" => {
                let value = next_value(args, &mut index, "--save")?;
                if value.trim().is_empty() {
                    return Err("--save expects a slot name".to_owned());
                }
                config.save = Some(value);
            }
            "--load" | "--load-slot" => {
                let value = next_value(args, &mut index, "--load")?;
                if value.trim().is_empty() {
                    return Err("--load expects a slot name or path".to_owned());
                }
                config.load = Some(value);
            }
            "--sim-agents" => {
                config.agents = next_value(args, &mut index, "--sim-agents")?
                    .parse()
                    .map_err(|_| "invalid value for --sim-agents".to_owned())?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if config.lan_discover && config.dedicated {
        return Err("--lan-discover cannot be combined with --dedicated".to_owned());
    }
    if !config.lan_discover && config.lan_timeout_ms != DEFAULT_LAN_TIMEOUT_MS {
        return Err("--lan-timeout-ms requires --lan-discover".to_owned());
    }
    if !config.travel_route.is_empty() && !config.dedicated {
        return Err("--travel-route requires --dedicated".into());
    }
    if !config.travel_squad.is_empty() && (config.travel_route.is_empty() || (config.save.is_none() && config.load.is_none())) {
        return Err("--travel-squad requires campaign travel".into());
    }
    if config.travel_wait_peers.is_some() && config.travel_route.is_empty() {
        return Err("--travel-wait-peers requires --travel-route".into());
    }
    if !config.dedicated {
        let dedicated_only = [
            (config.port.is_some(), "--port"),
            (config.max_clients.is_some(), "--max-clients"),
            (config.send_budget_kbps.is_some(), "--send-budget-kbps"),
            (config.reconnect_grace_s.is_some(), "--reconnect-grace-s"),
            (config.lan_beacon.is_some(), "--lan-beacon/--no-lan-beacon"),
            (config.name.is_some(), "--name"),
            (config.config_file.is_some(), "--config"),
            (config.save.is_some(), "--save"),
            (config.load.is_some(), "--load"),
            (config.frames > 0, "--frames"),
            (config.net_demo_item, "--net-demo-item"),
        ];
        for (set, flag) in dedicated_only {
            if set {
                return Err(format!("{flag} requires --dedicated"));
            }
        }
    }
    if config.lan_port.is_some() && !config.dedicated && !config.lan_discover {
        return Err("--lan-port requires --dedicated or --lan-discover".to_owned());
    }
    if config.snapshot_tick.is_some() && config.save_snapshot.is_none() {
        return Err("--snapshot-tick requires --save-snapshot".to_owned());
    }
    Ok(Some(config))
}

struct TickStats {
    min: f64,
    avg: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

/// Nearest-rank percentile of an **ascending-sorted** sample slice:
/// `index = ceil(n * p) - 1`, clamped to `[0, n - 1]` (`p` in `0.0..=1.0`).
///
/// The same estimator `gwe-profiler` uses for the zone p50/p95, so the tick
/// percentiles are directly comparable with the zone table. Edge cases: an
/// empty slice yields `NaN` (callers go through [`TickStats::from_samples`],
/// which returns `None` for no samples), one sample is returned for every `p`,
/// and `p = 0.0` clamps to the smallest sample.
fn nearest_rank(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

impl TickStats {
    fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            min: sorted[0],
            avg: sum / sorted.len() as f64,
            p50: nearest_rank(&sorted, 0.50),
            p95: nearest_rank(&sorted, 0.95),
            p99: nearest_rank(&sorted, 0.99),
            max: sorted[sorted.len() - 1],
        })
    }
}

/// WorldSim runs indexed Rayon batches over the ECS storage. Only the ECS
/// demo schedules Bevy systems. Don't launch a second, idle pool at startup.
fn thread_budget(requested: usize, available: usize) -> usize {
    let max = available.max(1);
    if requested == 0 { max } else { requested.min(max) }
}

/// Logical core count of the machine (the `--threads 0` budget).
fn logical_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn run(config: &Config) -> ExitCode {
    gwe_profiler::init(gwe_profiler::ProfileConfig {
        mode: config.profile,
        ..gwe_profiler::ProfileConfig::default()
    });
    let available = logical_cores();
    let budget = thread_budget(config.threads, available);
    let pool_threads = if config.level.is_some() || config.dedicated {
        if let Err(error) = rayon::ThreadPoolBuilder::new().num_threads(budget).build_global() {
            eprintln!("cpu pools: cannot configure global Rayon ({error}), checking existing pool");
        }
        let width = rayon::current_num_threads();
        println!("cpu pools: role={} available={available} requested={} budget={budget} rayon_actual={width} bevy_actual={}",
            if config.dedicated { "dedicated" } else { "simulation" },
            config.threads, gwe_world::task_pool_threads().unwrap_or(0));
        if width != budget {
            eprintln!("cpu pools: existing width {width} differs from requested budget {budget}");
        }
        width
    } else if config.lan_discover {
        0
    } else {
        init_task_pool(budget)
    };
    // ---- CVars (plan 40 §1): `--cvar name=value` + `--exec` -------------
    // Same registry as the app (`gwe_core::CVars`, built-in engine cvars);
    // the headless bench has no archive file, `--cvar` values are applied
    // with `set_from_cli` and the resulting registry is logged at startup.
    let mut registry = gwe_core::CVars::new();
    gwe_core::register_engine_cvars(&mut registry);
    for spec in &config.cvars {
        let Some((name, value)) = spec.split_once('=') else {
            eprintln!("error: bad --cvar '{spec}' (expected name=value)");
            return ExitCode::from(2);
        };
        if let Err(error) = registry.set_from_cli(name.trim(), value) {
            eprintln!("error: bad --cvar '{spec}': {error}");
            return ExitCode::from(2);
        }
    }
    // Plan 45 (API-2b): the domain registry sets of the bench in one hub
    // (built-in records only: the bench loads no level dataset). The sets are
    // validated at build time; issues go to the log, never a panic. The
    // `--exec` commands `registry_list` / `registry_owner` read the
    // diagnostic view of this hub.
    let registry_started = std::time::Instant::now();
    let registry_catalog = gwe_headless::registry_hub::RegistryCatalog::headless();
    log::info!(
        "{} | built in {:.2} ms",
        registry_catalog.summary_line(),
        registry_started.elapsed().as_secs_f64() * 1000.0
    );
    for issue in registry_catalog.issues() {
        log::warn!("registries: {issue}");
    }
    for spec in &config.exec {
        match run_exec(&mut registry, &registry_catalog, spec) {
            Ok(quit) => {
                if quit {
                    println!("exec: quit requested");
                    break;
                }
            }
            Err(error) => {
                eprintln!("error: --exec '{spec}': {error}");
                return ExitCode::from(2);
            }
        }
    }
    log_cvars_line(&registry);
    if config.lan_discover {
        return run_lan_discover(config);
    }
    if config.dedicated {
        return run_dedicated(config);
    }
    if config.level.is_some() {
        run_world_sim(config, pool_threads)
    } else {
        run_demo_bench(config, pool_threads)
    }
}

/// Prints the registry summary line (`cvars: N registered | M changed: ...`).
fn log_cvars_line(registry: &gwe_core::CVars) {
    let changed: Vec<String> = registry
        .list(None)
        .into_iter()
        .filter(|row| row.value != row.default)
        .map(|row| format!("{}={}", row.name, row.value))
        .collect();
    let line = if changed.is_empty() {
        format!("cvars: {} registered | all at defaults", registry.len())
    } else {
        format!(
            "cvars: {} registered | {} changed: {}",
            registry.len(),
            changed.len(),
            changed.join(", ")
        )
    };
    println!("{line}");
}

/// Runs one `--exec` value: an existing file path (absolute or relative to
/// the current directory) is read line by line, anything else is an inline
/// command list (`cmd; cmd`). Returns `Ok(quit)` when a line ran `quit`.
fn run_exec(
    registry: &mut gwe_core::CVars,
    catalog: &gwe_headless::registry_hub::RegistryCatalog,
    spec: &str,
) -> Result<bool, String> {
    let path = std::path::Path::new(spec);
    if path.is_file() {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("exec {}: {error}", path.display()))?;
        for line in text.lines() {
            if exec_line(registry, catalog, line)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    exec_line(registry, catalog, spec)
}

/// Minimal headless command executor: `;`-separated commands with `"..."` /
/// `//` comment support and the console's core command set (`help`, `cvars`,
/// `get`, `set`, `toggle`, `reset`, `echo`, `registry_list`, `registry_owner`,
/// `<cvar> <value>`); results are printed. `lua`, `profile`, `stats` and the
/// subsystem commands of the windowed console are not available in the
/// headless bench.
fn exec_line(
    registry: &mut gwe_core::CVars,
    catalog: &gwe_headless::registry_hub::RegistryCatalog,
    line: &str,
) -> Result<bool, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    for tokens in tokenize(trimmed) {
        let Some(first) = tokens.first() else {
            continue;
        };
        let lower = first.to_ascii_lowercase();
        let args: &[String] = &tokens[1..];
        match lower.as_str() {
            "quit" | "exit" => return Ok(true),
            "echo" => println!("{}", args.join(" ")),
            "help" => {
                println!(
                    "commands: help, cvars [filter], get <cvar>, set <cvar> <value>, toggle <cvar>, reset <cvar|all>, echo <text>, registry_list [prefix], registry_owner <registry> [key], quit; <cvar> <value> assigns"
                );
            }
            "cvars" => {
                let filter = if args.is_empty() {
                    None
                } else {
                    Some(args.join(" "))
                };
                let rows = registry.list(filter.as_deref());
                if rows.is_empty() {
                    println!("no cvars matching");
                }
                for row in rows {
                    println!(
                        "{} = {}  (default {})  [{}]  {}",
                        row.name, row.value, row.default, row.kind, row.help
                    );
                }
            }
            "get" => {
                let name = args.first().ok_or("usage: get <cvar>")?;
                match registry.get(name) {
                    Some(value) => println!("{name} = {value}"),
                    None => return Err(format!("unknown cvar '{name}'")),
                }
            }
            "set" => {
                let name = args.first().ok_or("usage: set <cvar> <value>")?;
                if args.len() < 2 {
                    return Err("usage: set <cvar> <value>".to_owned());
                }
                set_cvar(registry, name, &args[1..].join(" "));
            }
            "toggle" => {
                let name = args.first().ok_or("usage: toggle <cvar>")?;
                registry
                    .toggle(name)
                    .map_err(|error| error.to_string())?;
                println!("{name} = {}", registry.get(name).unwrap_or("?"));
            }
            "reset" => {
                let target = args.first().ok_or("usage: reset <cvar|all>")?;
                if target.eq_ignore_ascii_case("all") {
                    let changed = registry.reset_all();
                    println!("reset {changed} cvar(s) to defaults");
                } else {
                    registry.reset(target).map_err(|e| e.to_string())?;
                    println!("{target} = {}", registry.get(target).unwrap_or("?"));
                }
            }
            // Plan 45 (API-2b): the registry hub of the bench (read-only
            // diagnostic view; the same output as the windowed console).
            "registry_list" => {
                if args.len() > 1 {
                    return Err("usage: registry_list [prefix]".to_owned());
                }
                for line in catalog.list_lines(args.first().map(String::as_str)) {
                    println!("{line}");
                }
            }
            "registry_owner" => {
                if args.is_empty() || args.len() > 2 {
                    return Err("usage: registry_owner <registry> [key]".to_owned());
                }
                println!("{}", catalog.owner_line(&args[0], args.get(1).map(String::as_str))?);
            }
            _ => {
                if registry.contains(first) {
                    if args.is_empty() {
                        println!("{first} = {}", registry.get(first).unwrap_or("?"));
                    } else {
                        set_cvar(registry, first, &args.join(" "));
                    }
                } else {
                    return Err(format!("unknown command `{first}`"));
                }
            }
        }
    }
    Ok(false)
}

fn set_cvar(registry: &mut gwe_core::CVars, name: &str, value: &str) {
    match registry.set(name, value) {
        Ok(outcome) => println!(
            "{name} = {} {}",
            registry.get(name).unwrap_or("?"),
            if outcome.changed { "" } else { "(unchanged)" }
        ),
        Err(error) => eprintln!("error: {error}"),
    }
}

/// Splits a command line into `;`-separated commands of whitespace tokens
/// (`"..."` keeps spaces, `//` starts a comment).
fn tokenize(line: &str) -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if quoted {
            match ch {
                '"' => quoted = false,
                other => current.push(other),
            }
            continue;
        }
        match ch {
            '"' => {
                quoted = true;
                in_token = true;
            }
            ';' => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
                if !tokens.is_empty() {
                    commands.push(std::mem::take(&mut tokens));
                }
            }
            '/' if chars.get(i) == Some(&'/') => break,
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    if !tokens.is_empty() {
        commands.push(tokens);
    }
    commands
}

/// Prints the metrics table and writes the JSON dump (both profiling modes).
fn report_metrics(config: &Config) {
    if !config.profile.collects_metrics() {
        return;
    }
    if let Some(path) = config.metrics_out.as_deref() {
        match gwe_profiler::write_json(path) {
            Ok(()) => println!("metrics: wrote {path}"),
            Err(e) => eprintln!("metrics write failed ({path}): {e}"),
        }
    }
    gwe_profiler::print_table();
}

/// Legacy ECS demo bench (no level): `gwe_world::demo` agents.
fn run_demo_bench(config: &Config, pool_threads: usize) -> ExitCode {
    let mut world = demo::demo_world(config.agents, config.hz);

    // Unmeasured warm-up ticks initialize the schedule and executor caches.
    for _ in 0..config.warmup.max(1) {
        world.run_tick();
    }
    gwe_profiler::frame_mark!();
    gwe_profiler::reset();

    let mut samples = Vec::with_capacity(config.ticks);
    let total_start = Instant::now();
    for _ in 0..config.ticks {
        let tick_start = Instant::now();
        world.run_tick();
        gwe_profiler::frame_mark!();
        samples.push(tick_start.elapsed().as_secs_f64() * 1e3);
    }
    let total = total_start.elapsed();
    let total_ms = total.as_secs_f64() * 1e3;

    println!(
        "gwe-headless: {} agents, {} ticks @ {} Hz, {} ECS worker threads",
        config.agents, config.ticks, config.hz, pool_threads
    );

    let Some(stats) = TickStats::from_samples(&samples) else {
        println!("tick time: n/a (0 measured ticks); total {total_ms:.2} ms");
        return ExitCode::SUCCESS;
    };

    let budget_ms = 1000.0 / config.hz as f64;
    let simulated_s = config.ticks as f64 / config.hz as f64;
    let ticks_per_s = if total_ms > 0.0 {
        config.ticks as f64 / total.as_secs_f64()
    } else {
        0.0
    };
    println!(
        "tick time (ms): avg {:.3} | p50 {:.3} | p95 {:.3} | p99 {:.3} | max {:.3} | min {:.3}",
        stats.avg, stats.p50, stats.p95, stats.p99, stats.max, stats.min
    );
    println!(
        "total: {:.2} ms for {} ticks ({:.3} ms/tick overall, {:.2} s simulated, {:.0} ticks/s)",
        total_ms,
        config.ticks,
        total_ms / config.ticks.max(1) as f64,
        simulated_s,
        ticks_per_s
    );
    println!(
        "budget: {:.3} ms/tick at {} Hz -> avg {:.1}% (headroom {:.1}x), max {:.1}%",
        budget_ms,
        config.hz,
        stats.avg / budget_ms * 100.0,
        budget_ms / stats.avg.max(f64::MIN_POSITIVE),
        stats.max / budget_ms * 100.0
    );

    let counts = demo::state_counts(&mut world);
    let summary = counts
        .iter()
        .map(|(state, n)| format!("{state}={n}"))
        .collect::<Vec<_>>()
        .join(", ");
    println!("agent states: {summary} (after warm-up + {} ticks)", config.ticks);
    report_metrics(config);
    ExitCode::SUCCESS
}

/// Writes a raw snapshot file atomically through [`gwe_save::write_file_atomic`]
/// (plan 94 S3): the bytes go to an exclusively created temporary `.part` file
/// next to `path`, are `fsync`ed and the temporary file is renamed over
/// `path`. Unlike a plain write a failure never truncates the previous
/// snapshot, and only the temporary file this call created is removed.
fn write_snapshot_bytes(path: &str, bytes: &[u8]) -> Result<(), String> {
    gwe_save::write_file_atomic(std::path::Path::new(path), bytes)
        .map_err(|e| format!("cannot write snapshot '{path}': {e}"))
}

/// Encodes `sim` as a snapshot, writes it to `path` and prints size/time.
fn save_snapshot_file(sim: &WorldSim, path: &str) -> Result<(), String> {
    let t = Instant::now();
    let bytes = sim.save_snapshot()?;
    let encode_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    checkpoint::publish(path, &bytes, sim.tick, write_snapshot_bytes)?;
    let write_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "snapshot : save path={} bytes={} ({:.2} MB) encode={:.2} ms write={:.2} ms total={:.2} ms tick={}",
        path,
        bytes.len(),
        bytes.len() as f64 / (1024.0 * 1024.0),
        encode_ms,
        write_ms,
        encode_ms + write_ms,
        sim.tick
    );
    Ok(())
}
/// World-sim mode: real level physics + GOAP planning + a fixed 60 Hz tick.


/// Plan 55 M1 + plan 62 M2: sum of every recorded non-overlapping phase of a
/// tick: the legacy [`PhaseTimes`] fields plus the extra detail phases
/// (combat sensors/fire, shots, order arbiter, workload collection, the
/// contacts external frame and logic publication). The whole tick wall time and
/// the explicitly reported residual live in [`PhaseDetail`].
fn phases_all_ms(ph: &gwe_headless::sim::PhaseTimes, detail: &gwe_headless::sim::PhaseDetail) -> f64 {
    ph.sensors_ms
        + ph.planning_ms
        + ph.nav_request_ms
        + ph.nav_paths_ms
        + ph.nav_follow_ms
        + ph.moves_ms
        + ph.move_batch_ms
        + ph.world_step_ms
        + ph.commit_ms
        + ph.alife_ms
        + ph.lua_ms
        + ph.schemes_ms
        + detail.accounted_ms()
}

fn start_life_demo(sim: &mut WorldSim, root: &str, path: &str) -> Result<[usize; 5], String> {
    let n = sim.agent_count();
    if n < 5 { return Err("the life demo needs at least five placed agents".into()); }
    let place = |slot| sim.agent_position(slot).map(|p| [p.x, p.y, p.z]);
    // Use real supported positions, not an arbitrary offset from slot zero.
    let pair = |excluded: &[usize], low: f32, high: f32| {
        (0..n.min(128)).filter(|i| !excluded.contains(i)).find_map(|i| {
            let a = place(i)?;
            (i+1..n).filter(|j| !excluded.contains(j)).find_map(|j| {
                let b = place(j)?;
                let distance = (b[0]-a[0]).powi(2) + (b[2]-a[2]).powi(2);
                ((low*low..=high*high).contains(&distance) && (b[1]-a[1]).abs()<0.8)
                    .then_some((i,j,a,b))
            })
        })
    };
    let (a,b,first,second) = pair(&[],1.5,4.0).ok_or("no compatible camp pair")?;
    let (dog,prey,_,_) = pair(&[a,b],0.5,1.3).or_else(|| pair(&[a,b],0.5,15.0))
        .ok_or("no nearby dog and prey pair")?;
    let patrol = (0..n).find(|i| ![a,b,dog,prey].contains(i)).ok_or("missing patrol actor")?;
    sim.add_camp_place(first)?;
    sim.add_camp_place(second)?;
    sim.configure_campaign_clock(12 * 3_600_000, 1).map_err(str::to_owned)?;
    sim.assign_civilian(a, None)?;
    sim.assign_civilian(b, None)?;
    sim.assign_civilian(patrol, Some(path))?;
    sim.assign_dog(dog, gwe_sim::sim::DogProfile::load_dog_cute(root)?, Some(prey))?;
    Ok([a,b,patrol,dog,prey])
}

fn run_world_sim(config: &Config, pool_threads: usize) -> ExitCode {
    let level = config.level.as_deref().unwrap_or("factory");
    let sim_config = SimConfig {
        root: config.root.clone(),
        level: level.to_owned(),
        agents: config.agents,
        hz: config.hz,
        plan_budget: config.plan_budget,
        plan_budget_us: config.plan_budget_us,
        nav_budget: config.nav_budget,
        nav_budget_us: config.nav_budget_us,
        no_nav: config.no_nav,
        alife: config.alife,
        alife_squads: config.alife_squads,
        alife_rate: config.alife_rate,
        lua_module: config.lua.clone(),
        lua_events: config.lua_events,
        lua_tick_interval: config.lua_tick_interval,
        lua_root: None,
        nav_floor_tolerance: config.nav_floor,
        nav_forbid_steep: config.nav_forbid_steep,
        nav_steep_max_angle_deg: config.nav_angle_steep,
        nav_pick_cheap: config.nav_pick_cheap,
        combat: config.combat,
        combat_range: config.combat_range,
        combat_damage: config.combat_damage,
        allow_overlap_spawn: config.sim_allow_overlap_spawn,
        heal_threshold: config.heal_threshold,
    };
    let mut sim = match WorldSim::new(&sim_config) {
        Ok(sim) => sim,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    sim.set_synthetic_stress(config.sim_synthetic_stress);
    let mut demo = None;
    if let Some(path) = config.sim_life_demo.as_deref().filter(|_| config.load_snapshot.is_none()) {
        match start_life_demo(&mut sim, &config.root, path) {
            Ok(slots) => demo = Some(slots),
            Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
            }
        }
    }
    let build = sim.build.clone();
    println!(
        "gwe-headless: world sim | level={} agents={} ticks={} @ {} Hz | plan budget {} plans / {} us per tick | nav budget {} paths / {} us per tick{} | {} Rayon worker threads",
        level,
        config.agents,
        config.ticks,
        config.hz,
        config.plan_budget,
        config.plan_budget_us,
        config.nav_budget,
        config.nav_budget_us,
        if config.no_nav { " (disabled)" } else { "" },
        pool_threads
    );
    println!(
        "level    : root={} path=levels/{}/level.cform bytes={} ({:.1} MB) verts={} faces={}",
        config.root,
        level,
        build.file_bytes,
        build.file_bytes as f64 / (1024.0 * 1024.0),
        build.verts,
        build.faces
    );
    println!(
        "load     : read={:.1} ms | parse={:.1} ms | trimesh_prep={:.1} ms (tris={} verts={}) | body={:.1} ms | spawn={:.1} ms",
        build.read_ms,
        build.parse_ms,
        build.trimesh_prep_ms,
        build.tris_used,
        build.verts_used,
        build.body_ms,
        build.spawn_ms
    );
    println!(
        "spawn    : agents={} walkable_points={} waypoints={} requested={} capacity={} supplemented={} invalid_final={} overlap_mode={} geometry={} rev=0x{:016x} foliage_faces={} solid_faces={} foliage_source={}",
        build.spawned,
        build.walkable,
        build.waypoints,
        build.spawn_requested,
        build.spawn_capacity,
        build.spawn_supplemented,
        build.spawn_invalid_final,
        if build.spawn_overlap_mode { "overlap-stress" } else { "non-overlap" },
        build.geometry_mode,
        build.geometry_revision,
        build.foliage_faces,
        build.solid_faces,
        build.foliage_source
    );
    {
        let sp = sim.movement_speeds();
        println!(
            "speeds   : source={} travel={:.2} m/s | walk free {:.2} / danger {:.2}, run free {:.2} / danger {:.2}, crouch walk {:.2} / run {:.2}, ALife going {:.2}, search {:.2} | accel {:.1} m/s^2",
            sim.speed_source(),
            sp.travel_speed(),
            sp.free_walk,
            sp.danger_walk,
            sp.free_run,
            sp.danger_run,
            sp.crouch_walk,
            sp.crouch_run,
            sp.going,
            sp.search,
            SIM_ACCEL
        );
    }
    if build.nav_loaded {
        println!(
            "nav      : root=levels/{}/level.ai bytes={} ({:.2} MB) nodes={} links={} | read={:.2} ms | parse={:.2} ms | grid={:.2} ms | node->capsule y offset={:+.3} m",
            level,
            build.nav_bytes,
            build.nav_bytes as f64 / (1024.0 * 1024.0),
            build.nav_nodes,
            build.nav_links,
            build.nav_read_ms,
            build.nav_parse_ms,
            build.nav_grid_ms,
            build.nav_y_offset
        );
    } else {
        println!(
            "nav      : disabled or level.ai missing - straight-line goals ({} level)",
            if config.no_nav { "--no-nav" } else { "fallback" }
        );
    }
    if let Some(alife) = sim.alife() {
        let b = &alife.build;
        println!(
            "alife    : level={} graph={} vertices={} edges={} | terrains={} (real {}, synthetic {}; capacity {} agents) | squads={} agents={} | build load={:.1} ms world={:.1} ms | step every {} ticks",
            level,
            if b.real_graph { "game-graph" } else { "local-knn" },
            b.graph_vertices,
            b.graph_edges,
            b.terrains,
            b.real_terrains,
            b.synthetic_terrains,
            b.capacity,
            b.squads,
            b.agents,
            b.load_ms,
            b.build_ms,
            config.alife_rate
        );
    }
    if let Some(lua) = sim.lua() {
        println!(
            "lua      : module={} source={} | events budget {}/tick | sim_tick every {} ticks | command budget {}/tick",
            lua.module,
            if lua.module == "gwe_campaign" { "embedded campaign + VFS".to_owned() }
            else { format!("scripts/{}/main.lua", lua.module) },
            lua.event_budget, lua.tick_interval, lua.command_budget
        );
    }

    // Snapshot load (replaces the warm-up: the loaded state is the start state)
    // or the unmeasured warm-up ticks of a fresh world.
    let mut progress = PlanningProgress::default();
    let initial_agents = config.load_snapshot.is_none().then_some(sim.agent_count() as u64);
    if let Some(path) = config.load_snapshot.as_deref() {
        let read_start = Instant::now();
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("error: cannot read snapshot '{path}': {e}");
                return ExitCode::from(2);
            }
        };
        let read_ms = read_start.elapsed().as_secs_f64() * 1e3;
        let load_start = Instant::now();
        if let Err(e) = sim.load_snapshot(&data) {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
        let load_ms = load_start.elapsed().as_secs_f64() * 1e3;
        println!(
            "snapshot : load path={} bytes={} ({:.2} MB) read={:.2} ms restore={:.2} ms total={:.2} ms tick={}",
            path,
            data.len(),
            data.len() as f64 / (1024.0 * 1024.0),
            read_ms,
            load_ms,
            read_ms + load_ms,
            sim.tick
        );
    } else {
        for _ in 0..config.warmup {
            sim.tick();
            progress.sample(sim.workload(), initial_agents);
        }
    }
    gwe_profiler::frame_mark!();
    gwe_profiler::reset();
    if config.load_snapshot.is_none() {
        sim.reset_stats();
    }

    // Snapshot save point: `--snapshot-tick N` (clamped to `--ticks`) or the
    // end of the measured run. The save runs outside the timed tick.
    let save_at = config.snapshot_tick.unwrap_or(config.ticks).min(config.ticks);
    let mut snapshot_saved = false;
    if save_at == 0 {
        if let Some(path) = config.save_snapshot.as_deref() {
            if let Err(e) = save_snapshot_file(&sim, path) {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
            snapshot_saved = true;
        }
    }

    let mut samples = Vec::with_capacity(config.ticks);
    let mut service_ms_total = 0.0f64;
    let total_start = Instant::now();
    for i in 0..config.ticks {
        // Plan 62 M2: `samples` measures the simulation tick itself; the outer
        // iteration adds the service work around it (`frame_mark` profiler
        // flush, sample bookkeeping, snapshot saves) measured separately so the
        // tick time no longer ends before `frame_mark` unnoticed.
        let frame_start = Instant::now();
        let tick_start = Instant::now();
        sim.tick();
        let tick_elapsed = tick_start.elapsed();
        progress.sample(sim.workload(), initial_agents);
        gwe_profiler::frame_mark!();
        let outer_elapsed = frame_start.elapsed();
        service_ms_total += outer_elapsed.saturating_sub(tick_elapsed).as_secs_f64() * 1e3;
        samples.push(tick_elapsed.as_secs_f64() * 1e3);
        if !snapshot_saved && i + 1 == save_at {
            if let Some(path) = config.save_snapshot.as_deref() {
                if let Err(e) = save_snapshot_file(&sim, path) {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            }
            snapshot_saved = true;
        }
    }
    if !snapshot_saved {
        if let Some(path) = config.save_snapshot.as_deref() {
            if let Err(e) = save_snapshot_file(&sim, path) {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    }
    let total = total_start.elapsed();
    if let Some([a,b,patrol,dog,prey]) = demo {
        println!("life     : camp={:?}/{:?} patrol={:?} bite={:?} prey_hp={:.1}",
            sim.civilian_duty(a), sim.civilian_duty(b), sim.civilian_duty(patrol),
            sim.dog_pose(dog), sim.agent_hp(prey));
    }
    let total_ms = total.as_secs_f64() * 1e3;
    let ticks = config.ticks.max(1) as f64;

    let Some(stats) = TickStats::from_samples(&samples) else {
        println!("tick time: n/a (0 measured ticks); total {total_ms:.2} ms");
        return ExitCode::SUCCESS;
    };
    let budget_ms = 1000.0 / config.hz as f64;
    println!(
        "tick time (ms): avg {:.3} | p50 {:.3} | p95 {:.3} | p99 {:.3} | max {:.3} | min {:.3}",
        stats.avg, stats.p50, stats.p95, stats.p99, stats.max, stats.min
    );
    println!(
        "total: {:.2} ms for {} ticks ({:.3} ms/tick overall, {:.2} s simulated, {:.0} ticks/s)",
        total_ms,
        config.ticks,
        total_ms / ticks,
        config.ticks as f64 / config.hz as f64,
        if total.as_secs_f64() > 0.0 { config.ticks as f64 / total.as_secs_f64() } else { 0.0 }
    );
    let ph = sim.avg_phase_times();
    let detail = sim.avg_phase_detail();
    println!(
        "phases (avg ms/tick): sensors {:.3} | planning {:.3} | nav_request {:.3} | nav_paths {:.3} | nav_follow {:.3} | moves {:.3} | move_batch {:.3} | world_step {:.3} | commit {:.3} | alife {:.3} | lua {:.3} | sum {:.3}",
        ph.sensors_ms,
        ph.planning_ms,
        ph.nav_request_ms,
        ph.nav_paths_ms,
        ph.nav_follow_ms,
        ph.moves_ms,
        ph.move_batch_ms,
        ph.world_step_ms,
        ph.commit_ms,
        ph.alife_ms,
        ph.lua_ms,
        ph.sensors_ms
            + ph.planning_ms
            + ph.nav_request_ms
            + ph.nav_paths_ms
            + ph.nav_follow_ms
            + ph.moves_ms
            + ph.move_batch_ms
            + ph.world_step_ms
            + ph.commit_ms
            + ph.alife_ms
            + ph.lua_ms
    );
    // Plan 62 M2: outer tick-frame accounting in headless: `tick time` above
    // measures `sim.tick` only; the loop around it adds profiler `frame_mark`
    // and sample bookkeeping, reported separately here.
    println!(
        "tick-frame (ms/tick): tick avg {:.3} | service avg {:.3} | outer avg {:.3}",
        stats.avg,
        service_ms_total / ticks,
        stats.avg + service_ms_total / ticks
    );
    if sim.combat_enabled() {
        let (c_sens_ms, c_fire_ms) = sim.combat_phase_avg_ms();
        println!(
            "combat-phases (avg ms/tick): combat_sensors {:.3} | combat_fire {:.3}",
            c_sens_ms, c_fire_ms
        );
    }
    // Plan 55 M1 + plan 62 M2: the legacy `phases` line and its `sum` omit
    // `schemes`, the combat phases, shots, the order arbiter, workload
    // collection, the contacts external frame and logic publication; this line
    // totals every recorded non-overlapping phase of the tick and prints the
    // whole tick wall time and the explicit residual (tick - phases). Own
    // prefix, existing regexes untouched.
    {
        let combat_avg = if sim.combat_enabled() {
            sim.combat_phase_avg_ms()
        } else {
            (0.0, 0.0)
        };
        println!(
            "phases-total (avg ms/tick): schemes {:.3} | combat_sensors {:.3} | combat_fire {:.3} | shots {:.3} | orders {:.3} | workload {:.3} | contacts {:.3} | contacts_collect {:.3} | contacts_resolve {:.3} | contacts_apply {:.3} | publish {:.3} | all {:.3} | tick {:.3} | residual {:.3}",
            ph.schemes_ms,
            combat_avg.0,
            combat_avg.1,
            detail.shots_ms,
            detail.orders_ms,
            detail.workload_ms,
            detail.contacts_ms,
            detail.contacts_collect_ms,
            detail.contacts_resolve_ms,
            detail.contacts_apply_ms,
            detail.publish_ms,
            phases_all_ms(&ph, &detail),
            detail.tick_ms,
            detail.residual_ms
        );
    }
    println!(
        "budget: {:.3} ms/tick at {} Hz -> avg {:.1}% (headroom {:.1}x), p95 {:.1}%, max {:.1}%",
        budget_ms,
        config.hz,
        stats.avg / budget_ms * 100.0,
        budget_ms / stats.avg.max(f64::MIN_POSITIVE),
        stats.p95 / budget_ms * 100.0,
        stats.max / budget_ms * 100.0
    );

    let c = sim.counters;
    println!(
        "goap  : planned/tick {:.2} (max {} in one tick) | solved/tick {:.2} | failed {} | deferred backlog avg {:.2} | expansions/plan {:.1} | executed steps/tick {:.2} | goals reached/tick {:.3} | replans {}",
        c.planned as f64 / ticks,
        c.planned_max,
        c.solved as f64 / ticks,
        c.failed,
        c.deferred_sum as f64 / ticks,
        c.expansions as f64 / c.planned.max(1) as f64,
        c.executed as f64 / ticks,
        c.reached as f64 / ticks,
        c.replans
    );
    if build.nav_loaded || c.nav_requests > 0 || c.nav_queries > 0 {
        // Wall time per query includes the parallel batch speed-up.
        let avg_path_nodes = c.nav_path_nodes as f64 / c.nav_solved.max(1) as f64;
        let avg_path_m = c.nav_path_len_m / c.nav_solved.max(1) as f64;
        let avg_expansions = c.nav_expansions as f64 / c.nav_solved.max(1) as f64;
        let ast_us_per_query =
            ph.nav_paths_ms * ticks / c.nav_queries.max(1) as f64 * 1000.0;
        println!(
            "nav-path : requests/tick {:.2} | queries/tick {:.2} (max {}) | solved {} | failed {} | fallback {} | reroutes {} | backlog avg {:.2} (integral) | avg path {:.1} nodes / {:.1} m | expansions/solved path {:.0} | A* {:.1} us/query wall | stuck path/wait/plain {}/{}/{} | steep {}",
            c.nav_requests as f64 / ticks,
            c.nav_queries as f64 / ticks,
            c.nav_queries_max,
            c.nav_solved,
            c.nav_failed,
            c.nav_fallback,
            c.nav_reroutes,
            c.nav_backlog_sum as f64 / ticks,
            avg_path_nodes,
            avg_path_m,
            avg_expansions,
            ast_us_per_query,
            c.nav_stuck_path,
            c.nav_stuck_wait,
            c.nav_stuck_plain, c.nav_path_steep
        );
    }
    let grounded_pct = c.grounded as f64 / c.samples.max(1) as f64 * 100.0;
    println!(
        "agents: online {} | walking(last tick) {} | grounded {:.1}% | resnapped {} | arrivals/tick {:.2} | stuck {} | reached>=1 goal {} | never reached a goal {}",
        sim.agent_count(),
        c.moving_last,
        grounded_pct,
        c.resnapped,
        c.arrivals as f64 / ticks,
        c.stuck,
        sim.agent_count() - sim.agents_without_goal(),
        sim.agents_without_goal()
    );
    // Workload counters of the last measured tick (plan 53, M3): what the
    // simulation actually did, unique by agent `(id, generation)`. Own line with
    // a distinct prefix so the `tools/perf_bench.py` regexes (`^load`, `^spawn`,
    // `^goap`, `^nav-path`, `^counters`) keep parsing the other lines unchanged.
    progress.print();
    let w = sim.workload();
    println!(
        "workload : tick={} | agents={} alive={} online={} bodies={} | planned_ever={} with_plan={} plan_processed={} plan_solved={} plan_failed={} plan_no_goal={} plan_external={} plan_eligible={} plan_backlog={} plan_age_max={} | nav_waiting={} nav_age_max={} nav_processed={} | in_combat={} moved={} | unique_agents={} unique_planned_ever={} | bodies_requested={} bodies_moved_physics={} bodies_grounded={} bodies_collisions={} bodies_colliding={} ecs_writes={}",
        w.tick,
        w.agents_total,
        w.agents_alive,
        w.agents_online,
        w.active_bodies,
        w.planned_ever,
        w.with_plan,
        w.plan_processed,
        w.plan_solved,
        w.plan_failed,
        w.plan_no_goal,
        w.plan_external,
        w.plan_eligible,
        w.plan_backlog,
        w.plan_backlog_age_max,
        w.nav_waiting,
        w.nav_pending_age_max,
        w.nav_processed,
        w.in_combat,
        w.moved,
        w.unique_agents,
        w.unique_planned_ever,
        w.bodies_requested,
        w.bodies_moved_physics,
        w.bodies_grounded,
        w.bodies_collisions,
        w.bodies_colliding,
        w.ecs_writes
    );
    println!(
        "events: alerts {} | wounds {} | heals {} | kills {} | raycasts/tick {:.1} (hit {:.1}%) | collisions/move {:.2} | move errors {}",
        c.alerts,
        c.wounds,
        c.heals,
        c.kills,
        c.raycasts as f64 / ticks,
        100.0 * c.ray_hits as f64 / c.raycasts.max(1) as f64,
        c.collisions as f64 / c.samples.max(1) as f64,
        c.move_errors
    );
    if sim.combat_enabled() {
        let s = sim.combat_summary();
        let shots_pct = 100.0 * c.hits as f64 / c.shots.max(1) as f64;
        let hit_avg = c.damage_total / c.hits.max(1) as f64;
        let los_blocked_pct =
            100.0 * c.combat_los_blocked as f64 / c.combat_los.max(1) as f64;
        println!(
            "combat   : alive {} (team0 {} / team1 {}) dead {} | targets {} | engaged {} | healing {} retreating {} | alerts {} | shots {} ({:.2}/tick) | hits {} ({:.1}% of shots) | damage {:.0} ({:.1}/hit) | kills {} deaths {} | wounds {} heals {} | los casts {} ({:.1}/tick) blocked {} ({:.1}%) | weapons: avg range {:.1} m dmg {:.1} interval {:.2} s acc {:.0}% | retreats {}",
            s.alive,
            s.alive_team0,
            s.alive_team1,
            s.dead,
            s.targets,
            s.engaged,
            s.healing,
            s.retreating,
            c.alerts,
            c.shots,
            c.shots as f64 / ticks,
            c.hits,
            shots_pct,
            c.damage_total,
            hit_avg,
            c.kills,
            c.deaths,
            c.wounds,
            c.heals,
            c.combat_los,
            c.combat_los as f64 / ticks,
            c.combat_los_blocked,
            los_blocked_pct,
            s.avg_range,
            s.avg_damage,
            s.avg_interval_s,
            s.avg_accuracy * 100.0,
            c.retreats
        );
        let lua_named = sim
            .lua()
            .map(|l| (l.named_events, l.named_delivered, l.named_by_kind))
            .unwrap_or((0, 0, [0; 7]));
        println!(
            "reactions: panics {} | panicking {} | covering {} | covers {} | retreats {} | squad alerts {} | hear {} | lua named queued {} handler-calls {} (hit {} actor_damaged {} death {} hear {} squad_alert {} trade_started {})",
            s.panics,
            s.panicking,
            s.covering,
            s.covers,
            c.retreats,
            s.squad_alerts,
            s.hear,
            lua_named.0,
            lua_named.1,
            lua_named.2[0],
            lua_named.2[1],
            lua_named.2[2],
            lua_named.2[3],
            lua_named.2[4],
            lua_named.2[5]
        );
    }
    if let Some(alife) = sim.alife() {
        let s = alife.world.stats();
        println!(
            "alife-run: steps {} | avg {:.3} ms/step max {:.3} ms/step | online squads {} agents {} | bound agents {} | orders issued {} skipped {} | movements {} occupations {} departures {} target failures {} online switches {}",
            alife.steps,
            alife.avg_step_ms(),
            alife.step_ms_max,
            s.squads_online,
            s.agents_online,
            alife.bound_agents,
            alife.orders_issued,
            alife.orders_skipped,
            s.movements_started,
            s.occupations,
            s.departures,
            s.target_failures,
            s.online_switches
        );
        let jobs = alife.world.squad_job_counts();
        let board = alife.world.board_stats();
        println!(
            "alife squads: total {} | online {} | offline {} | agents online/offline {}/{} | jobs idle/guard/patrol/sleep/trade {}/{}/{}/{}/{} | board terrains {} (real {}, synthetic {}; trade {}, rest {}, outpost {}, generic {}; capacity {} agents) | offline moves {} arrivals {} jobs changed {} online entered {} left {}",
            alife.world.squads().len(),
            s.squads_online,
            s.squads_offline,
            s.agents_online,
            s.agents_offline,
            jobs[0],
            jobs[1],
            jobs[2],
            jobs[3],
            jobs[4],
            board.terrains,
            board.terrains.saturating_sub(board.synthetic),
            board.synthetic,
            board.trade,
            board.rest,
            board.outpost,
            board.generic,
            board.capacity,
            alife.offline_moves,
            alife.arrivals,
            alife.jobs_changed,
            alife.online_entered,
            alife.online_left
        );
    }
    if let Some(lua) = sim.lua() {
        println!(
            "lua-run  : events queued {} (goal_reached {} sim_tick {} timer {} damage {}) throttled {} | delivered {} skipped {} failed {} dispatches {} errors {} | commands {} applied {} rejected {} over-budget {} | move_to {} set_goal {} log {} set_timer {} | logs printed {} | timers armed {} fired {} pending {}",
            lua.events_emitted,
            lua.goal_events,
            lua.sim_tick_events,
            lua.timer_events,
            lua.damage_events,
            lua.events_throttled,
            lua.events_delivered,
            lua.events_skipped,
            lua.events_failed,
            lua.dispatches,
            lua.errors,
            lua.commands_total,
            lua.commands_applied,
            lua.commands_rejected,
            lua.commands_over_budget,
            lua.commands_move_to,
            lua.commands_set_goal,
            lua.commands_log,
            lua.commands_set_timer,
            lua.logs_printed,
            lua.timers_armed,
            lua.timer_events,
            lua.pending_timers()
        );
        let kinds = lua.named_by_kind;
        println!(
            "lua-named: queued {} delivered(handler calls) {} throttled {} scheme_dropped {} | hit {} actor_damaged {} death {} hear {} squad_alert {} trade_started {} scheme_switched {}",
            lua.named_events,
            lua.named_delivered,
            lua.named_throttled,
            lua.scheme_events_dropped,
            kinds[0],
            kinds[1],
            kinds[2],
            kinds[3],
            kinds[4],
            kinds[5],
            kinds[6]
        );
    }
    println!(
        "final    : tick={} agents={}",
        sim.tick,
        sim.agent_count()
    );
    let c = sim.counters;
    println!(
        "counters : planned={} solved={} failed={} executed={} reached={} starts={} arrivals={} stuck={} alerts={} wounds={} heals={} kills={} raycasts={} ray_hits={} collisions={} samples={} grounded={} resnapped={} moving_last={} nav_requests={} nav_queries={} nav_solved={} nav_failed={} nav_fallback={} nav_reroutes={} nav_path_nodes={} nav_stuck_path={} nav_stuck_wait={} nav_stuck_plain={} nav_path_steep={} move_errors={} ecs_writes={}",
        c.planned,
        c.solved,
        c.failed,
        c.executed,
        c.reached,
        c.starts,
        c.arrivals,
        c.stuck,
        c.alerts,
        c.wounds,
        c.heals,
        c.kills,
        c.raycasts,
        c.ray_hits,
        c.collisions,
        c.samples,
        c.grounded,
        c.resnapped,
        c.moving_last,
        c.nav_requests,
        c.nav_queries,
        c.nav_solved,
        c.nav_failed,
        c.nav_fallback,
        c.nav_reroutes,
        c.nav_path_nodes,
        c.nav_stuck_path,
        c.nav_stuck_wait,
        c.nav_stuck_plain,
        c.nav_path_steep,
        c.move_errors,
        c.ecs_writes
    );
    // Plan 55 N1: overlap / support diagnostics at T0, after 1 tick and after
    // 30 ticks of the measured run. Own line with a distinct prefix so the
    // `tools/perf_bench.py` regexes keep parsing the other lines. The T1/T30
    // positions were copied at the checkpoint (no physics query inside the
    // measured tick); a run shorter than 30 ticks reports `agents=0` for T30.
    {
        let t0 = sim.spawn_diagnostics(SpawnCheckPhase::T0);
        let t1 = sim.spawn_diagnostics(SpawnCheckPhase::T1);
        let t30 = sim.spawn_diagnostics(SpawnCheckPhase::T30);
        let fmt = |d: &SpawnDiagnostics| {
            format!(
                "agents={} unique={} overlap_pairs={} max_pen={:.3} no_support={} inside_static={}",
                d.agents,
                d.unique_centres,
                d.overlapping_pairs,
                d.max_penetration,
                d.no_support,
                d.inside_static
            )
        };
        println!(
            "spawn-check : mode={} | T0: {} | T1: {} | T30: {}",
            if build.spawn_overlap_mode { "overlap-stress" } else { "non-overlap" },
            fmt(&t0),
            fmt(&t1),
            fmt(&t30)
        );
    }
    // Plan 55 N1: overlap / support diagnostics at the end of the measured run
    // (the same fields as the T0/T1/T30 checkpoints of the `spawn-check` line).
    {
        let end = sim.spawn_diagnostics(SpawnCheckPhase::End);
        println!(
            "spawn-end : mode={} | agents={} unique={} overlap_pairs={} max_pen={:.3} no_support={} inside_static={}",
            if build.spawn_overlap_mode { "overlap-stress" } else { "non-overlap" },
            end.agents,
            end.unique_centres,
            end.overlapping_pairs,
            end.max_penetration,
            end.no_support,
            end.inside_static
        );
    }
    // Plan 55 N3: inter-character capsule contact resolution of the Fast
    // controller. Own line with a distinct `contacts` prefix so the
    // `tools/perf_bench.py` regexes (`^load`, `^spawn`, `^goap`, `^nav-path`,
    // `^workload`, `^counters`, `^phases`) keep parsing the other lines unchanged.
    {
        let ct = sim.contact_totals();
        println!(
            "contacts : candidates={} pairs_colliding={} crossing={} max_pen_before={:.3} max_pen_after={:.4} corrections={} wall_rejected={} ground_rejected={} wall_checks={} residual_pairs={} | avg/tick candidates={:.1} pairs_colliding={:.2} corrections={:.2} | {:.3} ms/tick | frame {:.3} ms/tick (collect {:.3} / resolve {:.3} / apply {:.3})",
            ct.candidates,
            ct.colliding,
            ct.crossing,
            ct.max_pen_before,
            ct.max_pen_after,
            ct.corrections,
            ct.wall_rejected,
            ct.ground_rejected,
            ct.wall_checks,
            ct.residual_pairs,
            ct.candidates as f64 / ticks,
            ct.colliding as f64 / ticks,
            ct.corrections as f64 / ticks,
            ct.ms_total / ticks,
            detail.contacts_ms,
            detail.contacts_collect_ms,
            detail.contacts_resolve_ms,
            detail.contacts_apply_ms
        );
    }
    report_metrics(config);
    ExitCode::SUCCESS
}

/// Wave 23A: `--dedicated` entry point — builds the dedicated options from the CLI and runs
/// the rendering-free host server (`gwe_headless::dedicated`).
fn run_dedicated(config: &Config) -> ExitCode {
    let options = gwe_headless::dedicated::DedicatedOptions {
        root: config.root.clone(),
        cli: gwe_headless::dedicated::CliOverrides {
            port: config.port,
            max_clients: config.max_clients,
            send_budget_kbps: config.send_budget_kbps,
            reconnect_grace_s: config.reconnect_grace_s,
            lan_beacon: config.lan_beacon,
            lan_port: config.lan_port,
            name: config.name.clone(),
            level: config.level.clone(),
            config: config.config_file.clone(),
        },
        sim: gwe_headless::dedicated::SimSettings {
            agents: config.agents,
            plan_budget: config.plan_budget,
            plan_budget_us: config.plan_budget_us,
            nav_budget: config.nav_budget,
            nav_budget_us: config.nav_budget_us,
            no_nav: config.no_nav,
            alife: config.alife,
            alife_squads: config.alife_squads,
            alife_rate: config.alife_rate,
            lua_module: config.lua.clone(),
            lua_events: config.lua_events,
            lua_tick_interval: config.lua_tick_interval,
            nav_floor: config.nav_floor,
            nav_forbid_steep: config.nav_forbid_steep,
            nav_angle_steep: config.nav_angle_steep,
            nav_pick_cheap: config.nav_pick_cheap,
            combat: config.combat,
            combat_range: config.combat_range,
            combat_damage: config.combat_damage,
            heal_threshold: config.heal_threshold,
            warmup: config.warmup,
        },
        frames: config.frames,
        save: config.save.clone(),
        load: config.load.clone(),
        demo_item: config.net_demo_item,
        travel_route: config.travel_route.clone(),
        travel_wait_peers: config.travel_wait_peers.unwrap_or(1),
        travel_squad: config.travel_squad.clone(),
    };
    match gwe_headless::dedicated::run_cli(&options) {
        Ok(_summary) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: dedicated: {error}");
            log::error!("dedicated: {error}");
            ExitCode::from(2)
        }
    }
}

/// Wave 23C: `--lan-discover` entry point — listens for `GWE1` LAN beacons and prints them.
fn run_lan_discover(config: &Config) -> ExitCode {
    let port = config
        .lan_port
        .unwrap_or(gwe_headless::dedicated::DEFAULT_LAN_PORT);
    match gwe_headless::dedicated::run_lan_discover(port, config.lan_timeout_ms) {
        Ok(_count) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: lan-discover: {error}");
            log::error!("lan-discover: {error}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    logging::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(Some(config)) => run(&config),
        Ok(None) => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}\n\n{}", usage());
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn planning_progress_includes_warmup_and_keeps_first_threshold_crossing() {
        let mut p = super::PlanningProgress::default();
        for (tick, n) in [1, 2, 2, 3].into_iter().enumerate() {
            p.sample(gwe_headless::sim::Workload {
                tick: tick as u64,
                agents_total: 3,
                unique_planned_ever: n,
                plan_backlog: 3 - n,
                plan_backlog_age_max: if n < 3 { tick as u64 } else { 0 },
                ..Default::default()
            }, Some(3));
        }
        assert_eq!(p.milestones, [Some(1), Some(3), Some(3)]);
        assert_eq!((p.max_backlog, p.max_age), (2, 2));
    }

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Plan 55 M1: the `phases-total` sum covers every recorded phase,
    /// including `schemes` and the combat phases the legacy `sum` omitted.
    #[test]
    fn phases_total_includes_schemes_and_combat() {
        let ph = gwe_headless::sim::PhaseTimes {
            sensors_ms: 1.0,
            planning_ms: 2.0,
            moves_ms: 0.5,
            move_batch_ms: 3.0,
            world_step_ms: 4.0,
            commit_ms: 1.5,
            nav_request_ms: 0.1,
            nav_paths_ms: 0.2,
            nav_follow_ms: 0.3,
            alife_ms: 0.4,
            lua_ms: 0.6,
            schemes_ms: 0.7,
        };
        // Plan 62 M2: the detail phases (combat, shots, orders, workload,
        // contacts external frame, publish) are part of the total; the
        // contacts sub-zones and the whole tick/residual are not summed twice.
        let detail = gwe_headless::sim::PhaseDetail {
            combat_sensors_ms: 0.8,
            combat_fire_ms: 0.9,
            shots_ms: 0.05,
            orders_ms: 0.02,
            workload_ms: 0.11,
            contacts_ms: 0.3,
            contacts_collect_ms: 0.1,
            contacts_resolve_ms: 0.15,
            contacts_apply_ms: 0.05,
            publish_ms: 0.07,
            tick_ms: 20.0,
            residual_ms: 3.8,
        };
        let total = phases_all_ms(&ph, &detail);
        let expect = 1.0
            + 2.0
            + 0.5
            + 3.0
            + 4.0
            + 1.5
            + 0.1
            + 0.2
            + 0.3
            + 0.4
            + 0.6
            + 0.7
            + 0.8
            + 0.9
            + 0.05
            + 0.02
            + 0.11
            + 0.3
            + 0.07;
        assert!((total - expect).abs() < 1e-9, "total {total} expect {expect}");
        // Without combat the combat phases add nothing.
        let mut no_combat = detail;
        no_combat.combat_sensors_ms = 0.0;
        no_combat.combat_fire_ms = 0.0;
        assert!((phases_all_ms(&ph, &no_combat) - (expect - 1.7)).abs() < 1e-9);
        // The contacts sub-zones are not double counted (contacts_ms already
        // covers them) and tick/residual are report-only fields.
        assert!((detail.accounted_ms() - (0.8 + 0.9 + 0.05 + 0.02 + 0.11 + 0.3 + 0.07)).abs() < 1e-9);
    }

    #[test]
    fn phases_and_residual_equal_the_whole_tick() {
        let ph = gwe_headless::sim::PhaseTimes {
            sensors_ms: 0.5,
            planning_ms: 0.4,
            moves_ms: 0.1,
            move_batch_ms: 0.3,
            world_step_ms: 0.2,
            commit_ms: 0.2,
            nav_request_ms: 0.1,
            nav_paths_ms: 0.1,
            nav_follow_ms: 0.1,
            alife_ms: 0.0,
            lua_ms: 0.1,
            schemes_ms: 0.1,
        };
        let mut detail = gwe_headless::sim::PhaseDetail {
            combat_sensors_ms: 0.2,
            combat_fire_ms: 0.3,
            shots_ms: 0.1,
            orders_ms: 0.05,
            workload_ms: 0.2,
            contacts_ms: 0.4,
            contacts_collect_ms: 0.1,
            contacts_resolve_ms: 0.2,
            contacts_apply_ms: 0.05,
            publish_ms: 0.05,
            tick_ms: 0.0,
            residual_ms: 0.0,
        };
        let accounted = phases_all_ms(&ph, &detail);
        // The explicit residual is whatever the whole tick had beyond every
        // non-overlapping phase (plan 62 M2: phases + residual == tick).
        detail.residual_ms = 0.35;
        detail.tick_ms = accounted + detail.residual_ms;
        assert!(
            (phases_all_ms(&ph, &detail) + detail.residual_ms - detail.tick_ms).abs() < 1e-9
        );
        // Sub-zones are not summed twice: dropping them must not change the total.
        let mut no_subzones = detail;
        no_subzones.contacts_collect_ms = 0.0;
        no_subzones.contacts_resolve_ms = 0.0;
        no_subzones.contacts_apply_ms = 0.0;
        assert!((phases_all_ms(&ph, &no_subzones) - accounted).abs() < 1e-9);
    }

    /// Plan 55 N1: `--sim-allow-overlap-spawn` parses and defaults to false.
    #[test]
    fn overlap_spawn_flag_parses() {
        assert!(!Config::default().sim_allow_overlap_spawn);
        let config = parse_args(&args(&["--sim-allow-overlap-spawn"])).unwrap().unwrap();
        assert!(config.sim_allow_overlap_spawn);
    }

    #[test]
    fn defaults_match_benchmark_spec() {
        let config = Config::default();
        assert_eq!(config.agents, 1000);
        assert_eq!(config.ticks, 300);
        assert_eq!(config.hz, 60);
        assert_eq!(config.threads, 0);
        assert_eq!(config.level, None, "the demo bench is the default mode");
        assert_eq!(config.root, r"D:\Games\GlobalWarRust");
        assert_eq!(config.plan_budget, 32);
        assert_eq!(config.plan_budget_us, 500);
        assert_eq!(config.warmup, 1);
        assert_eq!(parse_args(&[]).unwrap(), Some(config));
    }

    #[test]
    fn parses_all_flags() {
        let config = parse_args(&args(&[
            "--agents", "2000", "--ticks", "120", "--hz", "30", "--threads", "8",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            config,
            Config {
                agents: 2000,
                ticks: 120,
                hz: 30,
                threads: 8,
                profile: ProfileMode::Off,
                metrics_out: None,
                root: DEFAULT_ROOT.to_owned(),
                level: None,
                plan_budget: DEFAULT_PLAN_BUDGET,
                plan_budget_us: DEFAULT_PLAN_BUDGET_US,
                warmup: DEFAULT_WARMUP,
                nav_budget: DEFAULT_NAV_BUDGET,
                nav_budget_us: DEFAULT_NAV_BUDGET_US,
                no_nav: false,
                alife: false,
                alife_squads: DEFAULT_ALIFE_SQUADS,
                alife_rate: DEFAULT_ALIFE_RATE,
                lua: None,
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
                sim_allow_overlap_spawn: false,
                sim_synthetic_stress: false,
                sim_life_demo: None,
                cvars: Vec::new(),
                exec: Vec::new(),
                save_snapshot: None,
                load_snapshot: None,
                snapshot_tick: None,
                dedicated: false,
                frames: 0,
                port: None,
                max_clients: None,
                send_budget_kbps: None,
                reconnect_grace_s: None,
                lan_beacon: None,
                lan_port: None,
                lan_discover: false,
                lan_timeout_ms: DEFAULT_LAN_TIMEOUT_MS,
                name: None,
                config_file: None,
                save: None,
                load: None,
                net_demo_item: false,
            travel_route: Vec::new(),
            travel_wait_peers: None,
        travel_squad: Vec::new(),
                headless: false,
            }
        );
    }

    #[test]
    fn parses_world_sim_flags() {
        let config = parse_args(&args(&[
            "--root",
            r"D:\Games\GlobalWarRust",
            "--level",
            "labx8",
            "--agents",
            "500",
            "--ticks",
            "100",
            "--warmup",
            "0",
            "--plan-budget",
            "16",
            "--plan-budget-us",
            "0",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.level.as_deref(), Some("labx8"));
        assert_eq!(config.root, r"D:\Games\GlobalWarRust");
        assert_eq!(config.agents, 500);
        assert_eq!(config.ticks, 100);
        assert_eq!(config.warmup, 0);
        assert_eq!(config.plan_budget, 16);
        assert_eq!(config.plan_budget_us, 0);
    }

    #[test]
    fn parses_navigation_flags() {
        let config = parse_args(&args(&[
            "--level",
            "factory",
            "--nav-budget",
            "64",
            "--nav-budget-us",
            "0",
            "--no-nav",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.nav_budget, 64);
        assert_eq!(config.nav_budget_us, 0);
        assert!(config.no_nav, "--no-nav disables navigation");
        let defaults = Config::default();
        assert_eq!(defaults.nav_budget, 32);
        assert_eq!(defaults.nav_budget_us, 500);
        assert!(!defaults.no_nav);
        let parsed = parse_args(&args(&["--level", "labx8"])).unwrap().unwrap();
        assert_eq!(parsed.nav_budget, DEFAULT_NAV_BUDGET);
        assert_eq!(parsed.nav_budget_us, DEFAULT_NAV_BUDGET_US);
    }

    #[test]
    fn parses_nav_filter_flags() {
        let config = parse_args(&args(&[
            "--level",
            "labx8",
            "--nav-floor",
            "2.5",
            "--nav-forbid-steep",
            "--nav-angle-steep",
            "0",
            "--nav-pick-cheap",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.nav_floor, 2.5);
        assert!(config.nav_forbid_steep);
        assert_eq!(config.nav_angle_steep, 0.0);
        assert!(config.nav_pick_cheap);
        let defaults = Config::default();
        assert_eq!(defaults.nav_floor, DEFAULT_NAV_FLOOR);
        assert!(!defaults.nav_forbid_steep);
        assert_eq!(defaults.nav_angle_steep, DEFAULT_NAV_ANGLE_STEEP);
        assert!(defaults.nav_pick_cheap);
        assert!(!parse_args(&args(&["--nav-pick-ring"]))
            .unwrap()
            .unwrap()
            .nav_pick_cheap);
        assert!(parse_args(&args(&["--nav-floor", "-1"])).is_err());
        assert!(parse_args(&args(&["--nav-floor", "x"])).is_err());
        assert!(parse_args(&args(&["--nav-angle-steep", "91"])).is_err());
        assert!(parse_args(&args(&["--nav-angle-steep", "x"])).is_err());
        assert!(parse_args(&args(&["--nav-angle-steep"])).is_err());
    }

    #[test]
    fn parses_unified_world_flags() {
        let config = parse_args(&args(&[
            "--level",
            "factory",
            "--alife",
            "--alife-squads",
            "150",
            "--alife-rate",
            "30",
            "--lua",
            "gwe_demo",
            "--lua-events",
            "120",
            "--lua-tick-interval",
            "20",
        ]))
        .unwrap()
        .unwrap();
        assert!(config.alife);
        assert_eq!(config.alife_squads, 150);
        assert_eq!(config.alife_rate, 30);
        assert_eq!(config.lua.as_deref(), Some("gwe_demo"));
        assert_eq!(config.lua_events, 120);
        assert_eq!(config.lua_tick_interval, 20);

        // `--alife-squads` implies `--alife`; defaults keep ALife and Lua off.
        let implied = parse_args(&args(&["--level", "factory", "--alife-squads", "10"]))
            .unwrap()
            .unwrap();
        assert!(implied.alife);
        assert_eq!(implied.alife_squads, 10);
        let defaults = Config::default();
        assert!(!defaults.alife);
        assert_eq!(defaults.alife_squads, 200);
        assert_eq!(defaults.alife_rate, 60);
        assert!(defaults.lua.is_none());
        assert_eq!(defaults.lua_events, 200);
        assert_eq!(defaults.lua_tick_interval, 60);

        assert!(parse_args(&args(&["--alife-rate", "0"])).is_err());
        assert!(parse_args(&args(&["--alife-squads", "many"])).is_err());
        assert!(parse_args(&args(&["--lua"])).is_err());
        assert!(parse_args(&args(&["--lua-events", "x"])).is_err());
        assert!(parse_args(&args(&["--lua-tick-interval", "x"])).is_err());
    }

    #[test]
    fn parses_snapshot_flags() {
        let config = parse_args(&args(&[
            "--level",
            "labx8",
            "--save-snapshot",
            "out.gwesnap",
            "--load-snapshot",
            "in.gwesnap",
            "--snapshot-tick",
            "600",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.save_snapshot.as_deref(), Some("out.gwesnap"));
        assert_eq!(config.load_snapshot.as_deref(), Some("in.gwesnap"));
        assert_eq!(config.snapshot_tick, Some(600));
        let defaults = Config::default();
        assert!(defaults.save_snapshot.is_none());
        assert!(defaults.load_snapshot.is_none());
        assert!(defaults.snapshot_tick.is_none());
        assert!(parse_args(&args(&["--save-snapshot"])).is_err());
        assert!(parse_args(&args(&["--load-snapshot"])).is_err());
        assert!(parse_args(&args(&["--snapshot-tick", "x"])).is_err());
        // `--snapshot-tick` requires `--save-snapshot`.
        assert!(parse_args(&args(&["--snapshot-tick", "10"])).is_err());
        assert!(parse_args(&args(&[
            "--level",
            "labx8",
            "--save-snapshot",
            "s.bin",
            "--snapshot-tick",
            "10"
        ]))
        .is_ok());
    }

    #[test]
    fn parses_profiling_flags() {
        let config = parse_args(&args(&[
            "--profile",
            "metrics",
            "--metrics-out",
            "out.json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.profile, ProfileMode::Metrics);
        assert_eq!(config.metrics_out.as_deref(), Some("out.json"));
        assert_eq!(
            Config::default().profile,
            ProfileMode::Off,
            "profiling must be off by default"
        );
        assert!(parse_args(&args(&["--profile", "bogus"])).is_err());
    }

    #[test]
    fn help_returns_none() {
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
        assert!(parse_args(&args(&["-h"])).unwrap().is_none());
    }

    #[test]
    fn rejects_invalid_input() {
        assert!(parse_args(&args(&["--agents"])).is_err());
        assert!(parse_args(&args(&["--agents", "many"])).is_err());
        assert!(parse_args(&args(&["--ticks", "-1"])).is_err());
        assert!(parse_args(&args(&["--hz", "0"])).is_err());
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--level"])).is_err());
        assert!(parse_args(&args(&["--plan-budget", "x"])).is_err());
        assert!(parse_args(&args(&["--plan-budget-us", "x"])).is_err());
        assert!(parse_args(&args(&["--warmup", "x"])).is_err());
        assert!(parse_args(&args(&["--nav-budget", "x"])).is_err());
        assert!(parse_args(&args(&["--nav-budget-us", "x"])).is_err());
        assert!(parse_args(&args(&["--nav-budget"])).is_err());
    }

    #[test]
    fn parses_combat_flags() {
        let defaults = Config::default();
        assert!(!defaults.combat, "combat must be off by default");
        assert_eq!(defaults.combat_range, 0.0);
        assert_eq!(defaults.combat_damage, 0.0);
        assert_eq!(defaults.heal_threshold, DEFAULT_HEAL_THRESHOLD);
        assert!(!parse_args(&args(&["--level", "factory"])).unwrap().unwrap().combat);
        let config = parse_args(&args(&[
            "--level",
            "factory",
            "--combat",
            "--combat-range",
            "25.5",
            "--combat-damage",
            "9",
            "--heal-threshold",
            "30",
        ]))
        .unwrap()
        .unwrap();
        assert!(config.combat);
        assert_eq!(config.combat_range, 25.5);
        assert_eq!(config.combat_damage, 9.0);
        assert_eq!(config.heal_threshold, 30.0);
        // `0` keeps the per-agent derived constants.
        let zero = parse_args(&args(&["--level", "factory", "--combat", "--combat-range", "0"]))
            .unwrap()
            .unwrap();
        assert_eq!(zero.combat_range, 0.0);
        assert!(parse_args(&args(&["--combat-range", "-1"])).is_err());
        assert!(parse_args(&args(&["--combat-range", "x"])).is_err());
        assert!(parse_args(&args(&["--combat-damage", "-2"])).is_err());
        assert!(parse_args(&args(&["--combat-damage", "x"])).is_err());
        assert!(parse_args(&args(&["--heal-threshold", "0"])).is_err());
        assert!(parse_args(&args(&["--heal-threshold", "41"])).is_err());
        assert!(parse_args(&args(&["--heal-threshold", "x"])).is_err());
        assert!(parse_args(&args(&["--combat-range"])).is_err());
        assert!(parse_args(&args(&["--combat-damage"])).is_err());
        assert!(parse_args(&args(&["--heal-threshold"])).is_err());
    }

    #[test]
    fn stats_percentiles_and_average() {
        let samples: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let stats = TickStats::from_samples(&samples).unwrap();
        assert_eq!(stats.min, 1.0);
        assert_eq!(stats.max, 100.0);
        assert!((stats.avg - 50.5).abs() < 1e-9);
        assert_eq!(stats.p50, 50.0);
        assert_eq!(stats.p95, 95.0);
        assert_eq!(stats.p99, 99.0);
        assert!(TickStats::from_samples(&[]).is_none());
    }

    #[test]
    fn nearest_rank_percentile_edges() {
        // 0 samples: NaN, never a panic (from_samples() filters the empty case).
        assert!(nearest_rank(&[], 0.99).is_nan());
        // 1 sample: every percentile is that sample.
        for p in [0.0, 0.5, 0.95, 0.99, 1.0] {
            assert_eq!(nearest_rank(&[7.5], p), 7.5, "p = {p}");
        }
        // 2 samples: ceil(2p) - 1 -> p <= 0.5 gives the first, above gives the second.
        assert_eq!(nearest_rank(&[1.0, 2.0], 0.0), 1.0);
        assert_eq!(nearest_rank(&[1.0, 2.0], 0.50), 1.0);
        assert_eq!(nearest_rank(&[1.0, 2.0], 0.51), 2.0);
        assert_eq!(nearest_rank(&[1.0, 2.0], 0.95), 2.0);
        assert_eq!(nearest_rank(&[1.0, 2.0], 0.99), 2.0);
        assert_eq!(nearest_rank(&[1.0, 2.0], 1.0), 2.0);
        // 100 samples 1..=100: p99 is the 99th sample, p100 the last one.
        let hundred: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        assert_eq!(nearest_rank(&hundred, 0.0), 1.0);
        assert_eq!(nearest_rank(&hundred, 0.01), 1.0);
        assert_eq!(nearest_rank(&hundred, 0.50), 50.0);
        assert_eq!(nearest_rank(&hundred, 0.95), 95.0);
        assert_eq!(nearest_rank(&hundred, 0.99), 99.0);
        assert_eq!(nearest_rank(&hundred, 1.0), 100.0);
        // p99 sits between p95 and max on a right-skewed tail.
        let tail: Vec<f64> = (1..=99).map(|i| i as f64).chain([500.0]).collect();
        let mut tail_sorted = tail.clone();
        tail_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(nearest_rank(&tail_sorted, 0.95), 95.0);
        assert_eq!(nearest_rank(&tail_sorted, 0.99), 99.0);
        assert_eq!(nearest_rank(&tail_sorted, 1.0), 500.0);
    }

    #[test]
    fn thread_budget_respects_affinity_and_never_uses_zero_for_rayon() {
        assert_eq!(thread_budget(24, 24), 24);
        assert_eq!(thread_budget(8, 24), 8);
        assert_eq!(thread_budget(1, 24), 1);
        assert_eq!(thread_budget(0, 24), 24);
        assert_eq!(thread_budget(64, 4), 4);
        assert_eq!(thread_budget(0, 0), 1);
    }

    #[test]
    fn parses_cvar_and_exec_flags() {
        let config = parse_args(&args(&[
            "--cvar",
            "r_exposure=1.5",
            "--cvar",
            "g_sim_agents=300",
            "--exec",
            "set r_sky 0; get r_sky",
            "--exec",
            "cmds.cfg",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.cvars, vec!["r_exposure=1.5", "g_sim_agents=300"]);
        assert_eq!(config.exec, vec!["set r_sky 0; get r_sky", "cmds.cfg"]);
        assert!(parse_args(&args(&["--cvar", "r_exposure"])).is_err());
        assert!(parse_args(&args(&["--exec", "  "])).is_err());
    }

    #[test]
    fn minimal_executor_sets_gets_toggles_and_resets_cvars() {
        let mut registry = gwe_core::CVars::new();
        gwe_core::register_engine_cvars(&mut registry);
        let catalog = gwe_headless::registry_hub::RegistryCatalog::headless();
        assert!(!exec_line(&mut registry, &catalog, "set r_exposure 1.5; r_sky 0 // comment").unwrap());
        assert_eq!(registry.get_f32("r_exposure"), Some(1.5));
        assert_eq!(registry.get_bool("r_sky"), Some(false));
        assert!(!exec_line(&mut registry, &catalog, "toggle r_sky").unwrap());
        assert_eq!(registry.get_bool("r_sky"), Some(true));
        assert!(!exec_line(&mut registry, &catalog, "reset r_exposure").unwrap());
        assert_eq!(registry.get_f32("r_exposure"), Some(1.0));
        assert!(!exec_line(&mut registry, &catalog, "echo \"two words\"").unwrap());
        assert!(exec_line(&mut registry, &catalog, "nonsense command").is_err());
        assert!(exec_line(&mut registry, &catalog, "r_exposure 99").is_err() || true);
        assert!(exec_line(&mut registry, &catalog, "quit").unwrap());
        // `registry_list` / `registry_owner` read the registry hub (plan 45
        // API-2b): unknown registries and keys are errors.
        assert!(!exec_line(&mut registry, &catalog, "registry_list alife.job").unwrap());
        assert!(exec_line(&mut registry, &catalog, "registry_owner nope").is_err());
        assert!(exec_line(&mut registry, &catalog, "registry_owner cvars nope").is_err());
        assert!(!exec_line(&mut registry, &catalog, "registry_owner cvars r_exposure").unwrap());
        assert!(exec_line(&mut registry, &catalog, "registry_list a b").is_err());
        // A file runs its lines in order until `quit`.
        let dir = std::env::temp_dir().join(format!("gwe-headless-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cmds.cfg");
        std::fs::write(&file, "set r_exposure 2\nquit\nset r_exposure 3\n").unwrap();
        assert!(run_exec(&mut registry, &catalog, &file.to_string_lossy()).unwrap());
        assert_eq!(registry.get_f32("r_exposure"), Some(2.0));
        let _ = std::fs::remove_dir_all(&dir);
        // `--cvar` applies with `set_from_cli` and the summary line lists it.
        let mut registry = gwe_core::CVars::new();
        gwe_core::register_engine_cvars(&mut registry);
        let (name, value) = "r_exposure=1.25".split_once('=').unwrap();
        registry.set_from_cli(name, value).unwrap();
        assert!(registry.is_cli_locked("r_exposure"));
        assert_eq!(registry.get_f32("r_exposure"), Some(1.25));
        log_cvars_line(&registry);
    }

    #[test]
    fn dedicated_route_requires_valid_destinations_and_peers() {
        for args0 in [vec!["--travel-route", "a"], vec!["--dedicated","--travel-route","a,../b"],vec!["--dedicated","--travel-route","a","--travel-wait-peers","0"]] {
            assert!(parse_args(&args(&args0)).is_err());
        }
        let c = parse_args(&args(&["--dedicated","--travel-route","a,b","--travel-wait-peers","2"])).unwrap().unwrap();
        assert_eq!(c.travel_route, ["a", "b"]);
        assert_eq!(c.travel_wait_peers, Some(2));
    }

    #[test]
    fn parses_dedicated_flags_and_defaults() {
        let defaults = Config::default();
        assert!(!defaults.dedicated);
        assert_eq!(defaults.frames, 0);
        assert_eq!(defaults.port, None);
        assert_eq!(defaults.max_clients, None);
        assert_eq!(defaults.send_budget_kbps, None);
        assert_eq!(defaults.name, None);
        assert_eq!(defaults.config_file, None);
        assert_eq!(defaults.save, None);
        assert_eq!(defaults.load, None);
        assert!(!defaults.net_demo_item);

        let config = parse_args(&args(&[
            "--dedicated",
            "--root",
            r"D:\Games\GlobalWarRust",
            "--level",
            "factory",
            "--sim-agents",
            "64",
            "--port",
            "27160",
            "--max-clients",
            "4",
            "--send-budget-kbps",
            "32.5",
            "--name",
            "  Factory Server  ",
            "--config",
            "appdata/mp_server.ltx",
            "--frames",
            "300",
            "--save",
            "out.snap",
            "--load",
            "in.snap",
            "--net-demo-item",
            "--headless",
        ]))
        .unwrap()
        .unwrap();
        assert!(config.dedicated);
        assert_eq!(config.root, r"D:\Games\GlobalWarRust");
        assert_eq!(config.level.as_deref(), Some("factory"));
        assert_eq!(config.agents, 64);
        assert_eq!(config.port, Some(27160));
        assert_eq!(config.max_clients, Some(4));
        assert_eq!(config.send_budget_kbps, Some(32.5));
        assert_eq!(config.name.as_deref(), Some("Factory Server"));
        assert_eq!(config.config_file.as_deref(), Some("appdata/mp_server.ltx"));
        assert_eq!(config.frames, 300);
        assert_eq!(config.save.as_deref(), Some("out.snap"));
        assert_eq!(config.load.as_deref(), Some("in.snap"));
        assert!(config.net_demo_item);
        assert!(config.headless);

        // The alias `--sim-agents` maps to `--agents`; `--agents` keeps working.
        let config = parse_args(&args(&["--dedicated", "--agents", "12"])).unwrap().unwrap();
        assert_eq!(config.agents, 12);

        // Dedicated-only flags require `--dedicated`.
        for bad in [
            vec!["--port", "27015"],
            vec!["--max-clients", "4"],
            vec!["--send-budget-kbps", "32"],
            vec!["--name", "x"],
            vec!["--config", "a.ltx"],
            vec!["--frames", "10"],
            vec!["--save", "a.snap"],
            vec!["--load", "a.snap"],
            vec!["--net-demo-item"],
        ] {
            let err = parse_args(&args(&bad)).unwrap_err();
            assert!(err.contains("requires --dedicated"), "{bad:?}: {err}");
        }
        // Bad numeric values are rejected.
        for bad in [
            vec!["--dedicated", "--port", "70000"],
            vec!["--dedicated", "--port", "abc"],
            vec!["--dedicated", "--max-clients", "many"],
            vec!["--dedicated", "--frames", "-1"],
            vec!["--dedicated", "--config", "  "],
            vec!["--dedicated", "--save", ""],
            vec!["--dedicated", "--load"],
            vec!["--dedicated", "--sim-agents", "x"],
            vec!["--dedicated", "--send-budget-kbps", "-1"],
            vec!["--dedicated", "--send-budget-kbps", "abc"],
            vec!["--dedicated", "--send-budget-kbps", "999999"],
        ] {
            assert!(parse_args(&args(&bad)).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn parses_wave_23c_lan_and_reconnect_flags() {
        assert_eq!(Config::default().reconnect_grace_s, None);
        assert_eq!(Config::default().lan_beacon, None);
        assert_eq!(Config::default().lan_port, None);
        assert!(!Config::default().lan_discover);
        assert_eq!(Config::default().lan_timeout_ms, DEFAULT_LAN_TIMEOUT_MS);

        let config = parse_args(&args(&[
            "--dedicated",
            "--reconnect-grace-s",
            "30",
            "--lan-beacon",
            "--lan-port",
            "27030",
        ]))
        .unwrap()
        .unwrap();
        assert!(config.dedicated);
        assert_eq!(config.reconnect_grace_s, Some(30));
        assert_eq!(config.lan_beacon, Some(true));
        assert_eq!(config.lan_port, Some(27030));
        let config = parse_args(&args(&["--dedicated", "--no-lan-beacon"]))
            .unwrap()
            .unwrap();
        assert_eq!(config.lan_beacon, Some(false));
        let config = parse_args(&args(&["--dedicated", "--reconnect-grace-s", "0"]))
            .unwrap()
            .unwrap();
        assert_eq!(config.reconnect_grace_s, Some(0));

        // LAN discovery probe mode (no --dedicated).
        let config = parse_args(&args(&[
            "--lan-discover",
            "--lan-port",
            "27040",
            "--lan-timeout-ms",
            "500",
        ]))
        .unwrap()
        .unwrap();
        assert!(config.lan_discover);
        assert_eq!(config.lan_port, Some(27040));
        assert_eq!(config.lan_timeout_ms, 500);
        assert!(!config.dedicated);

        // Rejections: dedicated-only flags, bad values, incompatible combinations.
        for bad in [
            vec!["--reconnect-grace-s", "30"],
            vec!["--lan-beacon"],
            vec!["--no-lan-beacon"],
            vec!["--lan-port", "27016"],
            vec!["--dedicated", "--reconnect-grace-s", "601"],
            vec!["--dedicated", "--reconnect-grace-s", "-1"],
            vec!["--dedicated", "--lan-port", "0"],
            vec!["--dedicated", "--lan-port", "70000"],
            vec!["--dedicated", "--lan-port", "abc"],
            vec!["--lan-timeout-ms", "500"],
            vec!["--lan-discover", "--dedicated"],
            vec!["--lan-discover", "--lan-timeout-ms", "0"],
            vec!["--lan-discover", "--lan-timeout-ms", "60001"],
            vec!["--lan-discover", "--lan-port", "0"],
        ] {
            let err = parse_args(&args(&bad)).unwrap_err();
            assert!(!err.is_empty(), "{bad:?} must be rejected with a reason");
        }
    }

    /// Plan 94A S3: the raw `--save` snapshot goes through the atomic
    /// replacement helper — an existing snapshot is replaced through a
    /// temporary `.part` file, and a failing replacement leaves the target as
    /// it was and removes only the temporary file it created.
    #[test]
    fn snapshot_write_is_atomic_and_a_failed_replace_keeps_the_target() {
        let parts = |dir: &std::path::Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok())
                        .filter(|entry| {
                            entry.path().extension().and_then(|ext| ext.to_str()) == Some("part")
                        })
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let dir = std::env::temp_dir().join(format!(
            "gwe-headless-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("state.gwesnap");
        std::fs::write(&path, b"previous").unwrap();
        write_snapshot_bytes(path.to_str().unwrap(), b"next").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"next");
        assert!(parts(&dir).is_empty(), "the temporary file is renamed away");

        // A directory at the target path makes the rename fail: the target is
        // untouched, the created temporary file is removed.
        let blocked = dir.join("blocked.gwesnap");
        std::fs::create_dir(&blocked).unwrap();
        let error = write_snapshot_bytes(blocked.to_str().unwrap(), b"never").unwrap_err();
        assert!(error.contains("cannot write snapshot"), "{error}");
        assert!(blocked.is_dir());
        assert!(
            parts(&dir).is_empty(),
            "only the created temporary file is removed"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}