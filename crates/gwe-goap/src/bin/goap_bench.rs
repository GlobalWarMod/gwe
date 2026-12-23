//! GOAP benchmark: synthetic domain (28 actions / 8 goals) over many agents.
//!
//! Usage:
//!   goap_bench [--agents N] [--ticks T] [--threads N] [--max-expansions E] [--warmup W]
//!
//! By default it runs the batch twice: on 1 thread and on all available cores,
//! and prints throughput, latency, expansions and scaling numbers.

use std::time::{Duration, Instant};

use gwe_goap::demo::{self, synthetic};
use gwe_goap::{plan_batch, BatchItem, Context, Domain, PlanLimits, WorldState};

struct Args {
    agents: usize,
    ticks: usize,
    threads: Option<usize>,
    max_expansions: u32,
    warmup: usize,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            agents: 1000,
            ticks: 10,
            threads: None,
            max_expansions: 4096,
            warmup: 1,
        }
    }
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .unwrap_or_else(|| panic!("missing value for {flag}"))
        };
        match flag.as_str() {
            "--agents" => args.agents = value().parse().expect("--agents expects a number"),
            "--ticks" => args.ticks = value().parse().expect("--ticks expects a number"),
            "--threads" => {
                args.threads = Some(value().parse().expect("--threads expects a number"))
            }
            "--max-expansions" => {
                args.max_expansions = value().parse().expect("--max-expansions expects a number")
            }
            "--warmup" => args.warmup = value().parse().expect("--warmup expects a number"),
            "--help" | "-h" => {
                println!(
                    "goap_bench [--agents N] [--ticks T] [--threads N] [--max-expansions E] [--warmup W]"
                );
                std::process::exit(0);
            }
            other => panic!("unknown argument {other}"),
        }
    }
    args
}

struct AgentInput {
    ws: WorldState,
    ctx: Context,
    goal: u32,
}

struct RunStats {
    threads: usize,
    total_elapsed: Duration,
    tick_times: Vec<Duration>,
    plans: u64,
    solved: u64,
    failed: u64,
    expansions: u64,
    plan_actions: u64,
}

impl RunStats {
    fn plans_per_sec(&self) -> f64 {
        self.plans as f64 / self.total_elapsed.as_secs_f64().max(1e-9)
    }

    fn us_per_plan(&self) -> f64 {
        self.total_elapsed.as_secs_f64() * 1e6 / self.plans.max(1) as f64
    }

    fn expansions_per_plan(&self) -> f64 {
        self.expansions as f64 / self.plans.max(1) as f64
    }

    fn avg_tick_ms(&self) -> f64 {
        self.total_elapsed.as_secs_f64() * 1e3 / self.tick_times.len().max(1) as f64
    }

    fn min_tick_ms(&self) -> f64 {
        self.tick_times
            .iter()
            .map(|d| d.as_secs_f64() * 1e3)
            .fold(f64::INFINITY, f64::min)
    }

    fn max_tick_ms(&self) -> f64 {
        self.tick_times
            .iter()
            .map(|d| d.as_secs_f64() * 1e3)
            .fold(0.0f64, f64::max)
    }

    fn ms_per_1000_agents(&self) -> f64 {
        self.avg_tick_ms() / self.plans_per_tick().max(1) as f64 * 1000.0
    }

    fn plans_per_tick(&self) -> u64 {
        self.plans / self.tick_times.len().max(1) as u64
    }

    fn solved_pct(&self) -> f64 {
        100.0 * self.solved as f64 / self.plans.max(1) as f64
    }

    fn avg_plan_len(&self) -> f64 {
        self.plan_actions as f64 / self.solved.max(1) as f64
    }
}

