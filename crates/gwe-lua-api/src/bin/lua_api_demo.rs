//! Demo / micro-benchmark for the GWE Lua API v0 (`gwe-lua-api`).
//!
//! Run in release for meaningful numbers:
//! `cargo run --release -p gwe-lua-api --bin lua_api_demo -- --ticks 300 --events 1000`
//!
//! What it does:
//! 1. Writes a demo mod (`gamedata/scripts/demo_mod/main.lua`) into a temporary
//!    VFS root under `%PI_SCRATCH_DIR%` (or takes `--mod-script <path>`; a
//!    file-system path is copied in, otherwise it is resolved as a VFS path in
//!    `--root`), opens [`LuaApi`] on it and loads the module from the VFS. If
//!    `--root` itself already contains `scripts/demo_mod/main.lua`, that root
//!    is used directly as the VFS root.
//! 2. Runs `--ticks` ticks: each tick builds a batch of `--events` typed events
//!    (`sim_tick` + `entity_moved` / `goal_reached` / `damage` over 1000
//!    entities), emits it, drains the VM (`--budget` events per dispatch or
//!    unlimited) and collects the commands Lua issued.
//! 3. Measures per-tick µs (avg / p50 / p95 / max) for batch build, emit,
//!    dispatch and command collection, plus events/s, deliveries/s, commands/s
//!    and the VM-side drain time reported by `DrainStats::elapsed`.
//! 4. Tests hot reload: a broken source must be rejected leaving the old module
//!    active, then a modified source must reload and change behaviour
//!    (`demo_mod.version` 1 → 2, target radius 3 → 5). Can be disabled with
//!    `--no-reload`.
//! 5. Runs a short loop through the `LuaApi::tick()` convenience API.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_lua_api::{
    DrainBudget, GweCommand, GweEvent, LuaApi, LuaApiConfig, LuaApiError, Vector,
};

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";
const MODULE_NAME: &str = "demo_mod";
const DEMO_VFS_PATH: &str = "scripts/demo_mod/main.lua";
const ENTITY_COUNT: u64 = 1000;

/// Built-in demo mod (Lua API v0). Uses `class`, `Vector`, `Entity`,
/// `gwe.on`, `gwe.entity_pos`, `gwe.command` and `gwe.log`.
const DEMO_MOD_V1: &str = r#"-- GWE Lua API v0 demo mod (built-in example).
-- Subscribes to goal_reached / damage / sim_tick, picks a new target on every
-- goal and sends commands back to the world via gwe.command.

local Target = class()

function Target:init(x, y, z)
    self.pos = Vector.new(x, y, z)
end

function Target:offset(dx, dz)
    return self.pos + Vector.new(dx, 0.0, dz)
end

local Seeker = class()

function Seeker:init(id)
    self.id = id
    self.entity = gwe.entity(id)
    self.goals = 0
    self.damage = 0.0
    self.ticks = 0
    self.at = gwe.entity_pos(id) or Vector.new(0.0, 0.0, 0.0)
end

function Seeker:on_goal(ev)
    self.goals = self.goals + 1
    local n = self.goals
    local angle = (n % 16) * (math.pi / 8)
    local target = Target.new(self.at.x, self.at.y, self.at.z):offset(
        math.cos(angle) * 3.0,
        math.sin(angle) * 3.0
    )
    local step = target - self.at
    if step:length() > 0.01 then
        gwe.command("move_to", self.entity, target.x, target.y, target.z, 1.5 + (n % 3) * 0.25)
    end
    if ev.text ~= "" and n % 5 == 0 then
        gwe.command("set_goal", self.entity, ev.text)
    end
    self.at = target
end

function Seeker:on_damage(ev)
    self.damage = self.damage + ev.number
    if self.damage >= 100.0 then
        gwe.command("log", "seeker " .. self.id .. " took heavy damage")
        gwe.command("set_timer", "retreat", 2.0, false)
        self.damage = 0.0
    end
end

function Seeker:on_tick(ev)
    self.ticks = self.ticks + 1
    self.last_tick = ev.int
end

local mod = { version = 1 }
local seekers = {}

local function seeker_for(id)
    local seeker = seekers[id]
    if not seeker then
        seeker = Seeker.new(id)
        seekers[id] = seeker
    end
    return seeker
end

