//! MT30. Measure the overlap of the two branches of the world step.
//! All offsets use the same monotonic clock. Neither queue delay nor time
//! outside the owner thread is a measurement of idle CPU time.
use std::time::Instant;

#[derive(Default, Debug, PartialEq)]
pub(super) struct Overlap {
    window: Option<Window>,
    first: u64,
    physics: u64,
    collect: u64,
    exposed: u64,
    tail: u64,
}

// Wall clock is used only for correlation with external scheduler samples.
// Durations still come from the monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Window {
    owner: usize,
    worker: usize,
    begin: u128,
    end: u128,
    #[cfg(windows)]
    dispatch: [Option<(u32, u64)>; 2],
}

impl Overlap {
    pub(super) fn measure(
        start: Instant,
        trace: bool,
        #[cfg(windows)] profile: Option<&mut super::mt_dispatch::Scope>,
        physics: impl FnOnce() + Send,
        collect: impl FnOnce(),
    ) -> Self {
        let clock = || start.elapsed().as_nanos() as u64;
        let stamp = || std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let mut world = None;
        let mut owner = None;
        let mut first = 0;
        let mut end = 0;
        let mut collected = 0;
        #[cfg(windows)]
        let probe = profile.is_some();
        #[cfg(windows)]
        let (mut owner_stats, mut worker_stats) = (None, None);
        rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/world_step");
                let begin = trace.then(stamp);
                first = clock();
                #[cfg(windows)]
                if let Some(mut stats) = probe.then(super::mt_dispatch::Scope::begin).flatten() {
                    worker_stats = stats.measure(physics);
                } else {
                    physics();
                }
                #[cfg(not(windows))]
                physics();
                end = clock();
                if let Some(begin) = begin {
                    world = rayon::current_thread_index().map(|id| (id, begin, stamp()));
                }
            });
            let _z = gwe_profiler::zone!("sim/commit_grounded");
            let begin = trace.then(stamp);
            #[cfg(windows)]
            if let Some(stats) = profile {
                owner_stats = stats.measure(collect);
            } else {
                collect();
            }
            #[cfg(not(windows))]
            collect();
            collected = clock();
            if let Some(begin) = begin {
                owner = rayon::current_thread_index().map(|id| (id, begin, stamp()));
            }
        });
        let mut sample = Self::from_offsets(first, end, collected, clock());
        if let (Some((owner, a, b)), Some((worker, c, d))) = (owner, world) {
            let begin = a.max(c);
            let end = b.min(d);
            if owner != worker && begin < end {
                sample.window = Some(Window {
                    owner, worker, begin, end,
                    #[cfg(windows)]
                    dispatch: [owner_stats, worker_stats],
                });
            }
        }
        sample
    }

    fn from_offsets(first: u64, end: u64, collect: u64, joined: u64) -> Self {
        Self {
            window: None,
            first,
            physics: end.saturating_sub(first),
            collect,
            exposed: end.saturating_sub(collect),
            tail: joined.saturating_sub(end.max(collect)),
        }
    }

    // When the ECS side finishes last, after_owner_ms is zero even on a
    // long step. Compute the reverse gap on this tick, before aggregation.
    fn after_physics(&self) -> u64 {
        self.collect.saturating_sub(self.first.saturating_add(self.physics))
    }

    pub(super) fn publish(&self, slow: bool) {
        macro_rules! metric {
            ($key:literal, $value:expr) => {{
                let key = concat!("mt/world/", $key);
                gwe_profiler::record_ns(key, $value);
                gwe_profiler::plot(key, $value as f64 * 1.0e-6);
                if slow {
                    gwe_profiler::record_ns(concat!("mt/slow/world/", $key), $value);
                }
            }};
        }
        metric!("first_start_ms", self.first);
        metric!("physics_ms", self.physics);
        metric!("owner_done_ms", self.collect);
        metric!("after_owner_ms", self.exposed);
        metric!("after_physics_ms", self.after_physics());
        metric!("join_tail_ms", self.tail);
    }
}

