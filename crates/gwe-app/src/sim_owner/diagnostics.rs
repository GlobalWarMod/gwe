//! MT30. Bounded owner diagnostics. Keep the slowest warm steps until
//! shutdown so the logging itself never adds to the next tick's backlog.
use std::time::{Duration, Instant};

#[cfg(windows)]
fn cycles() -> Option<u64> {
    use windows_sys::Win32::System::{
        Threading::GetCurrentThread, WindowsProgramming::QueryThreadCycleTime,
    };
    let mut value = 0;
    // SAFETY: this pseudo-handle is used only on the current thread. The OS
    // receives a valid writable u64. No handle ownership is transferred.
    (unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut value) } != 0).then_some(value)
}

#[cfg(not(windows))]
fn cycles() -> Option<u64> {
    None
}

const LIMIT: usize = 12;

struct Step {
    tick: u64,
    elapsed: Duration,
    before: Duration,
    run: Duration,
    after: Duration,
    cycles: Option<u64>,
}

#[derive(Default)]
pub(super) struct History {
    rows: Vec<Step>,
    over: u64,
    measured: u64,
    total_cycles: u64,
    cycle_samples: u64,
}

impl History {
    pub(super) fn begin() -> (Instant, Option<u64>) {
        (Instant::now(), cycles())
    }

    pub(super) fn finish(
        &mut self,
        tick: u64,
        hz: u32,
        (start, initial): (Instant, Option<u64>),
        run_start: Instant,
        run_end: Instant,
    ) {
        let end = Instant::now();
        let delta = initial.and_then(|v| cycles()?.checked_sub(v));
        self.push(
            Step {
                tick,
                elapsed: end - start,
                before: run_start - start,
                run: run_end - run_start,
                after: end - run_end,
                cycles: delta,
            },
            Duration::from_secs(1) / hz.max(1),
        );
    }

    fn push(&mut self, step: Step, budget: Duration) {
        self.measured += 1;
        if let Some(value) = step.cycles {
            self.total_cycles += value;
            self.cycle_samples += 1;
        }
        if step.elapsed <= budget {
            return;
        }
        self.over += 1;
        let index = self
            .rows
            .partition_point(|prev| prev.elapsed >= step.elapsed);
        if index < LIMIT {
            if self.rows.len() == LIMIT {
                self.rows.pop();
            }
            self.rows.insert(index, step);
        }
    }

    pub(super) fn report(&self) {
        if self.measured == 0 {
            return;
        }
        let avg = self.total_cycles.checked_div(self.cycle_samples);
        println!(
            "mt6 warm: steps={} over_budget={} owner_cycles_avg={:?}",
            self.measured, self.over, avg
        );
        for row in &self.rows {
            println!(
                "mt6 slow: tick={} step_ms={:.3} input_ms={:.3} run_ms={:.3} output_ms={:.3} owner_cycles={:?}",
                row.tick, row.elapsed.as_secs_f64()*1000., row.before.as_secs_f64()*1000.,
                row.run.as_secs_f64()*1000., row.after.as_secs_f64()*1000., row.cycles,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_only_longest_over_budget_steps_and_preserves_ties() {
        let mut history = History::default();
        for tick in 0..40 {
            history.push(
                Step {
                    tick,
                    elapsed: Duration::from_millis(tick % 20),
                    before: Duration::ZERO,
                    run: Duration::ZERO,
                    after: Duration::ZERO,
                    cycles: (tick % 2 == 0).then_some(tick),
                },
                Duration::from_millis(5),
            );
        }
        assert_eq!(
            (history.measured, history.over, history.cycle_samples),
            (40, 28, 20)
        );
        assert_eq!(history.rows.len(), LIMIT);
        assert_eq!(history.rows[0].tick, 19);
        assert_eq!(history.rows[1].tick, 39);
        assert_eq!(history.rows.last().unwrap().tick, 34);
    }
}
