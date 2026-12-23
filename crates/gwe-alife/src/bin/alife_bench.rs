//! ALife benchmark over real GlobalWar / X-Ray data.
//!
//! Usage:
//!   alife_bench [--root DIR] [--level NAME] [--squads N] [--ticks N]
//!               [--dt SECONDS] [--dwell SECONDS] [--speed MPS]
//!               [--online-radius METRES] [--seed N]
//!               [--profile off|metrics|tracy|all] [--metrics-out PATH]
//!
//! Loads the level dataset (`LevelDataset::load_timed`): `level.spawn`,
//! `level.game` patrol paths, smart terrain LTX configs, the game graph from
//! `all.spawn` chunk 4 and the squad templates; then builds an `AlifeWorld`
//! with the real smart terrains of the level, generates synthetic squads
//! (4..=8 members, factions sampled from `squad_descr`) and additional
//! synthetic terrains on the routing graph when the real terrains cannot hold
//! the requested squads; runs `--ticks` offline ticks of `tick(dt)` and
//! prints load statistics, tick time percentiles, simulation counters and the
//! `gwe-profiler` zone table / JSON when metrics are enabled.

use std::path::PathBuf;
use std::time::Instant;

use gwe_alife::{
    AlifeConfig, AlifeWorld, GraphSource, LevelDataset, SpawnFile, SquadSpec, TerrainSpec,
    ALL_SPAWN_PATH, DEFAULT_MAX_POPULATION,
};
use gwe_assets::AssetRoot;
use gwe_profiler::{ProfileConfig, ProfileMode};

struct Args {
    root: String,
    level: String,
    squads: usize,
    ticks: usize,
    dt: f64,
    dwell: f64,
    speed: f64,
    online_radius: f64,
    seed: u64,
    profile: ProfileMode,
    metrics_out: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            root: "D:\\Games\\GlobalWarRust".to_string(),
            level: "factory".to_string(),
            squads: 200,
            ticks: 300,
            dt: 1.0,
            dwell: 20.0,
            speed: 4.0,
            online_radius: 120.0,
            seed: 0x9E37_79B9_7F4A_7C15,
            profile: profile_from_env(),
            metrics_out: None,
        }
    }
}

fn profile_from_env() -> ProfileMode {
    match std::env::var("GWE_PROFILE") {
        Ok(v) if !v.trim().is_empty() => ProfileMode::parse(&v).unwrap_or(ProfileMode::Off),
        _ => ProfileMode::Off,
    }
}

const USAGE: &str = "alife_bench [--root DIR] [--level NAME] [--squads N] [--ticks N] \
                     [--dt SECONDS] [--dwell SECONDS] [--speed MPS] \
                     [--online-radius METRES] [--seed N] \
                     [--profile off|metrics|tracy|all] [--metrics-out PATH]";

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .unwrap_or_else(|| panic!("missing value for {flag}\n{USAGE}"))
        };
        match flag.as_str() {
            "--root" => args.root = value(),
            "--level" => args.level = value(),
            "--squads" => args.squads = value().parse().expect("--squads expects a number"),
            "--ticks" => args.ticks = value().parse().expect("--ticks expects a number"),
            "--dt" => args.dt = value().parse().expect("--dt expects a number"),
            "--dwell" => args.dwell = value().parse().expect("--dwell expects a number"),
            "--speed" => args.speed = value().parse().expect("--speed expects a number"),
            "--online-radius" => {
                args.online_radius = value().parse().expect("--online-radius expects a number")
            }
            "--seed" => args.seed = value().parse().expect("--seed expects a number"),
            "--profile" => {
                let v = value();
                args.profile = ProfileMode::parse(&v)
                    .unwrap_or_else(|| panic!("invalid --profile value '{v}' (off|metrics|tracy|all)"));
            }
            "--metrics-out" => args.metrics_out = Some(value()),
            "--help" | "-h" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => panic!("unknown argument {other}\n{USAGE}"),
        }
    }
    args
}

