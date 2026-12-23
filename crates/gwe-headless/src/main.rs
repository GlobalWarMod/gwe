//! Headless simulation runner and benchmark for the GWE core/jobs/world spike (S5).
//!
//! Spawns a demo world with `--agents` agents, runs `--ticks` fixed ticks at `--hz` and reports
//! per-tick simulation time (wall clock, no sleeping) plus a short summary.

use std::process::ExitCode;
use std::time::Instant;

use gwe_core::logging;
use gwe_profiler::ProfileMode;
use gwe_world::demo;
use gwe_world::init_task_pool;

/// Default number of simulated agents.
const DEFAULT_AGENTS: usize = 1000;
/// Default number of measured ticks.
const DEFAULT_TICKS: usize = 300;
/// Default tick rate.
const DEFAULT_HZ: u32 = 60;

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
        }
    }
}

fn usage() -> String {
    format!(
        "gwe-headless - headless GWE simulation benchmark\n\n\
         USAGE:\n  gwe-headless [OPTIONS]\n\n\
         OPTIONS:\n\
         \x20 --agents <N>        Number of simulated agents (default {DEFAULT_AGENTS})\n\
         \x20 --ticks <M>         Number of measured ticks (default {DEFAULT_TICKS})\n\
         \x20 --hz <H>            Simulation tick rate in Hz (default {DEFAULT_HZ})\n\
         \x20 --threads <T>       ECS worker threads, 0 = logical cores (default 0)\n\
         \x20 --profile <mode>    Profiling mode: off|metrics|tracy|all (default off)\n\
         \x20 --metrics-out <path> Write CPU zone metrics as JSON at the end\n\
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
            "--profile" => {
                let value = next_value(args, &mut index, "--profile")?;
                config.profile = ProfileMode::parse(&value).ok_or_else(|| {
                    format!("invalid value for --profile: {value} (expected off|metrics|tracy|all)")
                })?;
            }
            "--metrics-out" => {
                config.metrics_out = Some(next_value(args, &mut index, "--metrics-out")?);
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
    let pool_threads = init_task_pool(config.threads);
    let mut world = demo::demo_world(config.agents, config.hz);

    // One unmeasured warm-up tick initializes the schedule and executor caches.
    world.run_tick();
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
        total_ms / config.ticks as f64,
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
    // Profiling report only in metrics modes; `off` prints no table.
    if config.profile.collects_metrics() {
        if let Some(path) = config.metrics_out.as_deref() {
            match gwe_profiler::write_json(path) {
                Ok(()) => println!("metrics: wrote {path}"),
                Err(e) => eprintln!("metrics write failed ({path}): {e}"),
            }
        }
        gwe_profiler::print_table();
    }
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
            }
        );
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