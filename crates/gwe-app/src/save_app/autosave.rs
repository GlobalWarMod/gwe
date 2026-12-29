//! Autosave scheduling (plan 44D; plan 53 S1: clock choice + background
//! write).
//!
//! # Clock
//!
//! * `save_autosave` cvar: interval in seconds (`0` = off, default), range
//!   `0..=3600`.
//! * **With a simulation (`--sim`)** the interval is measured in simulation
//!   ticks (`ceil(secs * 60)`, at least 1 tick) — deterministic and it pauses
//!   with the world: a paused simulation produces no ticks, so no autosave
//!   fires. The tick is the simulation tick counter passed by the host.
//! * **Without a simulation** (window `--play`, headless without `--sim`)
//!   the interval is measured on a monotonic clock ([`std::time::Instant`],
//!   `ceil(secs * 1000)` ms). The frame counter passed by the host is ignored,
//!   so the autosave period is the same at 60 / 120 / 240 FPS. There is no
//!   game clock without a world: pausing the game does not stop this timer
//!   (documented limitation; a busy host still skips the due tick).
//! * When off (`interval <= 0`) [`AutosaveTimer::poll`] returns `false` after
//!   a single compare — the frame loop skips all save work.
//! * The first poll after enabling only arms the timer; the first autosave
//!   fires once a full interval has elapsed. A clock going backwards (a load
//!   resetting the sim clock) re-arms instead of firing immediately.
//! * Tests inject the monotonic value with [`AutosaveTimer::set_now_ms`].
//!
//! # Background write
//!
//! A due autosave is captured and encoded on the frame (one encode) and
//! handed to the background IO worker of the [`SaveStore`] as a
//! [`gwe_save::SaveKind::Autosave`] job: the call returns without waiting for
//! the disk. Only an unstarted queued autosave is coalesced; a full queue
//! skips the due tick (`Skipped("write queue full")`). The worker logs the
//! result when the write completes ([`super::io`]).
//! * A busy host (save menu open, console modal, loading) or a store without
//!   a loaded level skips the save silently; the timer keeps its schedule so
//!   the next due tick retries.
//! * Saving is a pure I/O side effect: it only reads the live state
//!   (`WorldSim::save_snapshot`, shared handles, cvars), so the simulation
//!   continuation after an autosave is bit-identical to a run without one
//!   (covered by `save_app::tests::real_level`).

use std::time::Instant;

use gwe_core::SharedCVars;
use gwe_save::SaveKind;

use super::io::{submit_save, SubmitSaveError};
use super::{SaveInputs, SaveJob, SaveReport, SaveStore};

/// Slot written by the autosave timer (`appdata/saves/autosave.gwesave`).
pub const AUTOSAVE_SLOT: &str = "autosave";
/// Cvar controlling the autosave interval in seconds (`0` = off).
pub const AUTOSAVE_CVAR: &str = "save_autosave";
/// Upper bound of the autosave interval in seconds (1 hour).
pub const MAX_AUTOSAVE_SECS: f32 = 3600.0;
/// Tick rate used to convert the interval into simulation ticks.
pub const AUTOSAVE_TICK_HZ: f32 = 60.0;
/// Pause before a bounded retry of a refused / failed autosave
/// (plan 101A/A1): 15 simulation ticks = 0.25 s.
pub const AUTOSAVE_RETRY_PAUSE_TICKS: u64 = 15;
/// Pause before a bounded retry on the monotonic clock (ms).
pub const AUTOSAVE_RETRY_PAUSE_MS: u64 = 250;
/// Maximum consecutive retries after a refusal / failure before waiting for
/// the next regular interval again.
pub const AUTOSAVE_MAX_RETRIES: u32 = 2;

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

/// Converts an interval in seconds into whole milliseconds (`ceil`, ≥ 1).
///
/// Rounded through microseconds so an f32 such as `0.001` (1.000000047 ms)
/// gives exactly 1 ms instead of 2.
pub fn interval_ms(secs: f32) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let micros = (f64::from(secs) * 1_000_000.0).round() as u64;
    micros.div_ceil(1000).max(1)
}

/// Which clock the timer currently follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutosaveClock {
    /// Simulation tick counter (`--sim`): deterministic, pauses with the world.
    SimulationTicks,
    /// Monotonic wall clock (no simulation): independent of the frame rate.
    Monotonic,
}

