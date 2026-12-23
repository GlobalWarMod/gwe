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

use std::process::ExitCode;
use std::time::Instant;

use gwe_core::logging;
use gwe_headless::sim::{SimConfig, WorldSim};
use gwe_profiler::ProfileMode;
use gwe_world::demo;
use gwe_world::init_task_pool;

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

#[derive(Clone, Debug, PartialEq, Eq)]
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
         \x20 --threads <T>       ECS worker threads, 0 = logical cores (default 0)\n\
         \x20 --warmup <W>        Unmeasured warm-up ticks (default {DEFAULT_WARMUP})\n\
         \x20 --profile <mode>    Profiling mode: off|metrics|tracy|all (default off)\n\
         \x20 --metrics-out <path> Write CPU zone metrics as JSON at the end\n\
         \x20 --root <path>       Asset root for --level (default {DEFAULT_ROOT})\n\
         \x20 --level <name>      Level name: enables the world-sim mode\n\
         \x20 --plan-budget <N>   World sim: max GOAP plans per tick, 0 = unlimited (default {DEFAULT_PLAN_BUDGET})\n\
         \x20 --plan-budget-us <U> World sim: planning time budget per tick in us, 0 = unlimited (default {DEFAULT_PLAN_BUDGET_US})\n\
         \x20 --nav-budget <N>    World sim: max navigation paths solved per tick, 0 = unlimited (default {DEFAULT_NAV_BUDGET})\n\
         \x20 --nav-budget-us <U> World sim: navigation A* time budget per tick in us, 0 = unlimited (default {DEFAULT_NAV_BUDGET_US})\n\
         \x20 --no-nav            World sim: disable level.ai navigation (straight-line goals, wave-4 behaviour)\n\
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
            "--no-nav" => {
                config.no_nav = true;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(config))
}

struct TickStats {
    min: f64,
    avg: f64,
    p50: f64,
    p95: f64,
    max: f64,
}

impl TickStats {
    fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let percentile = |p: f64| -> f64 {
            let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
            sorted[idx.min(sorted.len() - 1)]
        };
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            min: sorted[0],
            avg: sum / sorted.len() as f64,
            p50: percentile(0.50),
            p95: percentile(0.95),
            max: sorted[sorted.len() - 1],
        })
    }
}

fn run(config: &Config) -> ExitCode {
    gwe_profiler::init(gwe_profiler::ProfileConfig {
        mode: config.profile,
        ..gwe_profiler::ProfileConfig::default()
    });
    // Must happen before rayon's global pool is created (GOAP `plan_batch`).
    if config.threads > 0 {
        std::env::set_var("RAYON_NUM_THREADS", config.threads.to_string());
    }
    let pool_threads = init_task_pool(config.threads);
    if config.level.is_some() {
        run_world_sim(config, pool_threads)
    } else {
        run_demo_bench(config, pool_threads)
    }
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
        "tick time (ms): avg {:.3} | p50 {:.3} | p95 {:.3} | max {:.3} | min {:.3}",
        stats.avg, stats.p50, stats.p95, stats.max, stats.min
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

/// World-sim mode: real level physics + GOAP planning + a fixed 60 Hz tick.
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
    };
    let mut sim = match WorldSim::new(&sim_config) {
        Ok(sim) => sim,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let build = sim.build.clone();
    println!(
        "gwe-headless: world sim | level={} agents={} ticks={} @ {} Hz | plan budget {} plans / {} us per tick | nav budget {} paths / {} us per tick{} | {} ECS worker threads",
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
        "spawn    : agents={} walkable_points={} waypoints={}",
        build.spawned, build.walkable, build.waypoints
    );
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

    // Unmeasured warm-up ticks.
    for _ in 0..config.warmup {
        sim.tick();
    }
    gwe_profiler::frame_mark!();
    gwe_profiler::reset();
    sim.reset_stats();

    let mut samples = Vec::with_capacity(config.ticks);
    let total_start = Instant::now();
    for _ in 0..config.ticks {
        let tick_start = Instant::now();
        sim.tick();
        gwe_profiler::frame_mark!();
        samples.push(tick_start.elapsed().as_secs_f64() * 1e3);
    }
    let total = total_start.elapsed();
    let total_ms = total.as_secs_f64() * 1e3;
    let ticks = config.ticks.max(1) as f64;

    let Some(stats) = TickStats::from_samples(&samples) else {
        println!("tick time: n/a (0 measured ticks); total {total_ms:.2} ms");
        return ExitCode::SUCCESS;
    };
    let budget_ms = 1000.0 / config.hz as f64;
    println!(
        "tick time (ms): avg {:.3} | p50 {:.3} | p95 {:.3} | max {:.3} | min {:.3}",
        stats.avg, stats.p50, stats.p95, stats.max, stats.min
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
    println!(
        "phases (avg ms/tick): sensors {:.3} | planning {:.3} | nav_request {:.3} | nav_paths {:.3} | nav_follow {:.3} | moves {:.3} | move_batch {:.3} | world_step {:.3} | commit {:.3} | sum {:.3}",
        ph.sensors_ms,
        ph.planning_ms,
        ph.nav_request_ms,
        ph.nav_paths_ms,
        ph.nav_follow_ms,
        ph.moves_ms,
        ph.move_batch_ms,
        ph.world_step_ms,
        ph.commit_ms,
        ph.sensors_ms
            + ph.planning_ms
            + ph.nav_request_ms
            + ph.nav_paths_ms
            + ph.nav_follow_ms
            + ph.moves_ms
            + ph.move_batch_ms
            + ph.world_step_ms
            + ph.commit_ms
    );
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
        "agents: online {} | walking(last tick) {} | grounded {:.1}% | arrivals/tick {:.2} | stuck {} | reached>=1 goal {} | never reached a goal {}",
        sim.agent_count(),
        c.moving_last,
        grounded_pct,
        c.arrivals as f64 / ticks,
        c.stuck,
        sim.agent_count() - sim.agents_without_goal(),
        sim.agents_without_goal()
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
    report_metrics(config);
    ExitCode::SUCCESS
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
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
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
    fn stats_percentiles_and_average() {
        let samples: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let stats = TickStats::from_samples(&samples).unwrap();
        assert_eq!(stats.min, 1.0);
        assert_eq!(stats.max, 100.0);
        assert!((stats.avg - 50.5).abs() < 1e-9);
        assert_eq!(stats.p50, 50.0);
        assert_eq!(stats.p95, 95.0);
        assert!(TickStats::from_samples(&[]).is_none());
    }
}