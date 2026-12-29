//! Optional MT4 diagnostic. Report disjoint tick ranges, including the last
//! partial range, without clearing the simulation's cumulative gameplay counters.

use super::{WorldSim, SAMPLE_RING};
use std::collections::VecDeque;

const KEEP: usize = 256;
const PHASES: [&str; 10] = [
    "contacts", "moves", "physics", "step", "commit", "nav", "plan", "combat", "work", "residual",
];

#[derive(Default, Clone, Copy)]
struct Totals {
    phases: [f64; PHASES.len()],
    queries: u64,
    expansions: u64,
    deferred: u64,
    retry_wait: u64,
    corrections: u64,
    checks: u64,
}

impl Totals {
    fn read(sim: &WorldSim) -> Self {
        let p = sim.times;
        let d = sim.avg_phase_detail();
        let ticks = sim.measured_ticks as f64;
        let c = sim.contact_totals();
        Self {
            phases: [
                d.contacts_ms * ticks,
                p.moves_ms,
                p.move_batch_ms,
                p.world_step_ms,
                p.commit_ms,
                p.nav_paths_ms,
                p.planning_ms,
                (d.combat_sensors_ms + d.combat_fire_ms) * ticks,
                d.workload_ms * ticks,
                d.residual_ms * ticks,
            ],
            queries: sim.counters.nav_queries,
            expansions: sim.counters.nav_expansions,
            deferred: sim.counters.nav_prep_deferred,
            retry_wait: sim.counters.nav_retry_wait,
            corrections: c.corrections,
            checks: c.wall_checks,
        }
    }
}

struct Row {
    epoch: u64,
    end: u64,
    count: usize,
    mean: f64,
    p95: f64,
    phases: [f64; PHASES.len()],
    queries: u64,
    expansions: u64,
    deferred: u64,
    retry_wait: u64,
    corrections: u64,
    checks: u64,
    alive: u64,
    pending: u64,
    age: u64,
    inactive: usize,
    unticketed: usize,
}

impl Row {
    fn format(&self) -> String {
        use std::fmt::Write;
        let mut line = format!(
            "sim segment: epoch={} ticks={}..{} n={} avg={:.3} p95={:.3}",
            self.epoch,
            self.end.saturating_sub(self.count as u64 - 1),
            self.end,
            self.count,
            self.mean,
            self.p95
        );
        for (name, value) in PHASES.iter().zip(self.phases) {
            write!(line, " {name}={value:.3}").unwrap();
        }
        write!(
            line,
            " queries={} corrections={} checks={} alive={} pending={} age={} inactive={} unticketed={}",
            self.queries, self.corrections, self.checks, self.alive, self.pending, self.age,
            self.inactive, self.unticketed
        )
        .unwrap();
        // These are sums over the segment. An agent waiting for
        // multiple ticks contributes once per tick, unlike pending.
        write!(
            line,
            " expansions={} deferred={} retry_wait={}",
            self.expansions, self.deferred, self.retry_wait
        )
        .unwrap();
        line
    }
}

pub(super) struct PhaseWindows {
    width: usize,
    samples: Vec<f64>,
    base: Totals,
    rows: VecDeque<Row>,
    evicted: u64,
}

impl PhaseWindows {
    pub(super) fn from_env() -> Option<Self> {
        let raw = std::env::var("GWE_MT_PHASE_TICKS").ok()?;
        match raw.parse::<usize>() {
            Ok(width) if (1..=SAMPLE_RING).contains(&width) => Some(Self::new(width)),
            _ => {
                log::warn!(
                    "GWE_MT_PHASE_TICKS must be in 1..={SAMPLE_RING}, phase windows disabled"
                );
                None
            }
        }
    }

    fn new(width: usize) -> Self {
        Self {
            width,
            samples: Vec::with_capacity(width),
            base: Totals::default(),
            rows: VecDeque::with_capacity(KEEP),
            evicted: 0,
        }
    }

    pub(super) fn reset(&mut self, sim: &WorldSim) {
        self.samples.clear();
        self.base = Totals::read(sim);
        self.rows.clear();
        self.evicted = 0;
    }