function mod.on_load()
    gwe.on("goal_reached", function(ev)
        seeker_for(ev.subject):on_goal(ev)
    end)
    gwe.on("damage", function(ev)
        seeker_for(ev.subject):on_damage(ev)
    end)
    gwe.on("sim_tick", function(ev)
        mod.ticks = (mod.ticks or 0) + 1
        mod.last_tick = ev.int
        for _, seeker in pairs(seekers) do
            seeker:on_tick(ev)
        end
    end)
end

function mod.on_unload()
    seekers = {}
end

function mod.stats()
    local count = 0
    for _ in pairs(seekers) do
        count = count + 1
    end
    return { version = mod.version, ticks = mod.ticks or 0, seekers = count }
end

return mod
"#;

struct Args {
    root: PathBuf,
    ticks: u64,
    events: usize,
    budget_events: Option<usize>,
    mod_script: Option<PathBuf>,
    reload: bool,
}

fn print_help() {
    println!(
        "lua_api_demo - GWE Lua API v0 demo / micro-benchmark

USAGE:
  lua_api_demo [--root <dir>] [--ticks <n>] [--events <n>] [--budget <n>]
               [--mod-script <path>] [--no-reload]

OPTIONS:
  --root <dir>        game asset root (folder with gamedata/ or gamedata itself)
                      [default: {DEFAULT_ROOT}]
  --ticks <n>         number of simulated ticks [default: 300]
  --events <n>        events emitted per tick [default: 1000]
  --budget <n>        max events per drain (DrainBudget::with_max_events);
                      0/unset = unlimited
  --mod-script <path> Lua mod source: file-system path, or VFS path inside
                      --root; default = embedded demo mod
  --no-reload         skip the hot-reload check
  --help              show this help
"
    );
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        root: PathBuf::from(DEFAULT_ROOT),
        ticks: 300,
        events: 1000,
        budget_events: None,
        mod_script: None,
        reload: true,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let next_value = |iter: &mut std::iter::Skip<std::env::Args>, name: &str| -> Result<String, String> {
            iter.next()
                .ok_or_else(|| format!("{name} expects a value"))
        };
        match flag.as_str() {
            "--root" => args.root = PathBuf::from(next_value(&mut iter, "--root")?),
            "--ticks" => {
                let raw = next_value(&mut iter, "--ticks")?;
                args.ticks = raw
                    .parse()
                    .map_err(|_| format!("--ticks: invalid number `{raw}`"))?;
            }
            "--events" => {
                let raw = next_value(&mut iter, "--events")?;
                args.events = raw
                    .parse()
                    .map_err(|_| format!("--events: invalid number `{raw}`"))?;
            }
            "--budget" => {
                let raw = next_value(&mut iter, "--budget")?;
                let value: usize = raw
                    .parse()
                    .map_err(|_| format!("--budget: invalid number `{raw}`"))?;
                args.budget_events = if value == 0 { None } else { Some(value) };
            }
            "--mod-script" => {
                args.mod_script = Some(PathBuf::from(next_value(&mut iter, "--mod-script")?));
            }
            "--no-reload" => args.reload = false,
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument `{other}` (try --help)")),
        }
    }
    Ok(args)
}

fn fail(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::Other,
        message.into(),
    ))
}

fn short_error(error: &LuaApiError) -> String {
    let text = error.to_string();
    text.lines().next().unwrap_or("(no message)").to_owned()
}

/// Builds one tick of typed events: `sim_tick` first, then a deterministic mix
/// of `entity_moved` (60%), `goal_reached` (20%) and `damage` (20%).
fn build_tick_events(tick: u64, total: usize) -> Vec<GweEvent> {
    let mut events = Vec::with_capacity(total);
    if total == 0 {
        return events;
    }
    events.push(GweEvent::SimTick { tick });
    let goals = ["patrol", "hold", "loot"];
    for i in 0..total - 1 {
        let idx = i as u64;
        let entity = (idx * 7919 + tick * 31) % ENTITY_COUNT + 1;
        let pos = Vector::new(
            (entity % 64) as f32 + 0.25,
            (tick % 3) as f32 * 0.1,
            (entity / 64) as f32 + (tick % 5) as f32 * 0.1,
        );
        match (idx * 37 + tick * 13) % 10 {
            0..=5 => events.push(GweEvent::EntityMoved { entity, pos }),
            6..=7 => events.push(GweEvent::GoalReached {
                entity,
                goal: goals[((idx + tick) % 3) as usize].to_owned(),
                pos,
            }),
            _ => events.push(GweEvent::Damage {
                entity,
                amount: 5.0 + ((idx + tick) % 11) as f64,
            }),
        }
    }
    events
}