// Match the simulation tick to the owner's cycle counter, even when
// the slowest group was not the last one to finish. Keep I/O out of the
// tick loop, including while the owner is catching up after a stall.
const PHASES: [&str; 11] = [
    "mt/slow/moves",
    "mt/slow/contacts",
    "mt/slow/world_step",
    "mt/slow/commit",
    "mt/slow/nav",
    "mt/slow/combat",
    "mt/slow/publish",
    "mt/slow/residual",
    "mt/slow/planning",
    "mt/slow/workload",
    "mt/slow/prepare_moves",
];

#[derive(Default)]
pub(super) struct SlowTick {
    pub tick: u64,
    pub total: u64,
    pub worker: Option<usize>,
    pub end_unix_ns: u128,
    pub phases: [u64; PHASES.len()],
    pub contacts: crate::agent_contacts::SlowContacts,
    pub steer: crate::agent_contacts::dispatch::Times,
    pub fire: crate::agent_contacts::dispatch::Times,
    pub nav_paths: u64,
    pub combat_sensors: u64,
    pub world: Option<Overlap>,
}

impl std::fmt::Display for SlowTick {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |ns: u64| ns as f64 * 1e-6;
        let c = &self.contacts;
        write!(f, "tick={} sim_ms={:.3}", self.tick, ms(self.total))?;
        for (name, ns) in PHASES.into_iter().zip(self.phases) {
            let label = name.trim_start_matches("mt/slow/");
            write!(f, " {label}_ms={:.3}", ms(ns))?;
        }
        // Record missing batches explicitly. Zero latency is a valid sample.
        write!(f, " nav_paths_ms={:.3} combat_sensors_ms={:.3}",
            ms(self.nav_paths), ms(self.combat_sensors))?;
        for (name, batch) in [
            ("grid", c.grid),
            ("solve", c.solve),
            ("steer", self.steer),
            ("fire", self.fire),
        ] {
            let [first, _, done, longest, join, _, _, solo] = batch.unwrap_or_default();
            write!(f, " {name}={} {name}_start_ms={:.3} {name}_done_ms={:.3} {name}_max_ms={:.3} {name}_join_ms={:.3} {name}_solo_ms={:.3}",
                u8::from(batch.is_some()), ms(first), ms(done), ms(longest), ms(join), ms(solo))?;
        }
        write!(
            f,
            " group_start_ms={:.3} edges={} probes={} groups={} started_later={}",
            ms(c.group_start),
            c.group_edges,
            c.group_probes,
            c.groups,
            c.started_later
        )?;
        // Use the OS name of the coordinating worker. The overall duration
        // also includes queueing and nested jobs, not just this thread's work.
        if let Some(worker) = self.worker {
            write!(f, " coordinator=gwe-rayon-{worker}")?;
        }
        write!(f, " end_unix_ns={}", self.end_unix_ns)?;
        let w = self.world.as_ref();
        write!(f, " parallel={} world_start_ms={:.3} physics_ms={:.3} owner_done_ms={:.3} world_join_ms={:.3}",
            u8::from(w.is_some()), ms(w.map_or(0, |v| v.first)), ms(w.map_or(0, |v| v.physics)),
            ms(w.map_or(0, |v| v.collect)), ms(w.map_or(0, |v| v.tail)))
    }
}

// End of the last recorded job -> caller back from Rayon. Batch tails
// include the reduction and scheduling, not just time off the CPU.
struct Joins {
    window: Option<Window>,
    tick: u64,
    ns: u64,
    handoff: Option<[u64; 2]>,
    batches: [Option<u64>; 5],
}

