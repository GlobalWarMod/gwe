//! Autosave scheduling (plan 44D): periodic saves to the dedicated `autosave`
//! slot driven by the simulation tick counter (fixed 60 Hz), not by wall
//! clock time, so headless simulation runs stay deterministic.
//!
//! * `save_autosave` cvar: interval in seconds (`0` = off, default), range
//!   `0..=3600`. Each interval is converted into whole 60 Hz ticks
//!   (`ceil(secs * 60)`, at least 1 tick).
//! * When off (`interval <= 0`) [`AutosaveTimer::poll`] returns `false` after
//!   a single float compare — the frame loop skips all save work.
//! * The first poll after enabling only arms the timer at the current tick;
//!   the first autosave fires once a full interval of simulation ticks has
//!   elapsed. Ticks going backwards (a load resetting the sim clock) re-arm
//!   the timer instead of firing immediately.
//! * A busy host (save menu open, console modal, loading) or a store without
//!   a loaded level skips the save silently; the timer keeps its schedule so
//!   the next due tick retries.
//! * The save itself goes through [`super::save_to_slot`] (same atomic
//!   `.part` + fsync + rename path as manual saves).
//! * Saving is a pure I/O side effect: it only reads the live state
//!   (`WorldSim::save_snapshot`, shared handles, cvars), so the simulation
//!   continuation after an autosave is bit-identical to a run without one
//!   (covered by `save_app::tests::real_level`).

use gwe_core::SharedCVars;

use super::{save_to_slot, SaveInputs, SaveReport, SaveStore};

/// Slot written by the autosave timer (`appdata/saves/autosave.gwesave`).
pub const AUTOSAVE_SLOT: &str = "autosave";
/// Cvar controlling the autosave interval in seconds (`0` = off).
pub const AUTOSAVE_CVAR: &str = "save_autosave";
/// Upper bound of the autosave interval in seconds (1 hour).
pub const MAX_AUTOSAVE_SECS: f32 = 3600.0;
/// Tick rate used to convert the interval into simulation ticks.
pub const AUTOSAVE_TICK_HZ: f32 = 60.0;

/// Reads the `save_autosave` cvar (seconds, `0` = off) from the registry.
pub fn autosave_interval_secs(cvars: &SharedCVars) -> f32 {
    let secs = crate::cvars_app::lock(cvars)
        .get_f32(AUTOSAVE_CVAR)
        .unwrap_or(0.0);
    if secs.is_finite() {
        secs.clamp(0.0, MAX_AUTOSAVE_SECS)
    } else {
        0.0
    }
}

/// Converts an interval in seconds into whole simulation ticks (`ceil`, ≥ 1).
pub fn interval_ticks(secs: f32) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    ((secs * AUTOSAVE_TICK_HZ).ceil() as u64).max(1)
}

/// Tick-driven autosave scheduler.
#[derive(Clone, Debug, Default)]
pub struct AutosaveTimer {
    interval_secs: f32,
    interval_ticks: u64,
    last_tick: Option<u64>,
    saves: u64,
    skips: u64,
}

impl AutosaveTimer {
    /// Fresh, disabled timer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the interval (`0` = off). Returns `true` when it changed.
    pub fn set_interval(&mut self, secs: f32) -> bool {
        let secs = if secs.is_finite() {
            secs.clamp(0.0, MAX_AUTOSAVE_SECS)
        } else {
            0.0
        };
        if (secs - self.interval_secs).abs() <= f32::EPSILON {
            return false;
        }
        self.interval_secs = secs;
        self.interval_ticks = interval_ticks(secs);
        // Re-arm at the next observed tick so a changed interval starts a
        // fresh countdown instead of firing on the old schedule.
        self.last_tick = None;
        true
    }

    /// `true` while a positive interval is configured.
    pub fn enabled(&self) -> bool {
        self.interval_ticks > 0
    }

    /// Configured interval in seconds (`0` = off).
    pub fn interval_secs(&self) -> f32 {
        self.interval_secs
    }

    /// Configured interval in simulation ticks (`0` = off).
    pub fn interval_ticks(&self) -> u64 {
        self.interval_ticks
    }

    /// Ticks elapsed since the last arm / fire (`None` before the first poll).
    pub fn phase(&self) -> Option<u64> {
        self.last_tick
    }

    /// Number of autosaves written (successful or failed attempts).
    pub fn saves(&self) -> u64 {
        self.saves
    }

    /// Number of due ticks skipped because the host was busy / no level.
    pub fn skips(&self) -> u64 {
        self.skips
    }