/// xorshift64: deterministic synthetic squad generation, independent of the
/// standard hasher.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() {
    let args = parse_args();
    gwe_profiler::init(ProfileConfig {
        mode: args.profile,
        ..ProfileConfig::default()
    });
    if let Err(e) = run(&args) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(args: &Args) -> gwe_alife::AlifeResult<()> {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let root_path = PathBuf::from(&args.root);
    let open_started = Instant::now();
    let assets = AssetRoot::open(&root_path)?;
    let open_ms = ms(open_started.elapsed());
    println!("== GWE ALife benchmark ==   (cpu parallelism available: {cpus})");
    println!(
        "root               : {} (resolved root {}, open {:.2} ms)",
        root_path.display(),
        assets.root_path().display(),
        open_ms
    );
    println!("level              : {}", args.level);
    if args.profile != ProfileMode::Off {
        println!(
            "profile            : mode={} tracy_feature={} metrics_out={}",
            args.profile.as_str(),
            gwe_profiler::tracy_feature(),
            args.metrics_out.as_deref().unwrap_or("-")
        );
    }

    // ---- Load --------------------------------------------------------------------
    let load_started = Instant::now();
    let (dataset, timings) = LevelDataset::load_timed(&assets, &args.level)?;
    let load_ms = ms(load_started.elapsed());
    println!(
        "load time          : {:.2} ms (level.spawn {:.2}, level.game {:.2}, smart {:.2}, game graph {:.2}, squad_descr {:.2})",
        load_ms,
        ms(timings.spawn),
        ms(timings.level_game),
        ms(timings.smart_terrains),
        ms(timings.game_graph),
        ms(timings.squads)
    );

    let global = &dataset.global_game_graph;
    let gl = &dataset.graph_load_info;
    println!(
        "game graph (global): all.spawn chunk 4 version {}, {} vertices, {} edges, {} levels, {} death points (skipped) | chunk {} B at offset {}, read {} B from disk",
        global.version(),
        global.vertex_count(),
        global.edge_count(),
        global.levels().len(),
        global.death_point_count(),
        gl.chunk_size,
        gl.chunk_offset,
        gl.bytes_read
    );
    match dataset.graph_source {
        GraphSource::GlobalLevel {
            level_id,
            global_vertices,
            global_edges,
            global_levels,
        } => println!(
            "level graph        : REAL subgraph, game graph level '{}' id {} (cross-level edges dropped): {} vertices, {} edges [global {}/{} over {} levels]",
            args.level,
            level_id,
            dataset.graph.vertex_count(),
            dataset.graph.edge_count(),
            global_vertices,
            global_edges,
            global_levels
        ),
        GraphSource::LocalGraphPoints { points, neighbors } => println!(
            "level graph        : level '{}' is NOT a level of the global game graph -> local graph over {} REAL graph_point spawn positions with SYNTHETIC kNN edges (k={}): {} vertices, {} edges",
            args.level,
            points,
            neighbors,
            dataset.graph.vertex_count(),
            dataset.graph.edge_count()
        ),
    }
    println!(
        "level.game         : {} patrol paths (way chunks, not a game graph)",
        dataset.patrol_paths.len()
    );
    println!(
        "level.spawn        : {} objects, {} distinct sections, {} smart_terrain, {} graph_point, {} warnings",
        dataset.spawn.objects.len(),
        dataset.spawn.distinct_sections(),
        dataset.spawn.count_section("smart_terrain"),
        dataset.spawn.count_section("graph_point"),
        dataset.spawn.warnings.len()
    );
    let positioned: Vec<_> = dataset.positioned_terrains().collect();
    let real_capacity: u32 = positioned
        .iter()
        .map(|d| d.capacity(DEFAULT_MAX_POPULATION))
        .sum();
    println!(
        "smart terrains     : config files {}, matched spawn positions {}, spawn-only {}, config-only {} -> {} usable ({} with config), total real capacity {} agents",
        dataset.terrain_stats.config_files,
        dataset.terrain_stats.matched_positions,
        dataset.terrain_stats.spawn_only,
        dataset.terrain_stats.config_only,
        positioned.len(),
        positioned.iter().filter(|d| d.has_config()).count(),
        real_capacity
    );
    println!(
        "squad templates    : {} sections, {} factions (from configs/misc/squad_descr.ltx; squads below are synthetic)",
        dataset.squad_defs.len(),
        dataset.squad_defs.factions.len()
    );

    // Global spawn inventory (informational; not needed for the level sim).
    let inv_started = Instant::now();
    let all_spawn_path = assets.find(ALL_SPAWN_PATH)?;
    let all_spawn = SpawnFile::load_all_spawn_file(&all_spawn_path)?;
    let inv_ms = ms(inv_started.elapsed());
    let hdr = all_spawn.header.as_ref().expect("all.spawn header parsed");
    println!(
        "all.spawn inventory: read+parse {:.2} ms | header version {}, declares {} objects / {} levels | parsed {} objects, {} sections, {} smart_terrain",
        inv_ms,
        hdr.version,
        hdr.object_count,
        hdr.level_count,
        all_spawn.objects.len(),
        all_spawn.distinct_sections(),
        all_spawn.count_section("smart_terrain")
    );

    // ---- Build world -------------------------------------------------------------
    let build_started = Instant::now();
    let level_id = dataset.routing_level_id();
    let n_vertices = dataset.graph.vertex_count();
    assert!(n_vertices > 0, "routing graph has no vertices");

    // Real smart terrains mapped onto the routing graph by nearest vertex.
    let mut terrain_specs: Vec<TerrainSpec> = Vec::new();
    let mut skipped_no_vertex = 0usize;
    for def in &dataset.smart_terrains {
        let Some(pos) = def.position else {
            continue;
        };
        let Some(vertex) = dataset.graph.nearest_vertex(pos, level_id) else {
            skipped_no_vertex += 1;
            continue;
        };
        terrain_specs.push(TerrainSpec {
            name: def.name.clone(),
            position: pos,
            vertex,
            capacity: def.capacity(DEFAULT_MAX_POPULATION),
            synthetic: false,
        });
    }
    let real_terrains = terrain_specs.len();
    let real_terrain_capacity = real_capacity_for(&terrain_specs);

    // Synthetic squads (the spawn contains no squads; member counts 4..=8 and
    // factions from the real squad templates).
    let mut rng = Rng(args.seed | 1);
    let factions: Vec<String> = if dataset.squad_defs.factions.is_empty() {
        vec!["stalker".to_string()]
    } else {
        dataset.squad_defs.factions.clone()
    };
    let mut squad_specs: Vec<SquadSpec> = Vec::with_capacity(args.squads);
    let mut total_agents = 0u32;
    for i in 0..args.squads {
        let member_count = 4 + (i as u32 % 5); // 4,5,6,7,8 -> avg 6
        let start_vertex = ((rng.next_u64() % n_vertices as u64) as u32).min(n_vertices as u32 - 1);
        let faction = factions[(i * 13 + 3) % factions.len()].clone();
        total_agents += member_count;
        squad_specs.push(SquadSpec {
            faction,
            member_count,
            start_vertex,
            speed: args.speed as f32,
        });
    }

    // Additional synthetic terrains on graph vertices when the real terrains
    // do not have enough capacity for the requested squads (target total
    // capacity ~ 1.2x the agents).
    const SYNTH_CAPACITY: u32 = 12;
    let needed_capacity = total_agents + total_agents / 5;
    let mut synthetic_terrains = 0usize;
    if needed_capacity > real_terrain_capacity {
        let deficit = needed_capacity - real_terrain_capacity;
        let count = (deficit + SYNTH_CAPACITY - 1) / SYNTH_CAPACITY;
        for i in 0..count as usize {
            let vertex = ((i * 37 + 11) % n_vertices) as u32;
            let position = dataset
                .graph
                .vertex(vertex)
                .map(|v| v.level_point)
                .unwrap_or([0.0; 3]);
            terrain_specs.push(TerrainSpec {
                name: format!("synth_{i:03}"),
                position,
                vertex,
                capacity: SYNTH_CAPACITY,
                synthetic: true,
            });
            synthetic_terrains += 1;
        }
    }

    let mut config = AlifeConfig::default();
    config.dwell_time = args.dwell as f32;
    config.idle_retry_time = 2.0;
    config.default_speed = args.speed as f32;
    config.online_radius = args.online_radius.max(0.0) as f32;
    config.path_capacity = n_vertices;
    let online_center = dataset
        .graph
        .level_bounds_center(level_id)
        .unwrap_or([0.0; 3]);
    let total_terrains = terrain_specs.len();
    let total_capacity: u32 = terrain_specs.iter().map(|t| t.capacity).sum();
    let squads_requested = args.squads;
    let ticks = args.ticks;
    let dt = args.dt;
    let mut world = AlifeWorld::new(dataset.graph, config);
    for spec in terrain_specs {
        world.add_terrain(spec);
    }
    for spec in squad_specs {
        world.add_squad(spec);
    }
    world.set_online_center(online_center);
    let build_ms = ms(build_started.elapsed());

    println!(
        "world build        : {:.2} ms | routing graph {} vertices / {} edges | terrains {} (real {}, synthetic {}; capacity {} agents) | squads {} ({} agents) | skipped terrains without graph vertex {}",
        build_ms,
        world.graph().vertex_count(),
        world.graph().edge_count(),
        total_terrains,
        real_terrains,
        synthetic_terrains,
        total_capacity,
        squads_requested,
        world.total_agents(),
        skipped_no_vertex
    );
    println!(
        "simulation         : {} ticks, dt = {} s (game time {} s), dwell {} s, speed {} m/s, online radius {} m, center ({:.1}, {:.1}, {:.1})",
        ticks,
        dt,
        ticks as f64 * dt,
        args.dwell,
        args.speed,
        args.online_radius,
        online_center[0],
        online_center[1],
        online_center[2]
    );

    // ---- Run ---------------------------------------------------------------------
    let mut times_ms: Vec<f64> = Vec::with_capacity(ticks);
    let loop_started = Instant::now();
    for _ in 0..ticks {
        let t = Instant::now();
        world.tick(dt as f32);
        times_ms.push(ms(t.elapsed()));
        gwe_profiler::frame_mark!();
    }
    let loop_ms = ms(loop_started.elapsed());
    let total_ms: f64 = times_ms.iter().sum();
    let avg_ms = if times_ms.is_empty() {
        0.0
    } else {
        total_ms / times_ms.len() as f64
    };
    let mut sorted = times_ms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p95 = percentile(&sorted, 0.95);
    let p50 = percentile(&sorted, 0.50);
    let max = sorted.last().copied().unwrap_or(0.0);
    let agents = world.total_agents().max(1) as f64;

    println!(
        "tick time          : avg {:.4} ms, p50 {:.4} ms, p95 {:.4} ms, max {:.4} ms | loop wall {:.3} ms | per 1000 agents: avg {:.4} ms",
        avg_ms,
        p50,
        p95,
        max,
        loop_ms,
        avg_ms / agents * 1000.0
    );

    let s = world.stats();
    println!(
        "movement           : movements_started {}, occupations (arrivals) {}, departures (dwell expiry) {}, target_searches {}, target_failures {}, unreachable {}",
        s.movements_started, s.occupations, s.departures, s.target_searches, s.target_failures, s.unreachable_targets
    );
    println!(
        "state (end)        : squads idle {} / moving {} / occupying {} | online {} / offline {} | agents online {} / offline {} | online updates {}, switches {}",
        s.squads_idle,
        s.squads_moving,
        s.squads_occupying,
        s.squads_online,
        s.squads_offline,
        s.agents_online,
        s.agents_offline,
        s.online_updates,
        s.online_switches
    );
    // Determinism / capacity sanity numbers of the final world state.
    let occupied_terrains = world
        .terrains()
        .iter()
        .filter(|t| t.occupants > 0)
        .count();
    let occupied_agents: u32 = world.terrains().iter().map(|t| t.occupants).sum();
    let reserved_agents: u32 = world.terrains().iter().map(|t| t.reserved).sum();
    let over_capacity = world
        .terrains()
        .iter()
        .filter(|t| t.occupants + t.reserved > t.capacity)
        .count();
    println!(
        "terrains (end)     : {} terrains occupied, {} agents present, {} agents in transit, {} over capacity",
        occupied_terrains, occupied_agents, reserved_agents, over_capacity
    );

    if args.profile.collects_metrics() {
        gwe_profiler::print_table();
        if let Some(path) = &args.metrics_out {
            match gwe_profiler::write_json(path) {
                Ok(()) => println!("profiler json      : {path}"),
                Err(e) => eprintln!("error: cannot write profiler json '{path}': {e}"),
            }
        }
    }
    Ok(())
}

fn real_capacity_for(specs: &[TerrainSpec]) -> u32 {
    specs.iter().map(|s| s.capacity).sum()
}