impl std::fmt::Display for Joins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tick={} sim_ns={}", self.tick, self.ns)?;
        if let Some([start, tail]) = self.handoff {
            write!(f, " enter_ns={start} return_ns={tail}")?;
        }
        for (name, value) in ["fire", "steer", "grid", "solve", "world"].into_iter().zip(self.batches) {
            if let Some(ns) = value {
                write!(f, " {name}_ns={ns}")?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct History {
    pub(super) cold: Vec<String>,
    pub(super) sensors: Vec<String>,
    #[cfg(windows)]
    pub(super) probe_world: bool,
    joins: std::collections::VecDeque<Joins>,
    rows: Vec<SlowTick>,
    #[cfg(windows)]
    pub(super) dispatch: super::mt_dispatch::History,
}

impl History {
    pub(super) fn from_env() -> Self {
        let enabled = std::env::var("GWE_MT_PHASE_TICKS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|v| (1..=4096).contains(&v));
        Self {
            #[cfg(windows)]
            probe_world: std::env::var("GWE_MT_WORKER_DISPATCH").as_deref() == Ok("1"),
            cold: Vec::new(),
            sensors: Vec::new(),
            joins: Default::default(),
            rows: Vec::with_capacity(if enabled { 24 } else { 0 }),
            #[cfg(windows)]
            dispatch: Default::default(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.cold.clear();
        self.sensors.clear();
        self.rows.clear();
        self.joins.clear();
        #[cfg(windows)]
        self.dispatch.clear();
    }

    pub(super) fn collect_joins(&self) -> bool {
        self.rows.capacity() != 0 && gwe_profiler::mode().collects_metrics()
    }

    pub(super) fn joins(
        &mut self,
        tick: u64,
        ns: u64,
        batches: [crate::agent_contacts::dispatch::Times; 4],
        world: Option<&Overlap>,
    ) {
        let [fire, steer, grid, solve] = batches.map(|b| b.map(|times| times[4]));
        if self.joins.len() == 4096 {
            self.joins.pop_front();
        }
        self.joins.push_back(Joins {
            window: world.and_then(|w| w.window),
            tick,
            ns,
            handoff: None,
            batches: [fire, steer, grid, solve, world.map(|w| w.tail)],
        });
    }

    pub(super) fn handoff(&mut self, tick: u64, times: [u64; 2]) {
        if let Some(row) = self.joins.back_mut().filter(|row| row.tick == tick) {
            row.handoff = Some(times);
        }
    }

    #[cfg(windows)]
    pub(super) fn profile(&self) -> Option<super::mt_dispatch::Scope> {
        if !self.collect_joins() {
            return None;
        }
        super::mt_dispatch::Scope::begin()
    }

    pub(super) fn record(&mut self, row: SlowTick) {
        gwe_profiler::record_ns("mt/slow/tick", row.total);
        for (name, value) in PHASES.into_iter().zip(row.phases) {
            gwe_profiler::record_ns(name, value);
        }
        gwe_profiler::tracy_message!("MT slow {}", row);
        if row.tick <= 10 || !gwe_profiler::mode().collects_metrics() {
            return;
        }
        self.insert(row);
    }

    fn insert(&mut self, row: SlowTick) {
        let index = self.rows.partition_point(|prev| prev.total >= row.total);
        if index < self.rows.capacity() {
            if self.rows.len() == self.rows.capacity() {
                self.rows.pop();
            }
            self.rows.insert(index, row);
        }
    }
}

impl Drop for History {
    fn drop(&mut self) {
        use std::io::Write;
        if !(self.rows.is_empty() && self.joins.is_empty() && self.cold.is_empty()) && !std::thread::panicking() {
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            for row in &self.sensors {
                let _ = writeln!(out, "sim sensors: {row}");
            }
            for row in &self.cold {
                let _ = writeln!(out, "sim cold: {row}");
            }
            for row in &self.joins {
                let _ = writeln!(out, "sim joins: {row}");
                if let Some(w) = row.window {
                    let _ = write!(out, "sim overlap: tick={} owner={} worker={} begin={} end={}",
                        row.tick, w.owner, w.worker, w.begin, w.end);
                    #[cfg(windows)]
                    for (name, stats) in ["owner", "worker"].into_iter().zip(w.dispatch) {
                        if let Some((count, reasons)) = stats {
                            let _ = write!(out, " {name}_switches={count} {name}_reasons={reasons:#x}");
                        }
                    }
                    let _ = writeln!(out);
                }
            }
            for row in &self.rows {
                let _ = writeln!(out, "sim slow: {row}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_ticks_are_bounded_and_keep_the_same_batch_data() {
        let mut history = History {
            #[cfg(windows)]
            probe_world: std::env::var("GWE_MT_WORKER_DISPATCH").as_deref() == Ok("1"),
            cold: Vec::new(),
            sensors: Vec::new(),
            joins: Default::default(),
            rows: Vec::with_capacity(2),
            #[cfg(windows)]
            dispatch: Default::default(),
        };
        let mut off = History::default();
        for (tick, total) in [(12, 3), (13, 6), (14, 6), (15, 2)] {
            let row = || SlowTick {
                tick,
                total,
                steer: Some([0, 0, 0, 0, 250_000, 0, 0, 0]),
                contacts: crate::agent_contacts::SlowContacts {
                    grid: Some([tick * 1_000_000, 0, 0, 0, 0, 0, 0, 0]),
                    ..Default::default()
                },
                ..Default::default()
            };
            history.insert(row());
            off.insert(row());
        }
        assert!(off.rows.is_empty());
        assert_eq!(history.rows.len(), 2);
        assert_eq!(history.rows[0].tick, 13);
        assert_eq!(history.rows[1].tick, 14);
        let line = history.rows[1].to_string();
        assert!(line.contains("grid=1 grid_start_ms=14.000"));
        assert!(line.contains("steer=1 steer_start_ms=0.000"));
        assert!(line.contains("steer_join_ms=0.250"));
        assert!(line.contains("fire=0 fire_start_ms=0.000"));
        assert!(line.contains("solve=0"));
        assert!(!line.contains("coordinator="));
        history.rows[1].worker = Some(7);
        history.rows[1].end_unix_ns = 988;
        assert!(history.rows[1].to_string().contains("coordinator=gwe-rayon-7 end_unix_ns=988"));
        history.clear();
        assert!(history.rows.is_empty());
    }

    #[test]
    fn joins_keep_measured_zero_separate_from_absent_batches() {
        let mut history = History::default();
        for tick in 1..=4097 {
            history.joins(tick, 10, [None, Some([0; 8]), None, None], None);
        }
        assert_eq!(history.joins.len(), 4096);
        assert_eq!(history.joins.front().unwrap().tick, 2);
        history.handoff(4096, [7, 8]);
        assert!(history.joins.back().unwrap().handoff.is_none());
        history.handoff(4097, [2, 0]);
        assert_eq!(history.joins.back().unwrap().to_string(),
            "tick=4097 sim_ns=10 enter_ns=2 return_ns=0 steer_ns=0");
        history.clear();
        assert!(history.joins.is_empty());
    }

    #[test]
    fn world_tail_begins_after_both_branches() {
        let physics_last = Overlap::from_offsets(3, 10, 6, 12);
        assert_eq!(
            physics_last,
            Overlap {
                window: None,
                first: 3,
                physics: 7,
                collect: 6,
                exposed: 4,
                tail: 2,
            }
        );
        let owner_last = Overlap::from_offsets(1, 4, 9, 10);
        assert_eq!(physics_last.after_physics(), 0);
        assert_eq!(owner_last.after_physics(), 5);
        assert_eq!(owner_last.exposed, 0);
        assert_eq!(owner_last.tail, 1);
        let late = Overlap::from_offsets(9, 10, 3, 10);
        assert_eq!(late.exposed, 7);
        assert_eq!(late.physics, 1);
        assert_eq!(late.after_physics(), 0);
        assert_eq!(late.tail, 0);
    }
}