/// Autosave scheduler: simulation ticks with a world, monotonic time without.
#[derive(Clone, Debug)]
pub struct AutosaveTimer {
    interval_secs: f32,
    interval_ticks: u64,
    interval_ms: u64,
    last_tick: Option<u64>,
    last_ms: Option<u64>,
    mode: Option<AutosaveClock>,
    origin: Instant,
    /// Test injection: when `Some`, [`AutosaveTimer::now_ms`] returns this
    /// value instead of the elapsed monotonic time.
    manual_ms: Option<u64>,
    saves: u64,
    skips: u64,
    due_count: u64,
    written: u64,
    failed: u64,
    installations: u64,
    pending: Vec<gwe_save::JobId>,
    /// Plan 101A/A1: earliest retry after a refused/failed due moment.
    retry_at_tick: Option<u64>,
    retry_at_ms: Option<u64>,
    retries_left: u32,
}

impl Default for AutosaveTimer {
    fn default() -> Self {
        Self {
            interval_secs: 0.0,
            interval_ticks: 0,
            interval_ms: 0,
            last_tick: None,
            last_ms: None,
            mode: None,
            origin: Instant::now(),
            manual_ms: None,
            saves: 0,
            skips: 0,
            due_count: 0,
            written: 0,
            failed: 0,
            installations: 0,
            pending: Vec::new(),
            retry_at_tick: None,
            retry_at_ms: None,
            retries_left: AUTOSAVE_MAX_RETRIES,
        }
    }
}