fn run_config(
    domain: &Domain,
    agents: &[AgentInput],
    args: &Args,
    limits: &PlanLimits,
    threads: usize,
) -> RunStats {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("failed to build rayon pool");

    let items: Vec<BatchItem> = agents
        .iter()
        .enumerate()
        .map(|(i, a)| BatchItem {
            id: i as u64,
            ws: a.ws,
            ctx: a.ctx,
            goal: a.goal,
        })
        .collect();

    for _ in 0..args.warmup {
        let _ = pool.install(|| plan_batch(domain, &items, limits));
    }

    let mut tick_times = Vec::with_capacity(args.ticks);
    let mut plans = 0u64;
    let mut solved = 0u64;
    let mut failed = 0u64;
    let mut expansions = 0u64;
    let mut plan_actions = 0u64;

    let started_all = Instant::now();
    for _ in 0..args.ticks {
        let started = Instant::now();
        let out = pool.install(|| plan_batch(domain, &items, limits));
        tick_times.push(started.elapsed());
        plans += out.stats.items as u64;
        solved += out.stats.solved as u64;
        failed += out.stats.failed as u64;
        expansions += out.stats.total_expansions;
        for r in &out.results {
            if let Some(plan) = r.result.plan() {
                plan_actions += plan.len() as u64;
            }
        }
    }
    let total_elapsed = started_all.elapsed();

    RunStats {
        threads,
        total_elapsed,
        tick_times,
        plans,
        solved,
        failed,
        expansions,
        plan_actions,
    }
}

fn print_row(s: &RunStats) {
    println!(
        "threads={:<2} | plans/s {:>12.0} | us/plan {:>8.2} | exp/plan {:>8.1} | \
         tick avg {:>9.2} ms (min {:>8.2}, max {:>9.2}) | {:>9.2} ms/1000 agents | \
         total {:>9.2} ms | solved {:>5.1}% | failed {:>5.1}% | plan len avg {:>4.1}",
        s.threads,
        s.plans_per_sec(),
        s.us_per_plan(),
        s.expansions_per_plan(),
        s.avg_tick_ms(),
        s.min_tick_ms(),
        s.max_tick_ms(),
        s.ms_per_1000_agents(),
        s.total_elapsed.as_secs_f64() * 1e3,
        s.solved_pct(),
        100.0 * s.failed as f64 / s.plans.max(1) as f64,
        s.avg_plan_len(),
    );
}

fn main() {
    let args = parse_args();
    let domain = demo::synthetic_domain();
    let limits = PlanLimits::default().max_expansions(args.max_expansions);
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let agents: Vec<AgentInput> = (0..args.agents as u64)
        .map(|seed| {
            let (ws, goal) = demo::synthetic_agent(seed);
            AgentInput {
                ws,
                ctx: demo::synthetic_context(seed),
                goal,
            }
        })
        .collect();

    println!("== GWE GOAP benchmark (synthetic base-raid domain) ==");
    println!(
        "domain: {} actions, {} goals (synthetic::ACTION_COUNT={}, synthetic::GOAL_COUNT={})",
        domain.actions().len(),
        domain.goals().len(),
        synthetic::ACTION_COUNT,
        synthetic::GOAL_COUNT
    );
    println!(
        "agents={} ticks={} warmup={} max_expansions={} heuristic_weight={}",
        args.agents, args.ticks, args.warmup, limits.max_expansions, limits.heuristic_weight
    );
    println!(
        "cpu parallelism available: {cpus}; sizes: WorldState={} B, Context={} B, BatchItem={} B, BatchResult={} B",
        std::mem::size_of::<WorldState>(),
        std::mem::size_of::<Context>(),
        std::mem::size_of::<BatchItem>(),
        std::mem::size_of::<gwe_goap::BatchResult>(),
    );

    match args.threads {
        Some(t) => {
            let s = run_config(&domain, &agents, &args, &limits, t.clamp(1, 256));
            print_row(&s);
        }
        None => {
            let one = run_config(&domain, &agents, &args, &limits, 1);
            print_row(&one);
            if cpus > 1 {
                let all = run_config(&domain, &agents, &args, &limits, cpus);
                print_row(&all);
                let speedup =
                    one.total_elapsed.as_secs_f64() / all.total_elapsed.as_secs_f64().max(1e-9);
                println!(
                    "scaling: 1 -> {} threads: {:.2}x speedup ({:.0}% efficiency), tick {:.2} ms -> {:.2} ms",
                    cpus,
                    speedup,
                    speedup / cpus as f64 * 100.0,
                    one.avg_tick_ms(),
                    all.avg_tick_ms()
                );
            } else {
                println!("scaling: only 1 CPU core available, single-thread run only");
            }
        }
    }
}