/// Modified source for the hot-reload check (version 2, target radius 5).
fn demo_mod_v2(v1: &str) -> String {
    v1.replace("version = 1", "version = 2")
        .replace("math.cos(angle) * 3.0", "math.cos(angle) * 5.0")
        .replace("math.sin(angle) * 3.0", "math.sin(angle) * 5.0")
}

/// Per-phase latency samples (ns per tick).
#[derive(Default)]
struct Samples {
    values: Vec<u64>,
}

impl Samples {
    fn push(&mut self, nanos: u64) {
        self.values.push(nanos);
    }

    fn report(&mut self, name: &str) {
        if self.values.is_empty() {
            println!("  {name:<16} (no samples)");
            return;
        }
        self.values.sort_unstable();
        let n = self.values.len();
        let avg = self.values.iter().map(|&v| v as f64).sum::<f64>() / n as f64 / 1000.0;
        let p50 = self.values[(n - 1) / 2] as f64 / 1000.0;
        let p95_index = (((n as f64) * 0.95).ceil() as usize).clamp(1, n) - 1;
        let p95 = self.values[p95_index] as f64 / 1000.0;
        let max = self.values[n - 1] as f64 / 1000.0;
        println!(
            "  {name:<16} avg {:>8.2}  p50 {:>8.2}  p95 {:>8.2}  max {:>8.2} µs",
            avg, p50, p95, max
        );
    }
}