    /// Polls the timer at simulation tick `tick`. Returns `true` when an
    /// autosave is due at this tick. Zero work while disabled.
    pub fn poll(&mut self, tick: u64) -> bool {
        if self.interval_ticks == 0 {
            return false;
        }
        match self.last_tick {
            None => {
                self.last_tick = Some(tick);
                false
            }
            Some(last) if tick < last => {
                // The sim clock went backwards (load): re-arm.
                self.last_tick = Some(tick);
                false
            }
            Some(last) => {
                if tick.saturating_sub(last) >= self.interval_ticks {
                    self.last_tick = Some(tick);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Records a skipped due tick (busy host / no loaded level).
    pub fn record_skip(&mut self) {
        self.skips += 1;
    }

    /// Records a written autosave (called by [`autosave_if_due`]).
    pub fn record_save(&mut self) {
        self.saves += 1;
    }
}

/// Result of one autosave poll.
#[derive(Debug)]
pub enum AutosaveOutcome {
    /// Disabled or not due: nothing to do.
    Idle,
    /// Due but skipped (busy host or no loaded level).
    Skipped(&'static str),
    /// The autosave ran; carries the save result.
    Saved(Result<SaveReport, String>),
}

/// Polls `timer` at simulation tick `tick`, updating it from `interval_secs`
/// (`0` = off), and writes the `autosave` slot when due and allowed.
///
/// `busy` is `true` while a modal interacts with saves (save menu open,
/// console modal, in-progress load); a busy host skips the due tick. A store
/// without a loaded level also skips (saves require a real level).
pub fn autosave_if_due(
    store: &mut SaveStore,
    timer: &mut AutosaveTimer,
    interval_secs: f32,
    tick: u64,
    busy: bool,
    inputs: &SaveInputs<'_>,
) -> AutosaveOutcome {
    timer.set_interval(interval_secs);
    if !timer.poll(tick) {
        return AutosaveOutcome::Idle;
    }
    if busy {
        timer.record_skip();
        return AutosaveOutcome::Skipped("busy");
    }
    if store.level().is_none() {
        timer.record_skip();
        return AutosaveOutcome::Skipped("no loaded level");
    }
    timer.record_save();
    let result = save_to_slot(store, AUTOSAVE_SLOT, inputs);
    match &result {
        Ok(report) => log::info!(
            target: "gwe_save",
            "autosave: slot '{}' written at tick {} ({} bytes, {:.2} ms)",
            report.slot,
            report.metadata.tick,
            report.bytes,
            report.save_ms
        ),
        Err(e) => log::warn!(target: "gwe_save", "autosave: slot '{AUTOSAVE_SLOT}' failed at tick {tick}: {e}"),
    }
    AutosaveOutcome::Saved(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_arms_and_fires_on_tick_intervals() {
        let mut timer = AutosaveTimer::new();
        assert!(!timer.enabled());
        assert!(!timer.poll(100), "disabled timer never fires");
        timer.set_interval(1.0);
        assert!(timer.enabled());
        assert_eq!(timer.interval_ticks(), 60);
        // First poll arms the countdown at the current tick.
        assert!(!timer.poll(1000));
        assert_eq!(timer.phase(), Some(1000));
        assert!(!timer.poll(1059));
        assert!(timer.poll(1060), "60 ticks later fires");
        assert_eq!(timer.phase(), Some(1060));
        assert!(!timer.poll(1061));
        assert!(timer.poll(1120));
        assert_eq!(timer.saves(), 0, "poll alone does not count saves");
        // Small intervals round up to at least one tick.
        assert_eq!(interval_ticks(0.001), 1);
        assert_eq!(interval_ticks(0.0), 0);
        assert_eq!(interval_ticks(2.5), 150);
        // Off again: never fires, work stops after the first compare.
        assert!(timer.set_interval(0.0));
        assert!(!timer.enabled());
        assert!(!timer.poll(99999));
        assert!(!timer.set_interval(0.0), "unchanged interval is a no-op");
    }

    #[test]
    fn timer_handles_clock_reset_and_interval_change() {
        let mut timer = AutosaveTimer::new();
        timer.set_interval(2.0);
        assert_eq!(timer.interval_secs(), 2.0);
        assert_eq!(timer.interval_ticks(), 120);
        assert!(!timer.poll(500));
        assert!(!timer.poll(600));
        assert!(timer.poll(620));
        // Sim clock jumps backwards (load): re-arm, no fire.
        assert!(!timer.poll(5));
        assert_eq!(timer.phase(), Some(5));
        assert!(!timer.poll(124));
        assert!(timer.poll(125));
        // Changing the interval re-arms at the next poll.
        assert!(timer.set_interval(0.5));
        assert_eq!(timer.interval_ticks(), 30);
        assert_eq!(timer.phase(), None);
        assert!(!timer.poll(200));
        assert!(!timer.poll(229));
        assert!(timer.poll(230));
        // A large tick jump fires once and resumes from the new tick.
        assert!(timer.poll(1000));
        assert_eq!(timer.phase(), Some(1000));
        assert!(!timer.poll(1001));
        // Non-finite intervals are treated as off.
        assert!(timer.set_interval(f32::NAN));
        assert!(!timer.enabled());
    }
}