#[allow(dead_code)]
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
        self.interval_ms = interval_ms(secs);
        // Re-arm at the next observed tick / millisecond so a changed interval
        // starts a fresh countdown instead of firing on the old schedule.
        self.last_tick = None;
        self.last_ms = None;
        self.retry_at_tick = None;
        self.retry_at_ms = None;
        self.retries_left = AUTOSAVE_MAX_RETRIES;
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

    /// Configured interval in monotonic milliseconds (`0` = off).
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Clock the last poll used (`None` before the first poll).
    pub fn clock(&self) -> Option<AutosaveClock> {
        self.mode
    }

    /// Simulation ticks elapsed since the last arm / fire (`None` before the
    /// first simulation-clock poll or after re-arming).
    pub fn phase(&self) -> Option<u64> {
        self.last_tick
    }

    /// Monotonic milliseconds elapsed since the last arm / fire.
    pub fn phase_ms(&self) -> Option<u64> {
        self.last_ms
    }

    /// (due, queued, skipped, written, failed). Queued does not imply durable.
    pub fn counts(&self) -> (u64, u64, u64, u64, u64) {
        (self.due_count, self.saves, self.skips, self.written, self.failed)
    }

    /// The load path publishes this counter only after installation commits.
    /// Drop any pending retries and receipts of the old world before polling
    /// either clock, including after console loads without a simulation.
    pub fn observe_store(&mut self, store: &SaveStore, tick: u64) {
        if store.installations != self.installations {
            self.installations = store.installations;
            self.reset_world(tick);
        }
        if self.pending.is_empty() {
            return;
        }
        let Some(io) = store.slot_io_opt() else { return };
        let mut retry = false;
        self.pending.retain(|&id| {
            match io.wait_timeout(id, std::time::Duration::ZERO) {
                Err(_) => return true,
                Ok(Some(outcome)) => match outcome.status {
                    gwe_save::JobStatus::Written(_) => {
                        self.written += 1;
                        self.retries_left = AUTOSAVE_MAX_RETRIES;
                        retry = false;
                    }
                    gwe_save::JobStatus::Failed(_) => {
                        self.failed += 1;
                        retry = true;
                    }
                    gwe_save::JobStatus::Superseded => self.skips += 1,
                },
                Ok(None) => self.failed += 1,
            }
            false
        });
        if retry && self.pending.is_empty() && self.enabled() {
            self.schedule_retry(tick);
        }
    }

    /// Number of autosaves queued.
    pub fn saves(&self) -> u64 {
        self.saves
    }

    /// Number of due ticks skipped because the host was busy / no level / the
    /// write queue was full.
    pub fn skips(&self) -> u64 {
        self.skips
    }

    /// Current monotonic time in milliseconds (injected value when set).
    pub fn now_ms(&self) -> u64 {
        match self.manual_ms {
            Some(ms) => ms,
            None => self.origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        }
    }

    /// Injects the monotonic clock value used by [`AutosaveTimer::now_ms`]
    /// (tests / deterministic replay). `None` returns to the system clock.
    pub fn set_now_ms(&mut self, now_ms: Option<u64>) {
        self.manual_ms = now_ms;
    }

    /// Pure due check at simulation tick `tick` (plan 101A/A1): no state is
    /// changed, so the host can ask whether the next safe boundary must stop
    /// the world thread without consuming the due event. The event is
    /// consumed only by [`AutosaveTimer::poll`] at that boundary.
    pub fn due_at(&self, tick: u64) -> bool {
        if self.interval_ticks == 0 || self.mode == Some(AutosaveClock::Monotonic) {
            return false;
        }
        if let Some(retry) = self.retry_at_tick {
            return tick >= retry;
        }
        match self.last_tick {
            Some(last) if tick >= last => tick - last >= self.interval_ticks,
            _ => false,
        }
    }

    /// Arms the simulation-tick countdown without consuming a due event
    /// (plan 101A/A1): the host calls it with the newly published tick while
    /// the world thread owns the world. It only arms an unarmed timer or
    /// re-arms a clock that went backwards; a pending due moment stays
    /// pending until `poll` on a safe boundary.
    pub fn arm_tick(&mut self, tick: u64) {
        if self.interval_ticks == 0 {
            return;
        }
        self.switch_clock(AutosaveClock::SimulationTicks);
        match self.last_tick {
            None => self.last_tick = Some(tick),
            Some(last) if tick < last => {
                self.last_tick = Some(tick);
                self.retry_at_tick = None;
            }
            _ => {}
        }
    }

    /// Explicit world-epoch restart (plan 101A/A1): a successful load changes
    /// the world, so a pending due moment / retry of the previous world is
    /// dropped and the countdown starts at `tick`.
    pub fn reset_world(&mut self, tick: u64) {
        self.pending.clear();
        self.last_tick = Some(tick);
        self.last_ms = Some(self.now_ms());
        self.retry_at_tick = None;
        self.retry_at_ms = None;
        self.retries_left = AUTOSAVE_MAX_RETRIES;
    }

    /// Schedules a bounded retry after a refused or failed autosave (pause
    /// `AUTOSAVE_RETRY_PAUSE_*`, at most `AUTOSAVE_MAX_RETRIES` times).
    pub fn schedule_retry(&mut self, tick: u64) {
        if self.retries_left == 0 {
            return;
        }
        self.retries_left -= 1;
        if self.mode == Some(AutosaveClock::Monotonic) {
            let now = self.now_ms();
            self.retry_at_ms = Some(now.saturating_add(AUTOSAVE_RETRY_PAUSE_MS));
        } else {
            self.retry_at_tick = Some(tick.saturating_add(AUTOSAVE_RETRY_PAUSE_TICKS));
        }
    }

    /// Whether a bounded retry is pending.
    pub fn retry_pending(&self) -> bool {
        self.retry_at_tick.is_some() || self.retry_at_ms.is_some()
    }

    /// Polls the timer at simulation tick `tick` (simulation clock).
    /// Returns `true` when an autosave is due. Zero work while disabled.
    pub fn poll(&mut self, tick: u64) -> bool {
        if self.interval_ticks == 0 {
            return false;
        }
        self.switch_clock(AutosaveClock::SimulationTicks);
        let due = self.due_at(tick);
        match self.last_tick {
            None => {
                self.last_tick = Some(tick);
                false
            }
            Some(last) if tick < last => {
                // The sim clock went backwards (load): re-arm.
                self.last_tick = Some(tick);
                self.retry_at_tick = None;
                false
            }
            Some(_) => {
                if due {
                    if self.retry_at_tick.is_none() {
                        self.retries_left = AUTOSAVE_MAX_RETRIES;
                    }
                    self.last_tick = Some(tick);
                    self.retry_at_tick = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Includes a delayed retry, using the same clock as the poll.
    pub fn due_at_ms(&self, now_ms: u64) -> bool {
        if self.interval_ms == 0 || self.mode != Some(AutosaveClock::Monotonic) {
            return false;
        }
        match self.retry_at_ms {
            Some(retry) => now_ms >= retry,
            None => self.last_ms.is_some_and(|last| now_ms.saturating_sub(last) >= self.interval_ms),
        }
    }

    /// Polls the timer at monotonic time `now_ms` (no-simulation clock).
    /// Returns `true` when an autosave is due. Zero work while disabled.
    pub fn poll_monotonic(&mut self, now_ms: u64) -> bool {
        if self.interval_ms == 0 {
            return false;
        }
        self.switch_clock(AutosaveClock::Monotonic);
        let due = self.due_at_ms(now_ms);
        match self.last_ms {
            None => {
                self.last_ms = Some(now_ms);
                false
            }
            Some(last) if now_ms < last => {
                self.last_ms = Some(now_ms);
                self.retry_at_ms = None;
                false
            }
            Some(_) => {
                if due {
                    if self.retry_at_ms.is_none() {
                        self.retries_left = AUTOSAVE_MAX_RETRIES;
                    }
                    self.last_ms = Some(now_ms);
                    self.retry_at_ms = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn switch_clock(&mut self, clock: AutosaveClock) {
        if self.mode != Some(clock) {
            self.mode = Some(clock);
            self.retries_left = AUTOSAVE_MAX_RETRIES;
            self.last_tick = None;
            self.last_ms = None;
            self.retry_at_tick = None;
            self.retry_at_ms = None;
        }
    }

    /// Records a skipped due tick (busy host / no loaded level / queue full).
    pub fn record_skip(&mut self) {
        self.skips += 1;
    }

    /// Records a triggered autosave (called by [`autosave_if_due`]).
    pub fn record_save(&mut self) {
        self.saves += 1;
        self.retries_left = AUTOSAVE_MAX_RETRIES;
        self.retry_at_tick = None;
        self.retry_at_ms = None;
    }
}

/// Result of one autosave poll.
#[derive(Debug)]
// The host wiring of the autosave outcomes (`main.rs` / `save_ui.rs`) is the
// next integration step of plan 53 S1; until then the new variants and clock
// accessors are only exercised by tests.
#[allow(dead_code)]
pub enum AutosaveOutcome {
    /// Disabled or not due: nothing to do.
    Idle,
    /// Due but skipped (busy host, no loaded level or a full write queue).
    Skipped(&'static str),
    /// Synchronous autosave result (legacy path; the current
    /// [`autosave_if_due`] hands the write to the background worker and
    /// returns [`AutosaveOutcome::Queued`]).
    Saved(Result<SaveReport, String>),
    /// The autosave was captured, encoded and queued for the background
    /// writer; the disk write is still pending (see [`SaveJob::wait`] and the
    /// completion log).
    Queued(SaveJob),
    /// The autosave could not be captured / encoded / queued at all.
    SubmitFailed(String),
}

/// Polls `timer` at simulation tick `tick`, updating it from `interval_secs`
/// (`0` = off), and queues an `autosave` write when due and allowed.
///
/// The clock follows the live world: with a simulation (`inputs.sim`) the
/// timer counts simulation ticks (`tick`), without one it counts monotonic
/// milliseconds and ignores `tick` (so the period does not depend on FPS).
///
/// `busy` is `true` while a modal interacts with saves (save menu open,
/// console modal, in-progress load); a busy host skips the due tick. A store
/// without a loaded level also skips (saves require a real level). The write
/// itself runs on the background IO thread of the store.
pub fn autosave_if_due(
    store: &mut SaveStore,
    timer: &mut AutosaveTimer,
    interval_secs: f32,
    tick: u64,
    busy: bool,
    inputs: &SaveInputs<'_>,
) -> AutosaveOutcome {
    autosave_with_sync(store, timer, interval_secs, tick, busy, inputs, || {})
}

/// Synchronize runtime-owned state only after the actual timer decision.
/// A separate preflight can miss a monotonic deadline between clock reads.
pub fn autosave_with_sync(
    store: &mut SaveStore,
    timer: &mut AutosaveTimer,
    interval_secs: f32,
    tick: u64,
    busy: bool,
    inputs: &SaveInputs<'_>,
    sync: impl FnOnce(),
) -> AutosaveOutcome {
    timer.set_interval(interval_secs);
    timer.observe_store(store, tick);
    let due = if inputs.sim.is_some() {
        timer.poll(tick)
    } else {
        let now_ms = timer.now_ms();
        timer.poll_monotonic(now_ms)
    };
    if !due {
        return AutosaveOutcome::Idle;
    }
    timer.due_count += 1;
    if busy {
        timer.record_skip();
        timer.schedule_retry(tick);
        return AutosaveOutcome::Skipped("busy");
    }
    if store.level().is_none() {
        timer.record_skip();
        timer.schedule_retry(tick);
        return AutosaveOutcome::Skipped("no loaded level");
    }
    sync();
    match submit_save(store, AUTOSAVE_SLOT, inputs, SaveKind::Autosave) {
        Ok(job) => {
            timer.saves += 1;
            timer.pending.push(job.id);
            log::info!(
                target: "gwe_save",
                "autosave: slot '{}' queued at tick {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms submit)",
                job.slot,
                job.metadata.tick,
                job.bytes,
                job.build_ms,
                job.encode_ms,
                job.submit_ms
            );
            AutosaveOutcome::Queued(job)
        }
        Err(SubmitSaveError::QueueFull) => {
            timer.record_skip();
            timer.schedule_retry(tick);
            log::warn!(
                target: "gwe_save",
                "autosave: slot '{AUTOSAVE_SLOT}' skipped at tick {tick}: the background write queue is full"
            );
            AutosaveOutcome::Skipped("write queue full")
        }
        Err(error) => {
            timer.failed += 1;
            timer.schedule_retry(tick);
            log::warn!(
                target: "gwe_save",
                "autosave: slot '{AUTOSAVE_SLOT}' failed at tick {tick}: {error}"
            );
            AutosaveOutcome::SubmitFailed(error.to_string())
        }
    }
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
        assert_eq!(timer.interval_ms(), 1000);
        // First poll arms the countdown at the current tick.
        assert!(!timer.poll(1000));
        assert_eq!(timer.phase(), Some(1000));
        assert_eq!(timer.clock(), Some(AutosaveClock::SimulationTicks));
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
        assert_eq!(interval_ms(0.001), 1);
        assert_eq!(interval_ms(0.0), 0);
        assert_eq!(interval_ms(2.5), 2500);
        // Off again: never fires, work stops after the first compare.
        assert!(timer.set_interval(0.0));
        assert!(!timer.enabled());
        assert!(!timer.poll(99999));
        assert!(!timer.poll_monotonic(99999));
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

    #[test]
    fn monotonic_clock_fires_the_same_at_60_120_and_240_fps() {
        fn fires(interval_secs: f32, fps: u32, seconds: u64) -> Vec<u64> {
            let mut timer = AutosaveTimer::new();
            timer.set_interval(interval_secs);
            let frame_ms = 1000.0 / f64::from(fps);
            let frames = seconds * u64::from(fps);
            let mut fires = Vec::new();
            for frame in 0..frames {
                let now_ms = (frame as f64 * frame_ms).round() as u64;
                if timer.poll_monotonic(now_ms) {
                    fires.push(now_ms);
                }
            }
            fires
        }
        // 61 s of wall time, 60 s interval: exactly one autosave at ~60 s at
        // every frame rate (the old frame counter * 60 rule fired 4x earlier
        // at 240 FPS).
        for fps in [60u32, 120, 240] {
            let fired = fires(60.0, fps, 61);
            assert_eq!(fired.len(), 1, "{fps} FPS: {fired:?}");
            assert!(
                (59_900..=60_100).contains(&fired[0]),
                "{fps} FPS fired at {} ms",
                fired[0]
            );
        }
        // Short interval: 1 s over 10 s of wall time fires ~9-10 times at every
        // frame rate (the first poll only arms the timer).
        for fps in [60u32, 120, 240] {
            let fired = fires(1.0, fps, 10);
            assert!(
                (9..=10).contains(&fired.len()),
                "{fps} FPS fired {} times: {fired:?}",
                fired.len()
            );
        }
        // Zero interval disables the monotonic clock as well.
        let mut timer = AutosaveTimer::new();
        timer.set_interval(0.0);
        assert!(!timer.poll_monotonic(0));
        assert!(!timer.poll_monotonic(1_000_000));
        // The injected clock overrides the system clock.
        let mut timer = AutosaveTimer::new();
        timer.set_now_ms(Some(5_000));
        assert_eq!(timer.now_ms(), 5_000);
        timer.set_interval(2.0);
        assert!(!timer.poll_monotonic(timer.now_ms()));
        timer.set_now_ms(Some(6_999));
        assert!(!timer.poll_monotonic(timer.now_ms()));
        timer.set_now_ms(Some(7_000));
        assert!(timer.poll_monotonic(timer.now_ms()));
        // Switching clocks re-arms instead of firing on the old phase.
        assert!(!timer.poll(0));
        assert!(!timer.poll(119));
        assert!(timer.poll(120));
        assert_eq!(timer.clock(), Some(AutosaveClock::SimulationTicks));
        assert!(!timer.poll_monotonic(100_000));
        assert_eq!(timer.clock(), Some(AutosaveClock::Monotonic));
        assert_eq!(timer.phase_ms(), Some(100_000));
        assert_eq!(timer.phase(), None);
    }

    /// Plan 101A/A1: the world-thread window (1059 -> 1060 -> 1060 -> 1120).
    /// A pure `due_at` check triggers the safe boundary; `arm_tick` never
    /// consumes the due event, so the single `poll` at the boundary saves once
    /// per period (two requests in the sequence), including a zero-step frame
    /// and a jump over three periods.
    #[test]
    fn due_event_is_never_lost_in_the_world_thread_window() {
        let mut timer = AutosaveTimer::new();
        timer.set_interval(1.0);
        timer.arm_tick(1000);
        assert!(!timer.due_at(1059), "59 ticks: not due");
        // Frame publishing 1060: pure check is due, arm does not advance.
        timer.arm_tick(1060);
        assert!(timer.due_at(1060));
        assert_eq!(timer.phase(), Some(1000), "arm_tick never consumes the due moment");
        // The boundary poll consumes it once.
        assert!(timer.poll(1060));
        assert_eq!(timer.phase(), Some(1060));
        assert!(!timer.poll(1060), "same tick zero-step frame does not fire twice");
        assert!(!timer.due_at(1060));
        assert!(!timer.poll(1060));
        // A three-period jump fires exactly once and resumes from the new tick.
        timer.arm_tick(1120);
        assert!(timer.due_at(1120));
        assert!(timer.poll(1120));
        assert!(!timer.poll(1120));
        assert_eq!(timer.phase(), Some(1120));
        assert!(timer.poll(1300), "jump of three periods fires once");
        assert!(!timer.poll(1300));
        assert_eq!(timer.phase(), Some(1300));
        // The world-epoch reset drops a pending due moment / retry.
        timer.schedule_retry(1300);
        assert!(timer.retry_pending());
        timer.reset_world(50);
        assert!(!timer.retry_pending());
        assert!(!timer.due_at(109));
        assert!(timer.due_at(110));
    }

    #[test]
    fn f9_rearms_the_whole_interval_for_forward_backward_and_same_tick_loads() {
        for restored in [5000, 1550, 1500, 100] {
            let mut timer = AutosaveTimer::new();
            timer.set_interval(10.0);
            assert!(!timer.poll(400));
            assert!(timer.poll(1000));
            assert!(!timer.poll(1550));
            timer.schedule_retry(1550);
            timer.reset_world(restored);
            assert!(!timer.poll(restored));
            assert!(!timer.poll(restored + 599));
            assert!(timer.poll(restored + 600));
        }
    }

    /// Plan 101A/A1: a refused / failed autosave retries a bounded number of
    /// times after a short pause instead of waiting a whole period or losing
    /// the event.
    #[test]
    fn refusal_schedules_a_bounded_retry_with_a_pause() {
        let mut timer = AutosaveTimer::new();
        timer.set_interval(1.0);
        assert!(!timer.poll(1000));
        assert!(timer.poll(1060));
        timer.schedule_retry(1060);
        assert!(timer.retry_pending());
        assert!(!timer.due_at(1074));
        assert!(timer.due_at(1060 + AUTOSAVE_RETRY_PAUSE_TICKS));
        assert!(timer.poll(1060 + AUTOSAVE_RETRY_PAUSE_TICKS));
        timer.schedule_retry(1060 + AUTOSAVE_RETRY_PAUSE_TICKS);
        assert!(timer.due_at(1060 + 2 * AUTOSAVE_RETRY_PAUSE_TICKS));
        assert!(timer.poll(1060 + 2 * AUTOSAVE_RETRY_PAUSE_TICKS));
        timer.schedule_retry(1060 + 2 * AUTOSAVE_RETRY_PAUSE_TICKS);
        assert!(!timer.retry_pending(), "retries are bounded");
        assert!(!timer.due_at(1060 + 3 * AUTOSAVE_RETRY_PAUSE_TICKS));
        // A successful save re-arms the retry budget.
        timer.record_save();
        timer.schedule_retry(2000);
        assert!(timer.retry_pending());
    }
}