fn run_reload_check(
    api: &LuaApi,
    mod_file: &Path,
    original_source: &str,
    builtin: bool,
) -> Result<(), Box<dyn Error>> {
    println!("-- hot reload check --");
    // 1) A broken source must be rejected and leave the old module active.
    fs::write(mod_file, "module broken = (")?;
    match api.reload_module_vfs(MODULE_NAME, DEMO_VFS_PATH) {
        Ok(report) => {
            return Err(fail(format!(
                "broken source unexpectedly reloaded: {report:?}"
            )))
        }
        Err(error) => {
            println!(
                "  broken source rejected, old module kept: {}",
                short_error(&error)
            );
        }
    }
    // 2) A valid modified source hot-reloads and changes behaviour.
    let updated = if builtin {
        demo_mod_v2(original_source)
    } else {
        format!("{original_source}\n-- hot-reloaded revision\n")
    };
    fs::write(mod_file, &updated)?;
    let started = Instant::now();
    let report = api.reload_module_vfs(MODULE_NAME, DEMO_VFS_PATH)?;
    let reload_us = started.elapsed().as_secs_f64() * 1e6;
    println!(
        "  reload ok in {reload_us:.1} µs: module={} reloaded={} unloaded={} loaded={}",
        report.module, report.reloaded, report.unloaded, report.loaded
    );
    if builtin {
        let version = api.eval("return demo_mod.version")?;
        println!("  demo_mod.version after reload = {version:?}");
        if version.as_i64() != Some(2) {
            return Err(fail("reloaded demo mod did not report version 2"));
        }
    }
    Ok(())
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    println!("== GWE Lua API v0 demo / benchmark ==");
    match AssetRoot::open(&args.root) {
        Ok(root) => println!(
            "game asset root: {} (gamedata: {})",
            args.root.display(),
            root.root_path().display()
        ),
        Err(error) => println!(
            "warning: --root {}: {error} (using the temporary VFS root for the mod)",
            args.root.display()
        ),
    }

    // ---- mod source ------------------------------------------------------
    let builtin = args.mod_script.is_none();
    let source = match &args.mod_script {
        Some(path) if path.exists() => fs::read_to_string(path)
            .map_err(|error| fail(format!("failed to read {}: {error}", path.display())))?,
        Some(path) => {
            let root = AssetRoot::open(&args.root)
                .map_err(|error| fail(format!("--root {}: {error}", args.root.display())))?;
            let virtual_path = path.to_string_lossy().replace('\\', "/");
            root.read_text(&virtual_path)
                .map_err(|error| fail(format!("--mod-script {virtual_path}: {error}")))?
        }
        None => DEMO_MOD_V1.to_owned(),
    };

    // ---- VFS root: use --root when it already has the demo mod, else temp -
    let mut temp_root = false;
    let mut vfs_root = args.root.clone();
    let mut mod_file: Option<PathBuf> = None;
    let root_has_mod = AssetRoot::open(&args.root)
        .map(|root| root.exists(DEMO_VFS_PATH))
        .unwrap_or(false);
    if !root_has_mod {
        let base = std::env::var_os("PI_SCRATCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("gwe-lua-api-demo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("gamedata").join(DEMO_VFS_PATH);
        fs::create_dir_all(file.parent().expect("parent dir"))?;
        fs::write(&file, &source)?;
        vfs_root = dir;
        mod_file = Some(file);
        temp_root = true;
    }
    println!("vfs root: {}", vfs_root.display());

    // ---- open API, load module ------------------------------------------
    let api = LuaApi::open(&vfs_root, LuaApiConfig::new())?;
    let capabilities = api.host().capabilities();
    println!(
        "vm: {} ({}) | sandbox standard | limits off (jit={})",
        capabilities.version, capabilities.backend, capabilities.jit
    );
    let load_started = Instant::now();
    api.load_module_vfs(MODULE_NAME, DEMO_VFS_PATH)?;
    println!(
        "module `{MODULE_NAME}` loaded from VFS `{DEMO_VFS_PATH}` in {:.1} µs",
        load_started.elapsed().as_secs_f64() * 1e6
    );

    // Initial world snapshot: 1000 entities.
    let world = api.world();
    for id in 1..=ENTITY_COUNT {
        world.set(
            id,
            format!("npc_{id}"),
            Vector::new((id % 64) as f32, 0.0, (id / 64) as f32),
        );
    }

    let budget = match args.budget_events {
        Some(max) => DrainBudget::UNLIMITED.with_max_events(max),
        None => DrainBudget::UNLIMITED,
    };
    let warmup = (args.ticks / 10).min(20);
    let reload_tick = if args.reload && args.ticks >= 10 {
        Some(args.ticks / 2)
    } else {
        None
    };
    if let Some(budget_events) = args.budget_events {
        println!("drain budget: {budget_events} events per dispatch");
    }

    // ---- main loop -------------------------------------------------------
    let mut build_samples = Samples::default();
    let mut emit_samples = Samples::default();
    let mut dispatch_samples = Samples::default();
    let mut command_samples = Samples::default();
    let mut total_samples = Samples::default();
    let mut command_kinds = [0u64; 4]; // move_to, set_goal, log, set_timer
    let mut sample_commands: Vec<GweCommand> = Vec::new();
    let mut total_events = 0u64;
    let mut total_deliveries = 0u64;
    let mut total_skipped = 0u64;
    let mut total_failed = 0u64;
    let mut total_commands = 0u64;
    let mut total_drain_ns = 0u64;
    let mut measured_deliveries = 0u64;
    let mut measured_commands = 0u64;
    let mut measured_events = 0u64;
    let mut measured_drained = 0u64;
    let mut measured_ticks = 0u64;
    let mut reload_done = false;

    let loop_started = Instant::now();
    for tick in 0..args.ticks {
        let started = Instant::now();
        let events = build_tick_events(tick, args.events);
        let build_ns = started.elapsed().as_nanos() as u64;

        let started = Instant::now();
        let emitted = api.emit_batch(events)?;
        let emit_ns = started.elapsed().as_nanos() as u64;

        let started = Instant::now();
        let drain = api.dispatch(budget)?;
        let dispatch_ns = started.elapsed().as_nanos() as u64;

        let started = Instant::now();
        let commands = api.take_commands();
        let commands_ns = started.elapsed().as_nanos() as u64;
        api.set_tick(tick);

        total_events += emitted as u64;
        total_deliveries += drain.deliveries;
        total_skipped += drain.skipped;
        total_failed += drain.failed;
        total_commands += commands.len() as u64;
        total_drain_ns += drain.elapsed.as_nanos() as u64;
        for command in &commands {
            match command {
                GweCommand::MoveTo { .. } => command_kinds[0] += 1,
                GweCommand::SetGoal { .. } => command_kinds[1] += 1,
                GweCommand::Log { .. } => command_kinds[2] += 1,
                GweCommand::SetTimer { .. } => command_kinds[3] += 1,
            }
            if sample_commands.len() < 3 {
                sample_commands.push(command.clone());
            }
        }
        if tick >= warmup {
            measured_ticks += 1;
            measured_events += emitted as u64;
            measured_drained += drain.events;
            measured_deliveries += drain.deliveries;
            measured_commands += commands.len() as u64;
            build_samples.push(build_ns);
            emit_samples.push(emit_ns);
            dispatch_samples.push(dispatch_ns);
            command_samples.push(commands_ns);
            total_samples.push(build_ns + emit_ns + dispatch_ns + commands_ns);
        }
        if !reload_done && reload_tick == Some(tick) {
            reload_done = true;
            let file = mod_file
                .as_deref()
                .ok_or_else(|| fail("reload requested but the VFS root is not writable"))?;
            run_reload_check(&api, file, &source, builtin)?;
            println!("-- continuing benchmark (reloaded module) --");
        }
    }
    let loop_wall = loop_started.elapsed();

    if args.reload && !reload_done {
        let file = mod_file
            .as_deref()
            .ok_or_else(|| fail("reload requested but the VFS root is not writable"))?;
        run_reload_check(&api, file, &source, builtin)?;
    }

    // ---- verification + Lua-side stats -----------------------------------
    if total_deliveries == 0 || total_commands == 0 {
        return Err(fail(format!(
            "demo mod was not exercised: deliveries={total_deliveries}, commands={total_commands}"
        )));
    }
    if total_failed > 0 {
        return Err(fail(format!(
            "{total_failed} Lua handler invocations failed"
        )));
    }
    let lua_stats = api.eval(
        "if demo_mod and demo_mod.stats then return demo_mod.stats() else return nil end",
    )?;
    println!();
    println!("lua module stats after run: {lua_stats:?}");

    // ---- LuaApi::tick() convenience loop ---------------------------------
    let quick_ticks = 20u64;
    let started = Instant::now();
    let mut quick_commands = 0usize;
    for k in 0..quick_ticks {
        let tick = args.ticks + k;
        api.emit_batch(build_tick_events(tick, args.events))?;
        let report = api.tick(tick, budget)?;
        quick_commands += report.commands.len();
    }
    let quick_us = started.elapsed().as_secs_f64() * 1e6 / quick_ticks as f64;
    println!(
        "api.tick() loop: {quick_ticks} ticks, avg {quick_us:.1} µs/tick, commands={quick_commands} (includes event build)"
    );

    // ---- results ---------------------------------------------------------
    println!();
    println!(
        "== results: {} ticks × {} events/tick (warmup {} ticks) ==",
        args.ticks, args.events, warmup
    );
    println!("per-tick latency (µs):");
    build_samples.report("build events");
    emit_samples.report("emit_batch");
    dispatch_samples.report("dispatch");
    command_samples.report("take_commands");
    total_samples.report("tick total");

    let wall_secs = loop_wall.as_secs_f64().max(1e-9);
    let measured = measured_ticks.max(1) as f64;
    println!();
    println!(
        "sampled per tick: emitted {:.1}, drained {:.1}, deliveries {:.1}, scripts {:.1} | VM-side drain avg {:.2} µs",
        measured_events as f64 / measured,
        measured_drained as f64 / measured,
        measured_deliveries as f64 / measured,
        measured_commands as f64 / measured,
        total_drain_ns as f64 / args.ticks.max(1) as f64 / 1000.0
    );
    println!(
        "throughput: events {:.0}/s | Lua deliveries {:.0}/s | commands {:.0}/s | ticks {:.1}/s",
        total_events as f64 / wall_secs,
        total_deliveries as f64 / wall_secs,
        total_commands as f64 / wall_secs,
        args.ticks as f64 / wall_secs
    );
    println!(
        "commands by kind: move_to={} set_goal={} log={} set_timer={} total={} dropped={}",
        command_kinds[0],
        command_kinds[1],
        command_kinds[2],
        command_kinds[3],
        total_commands,
        api.commands_dropped()
    );
    println!("events: skipped={} failed={}", total_skipped, total_failed);
    println!("first commands: {sample_commands:?}");


    if temp_root {
        let _ = fs::remove_dir_all(&vfs_root);
    }
    api.shutdown()?;
    Ok(())
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(args) {
        eprintln!("lua_api_demo failed: {error}");
        std::process::exit(1);
    }
}