    fn row(samples: &mut [f64], sim: &WorldSim, epoch: u64, base: Totals, end: Totals) -> Row {
        let count = samples.len();
        let n = count as f64;
        let mean = samples.iter().sum::<f64>() / n;
        let p95 = *samples
            .select_nth_unstable_by((count * 95).div_ceil(100) - 1, f64::total_cmp)
            .1;
        let w = sim.workload();
        let mut inactive = 0;
        let mut unticketed = 0;
        // Pending is a state bit, not proof the request is eligible for A*.
        if w.nav_waiting > 0 {
            for i in 0..sim.agent_count() {
                if sim.agent_nav_pending(i) {
                    inactive += usize::from(sim.agent_removed(i) || !sim.agent_alive(i));
                    unticketed += usize::from(sim.agent_nav_ticket(i) == 0);
                }
            }
        }
        Row {
            epoch,
            end: sim.tick,
            count,
            mean,
            p95,
            phases: std::array::from_fn(|i| (end.phases[i] - base.phases[i]) / n),
            queries: end.queries.saturating_sub(base.queries),
            expansions: end.expansions.saturating_sub(base.expansions),
            deferred: end.deferred.saturating_sub(base.deferred),
            retry_wait: end.retry_wait.saturating_sub(base.retry_wait),
            corrections: end.corrections.saturating_sub(base.corrections),
            checks: end.checks.saturating_sub(base.checks),
            alive: w.agents_alive as u64,
            pending: w.nav_waiting as u64,
            age: w.nav_pending_age_max,
            inactive,
            unticketed,
        }
    }

    pub(super) fn record(&mut self, sim: &WorldSim, epoch: u64, ms: f64) {
        self.samples.push(ms);
        if self.samples.len() == self.width {
            let end = Totals::read(sim);
            if self.rows.len() == KEEP {
                self.rows.pop_front();
                self.evicted += 1;
            }
            self.rows
                .push_back(Self::row(&mut self.samples, sim, epoch, self.base, end));
            self.samples.clear();
            self.base = end;
        }
    }

    pub(super) fn append(&self, out: &mut Vec<String>, sim: &WorldSim, epoch: u64) {
        out.push(format!(
            "sim segments: width={} evicted={} phase_unit=ms/tick",
            self.width, self.evicted
        ));
        out.extend(self.rows.iter().map(Row::format));
        if !self.samples.is_empty() {
            let mut last = self.samples.clone();
            out.push(Self::row(&mut last, sim, epoch, self.base, Totals::read(sim)).format());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim_app::SimRuntime;

    #[test]
    #[ignore = "Requires GWE_ROOT with factory assets"]
    fn measure_late_factory_ticks_without_rendering() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let mut rt = SimRuntime::new_with_combat(&root, "factory", 10_000, true).unwrap();
        rt.phase_windows = Some(PhaseWindows::new(300));
        let ticks = std::env::var("GWE_MT_FACTORY_TICKS")
            .ok()
            .map(|s| s.parse::<usize>().unwrap())
            .unwrap_or(3600);
        assert!(ticks >= 300 && ticks <= KEEP * 300);
        for _ in 0..ticks {
            rt.tick_once();
        }
        let phases = rt.phase_windows.as_ref().unwrap();
        let sum: f64 = phases
            .rows
            .iter()
            .map(|r| r.phases[5] * r.count as f64)
            .sum();
        if ticks % 300 == 0 {
            assert!((sum - rt.sim.times.nav_paths_ms).abs() < 1e-6);
            assert_eq!(
                phases.rows.iter().map(|r| r.queries).sum::<u64>(),
                rt.sim.counters.nav_queries
            );
            assert_eq!(
                phases.rows.iter().map(|r| r.expansions).sum::<u64>(),
                rt.sim.counters.nav_expansions
            );
            assert_eq!(
                phases.rows.iter().map(|r| r.deferred).sum::<u64>(),
                rt.sim.counters.nav_prep_deferred
            );
            assert_eq!(
                phases.rows.iter().map(|r| r.retry_wait).sum::<u64>(),
                rt.sim.counters.nav_retry_wait
            );
        }
        assert_eq!(phases.rows.len(), ticks / 300);
        assert_eq!(phases.samples.len(), ticks % 300);
        let lines = rt.report_lines();
        assert_eq!(
            lines
                .iter()
                .filter(|s| s.starts_with("sim segment:"))
                .count(),
            ticks.div_ceil(300)
        );
        for line in lines {
            println!("{line}");
        }
        assert_eq!(rt.sim.contact_totals().budget_rejected, 0);
        assert_eq!(rt.sim.contact_totals().invalid_inputs, 0);

        let mut tiny = PhaseWindows::new(1);
        tiny.reset(&rt.sim);
        for _ in 0..KEEP + 2 {
            rt.tick_once();
            tiny.record(&rt.sim, 1, 1.);
        }
        assert_eq!((tiny.rows.len(), tiny.evicted), (KEEP, 2));
        rt.restore_clock_state(rt.ticks(), 0.);
        let phases = rt.phase_windows.as_ref().unwrap();
        assert!(phases.samples.is_empty() && phases.rows.is_empty());
    }
}
