//! Fixed-timestep clock of the first-person player.
//!
//! The player movement (`PlayerController::apply`) integrates acceleration and
//! friction toward the wish velocity and resolves the move with a kinematic
//! capsule controller whose outcome depends on the per-tick displacement, so it
//! has to run on a fixed step regardless of the render frame rate. With the raw
//! variable frame delta the same input moved the player up to twice as fast at
//! 400 FPS as at 60 FPS (and the jump lasted a fraction of a second), which is
//! exactly the "movement and jump depend on FPS" defect.
//!
//! The render camera is interpolated between the previous and the current
//! physics position with [`FixedClock::alpha`] (`remainder / step`), so the
//! 60 Hz physics state still renders smoothly at any frame rate instead of
//! holding each step for several frames (camera judder at 400+ FPS).
//!
//! The scheduling arithmetic itself is the shared rule
//! [`gwe_core::fixed_clock::plan_fixed_steps`] (plan 53 §4 T1): the same function
//! drives the windowed world clock in `gwe_app::sim_app`, so both drivers run the
//! same number of steps and keep the same remainder for the same frame sequence.
//! The rule keeps the fractional remainder below one step at all times, counts
//! the whole steps dropped at the cap and the time cut by the frame limit
//! ([`FixedClock::dropped_steps`], [`FixedClock::dropped_time`]), rejects a
//! non-finite or negative delta (it contributes no time) and never accumulates
//! debt while paused.

use gwe_core::fixed_clock::{
    plan_fixed_steps, sanitize_remainder, DEFAULT_MAX_STEPS_PER_FRAME,
    MAX_FRAME_DT as MAX_FRAME_DT_F64,
};

/// Fixed physics rate of the player (and of the world simulation): 60 Hz.
pub const FIXED_HZ: u32 = 60;

/// Fixed physics step of the player (seconds): 60 Hz, the same rate as the
/// world simulation (`WorldSim`) and the headless stepping.
pub const FIXED_DT: f32 = 1.0 / 60.0;

/// Maximum fixed player steps run inside one render frame (spike guard against
/// a catch-up spiral after a hitch).
pub const MAX_STEPS_PER_FRAME: u32 = DEFAULT_MAX_STEPS_PER_FRAME;

/// Largest real frame delta accepted by the accumulator (seconds).
pub const MAX_FRAME_DT: f32 = MAX_FRAME_DT_F64 as f32;

/// Fixed-step accumulator plus the render interpolation factor.
///
/// The accumulated remainder is always smaller than one fixed step
/// (`0 <= acc < 1 / FIXED_HZ`). Time lost to a hitch — the whole steps skipped at
/// [`MAX_STEPS_PER_FRAME`] and the frame time above [`MAX_FRAME_DT`] — is counted
/// in [`Self::dropped_steps`] and [`Self::dropped_time`] instead of being
/// silently discarded.
#[derive(Clone, Debug, Default)]
pub struct FixedClock {
    /// Real time (seconds) accumulated but not yet simulated (`0 <= acc < step`).
    acc: f64,
    /// Render interpolation factor `acc / step` in `[0, 1)`.
    alpha: f32,
    /// Cumulative whole steps skipped by the cap (diagnostic, not cleared by reset).
    dropped_steps: u64,
    /// Cumulative time dropped by the cap and the frame limit (not cleared by reset).
    dropped_time: f64,
    output_hz: u32,
}

impl FixedClock {
    /// Creates a clock with no accumulated time.
    pub fn new() -> Self {
        Self::default()
    }

    /// Only a frame-bound player needs the software output deadline.
    pub fn set_output_cap(&mut self, hz: u32) {
        self.output_hz = hz;
    }

    pub(crate) fn output_cap(&self) -> u32 {
        self.output_hz
    }

    /// Mirror the owner's single scheduling decision without consuming dt twice.
    pub(crate) fn follow(&mut self, plan: &gwe_core::fixed_clock::FrameSchedule) {
        self.acc = plan.remainder;
        self.alpha = plan.alpha as f32;
        self.dropped_steps += u64::from(plan.dropped_steps);
        self.dropped_time += plan.lost_time();
    }

    /// Adds `frame_dt` real seconds and returns how many fixed steps to run
    /// (bounded by the step limit for the configured output rate).
    ///
    /// A paused frame runs nothing and leaves the residual time and the
    /// interpolation factor frozen (pause never accumulates debt). A non-finite
    /// or negative delta is rejected: it contributes no time and leaves the
    /// state untouched. The time due beyond the step cap of a long hitch is
    /// dropped instead of accumulating a backlog — the fractional remainder is
    /// kept below one step and the loss is counted — and `alpha` always stays in
    /// `[0, 1)`.
    pub fn advance(&mut self, frame_dt: f32, paused: bool) -> u32 {
        let limit = gwe_core::fixed_clock::paced_step_limit(FIXED_HZ, MAX_STEPS_PER_FRAME, self.output_hz);
        let plan = plan_fixed_steps(self.acc, frame_dt, paused, FIXED_HZ, limit);
        self.acc = plan.remainder;
        self.alpha = plan.alpha;
        self.dropped_steps += u64::from(plan.dropped_steps);
        self.dropped_time += plan.dropped_time();
        plan.steps
    }

    /// Render interpolation factor between the previous and the current physics
    /// state: `accumulated / FIXED_DT`, always in `[0, 1)`.
    pub fn alpha(&self) -> f32 {
        self.alpha.clamp(0.0, 1.0 - f32::EPSILON)
    }

    /// Drops the residual time and the interpolation factor (teleport / reset).
    /// The cumulative [`Self::dropped_steps`] / [`Self::dropped_time`] counters
    /// are diagnostics and are kept.
    pub fn reset(&mut self) {
        self.acc = 0.0;
        self.alpha = 0.0;
    }

    /// Residual real time accumulated but not yet simulated (seconds, save
    /// state of plan 44A; additive accessor). Always smaller than one step.
    pub fn accumulator(&self) -> f64 {
        self.acc
    }

    /// Whole fixed steps skipped by the catch-up cap since the clock was created
    /// (cumulative diagnostic counter; not cleared by [`Self::reset`]).
    pub fn dropped_steps(&self) -> u64 {
        self.dropped_steps
    }

    /// Time in seconds not simulated because a frame exceeded
    /// [`MAX_FRAME_DT`] or the catch-up cap (cumulative diagnostic counter; not
    /// cleared by [`Self::reset`]).
    pub fn dropped_time(&self) -> f64 {
        self.dropped_time
    }

    /// Restores the accumulator and interpolation factor from a save
    /// (additive; NaN / out-of-range values are sanitised instead of
    /// panicking: `acc` is clamped to `[0, FIXED_DT)` and `alpha` to `[0, 1)`).
    pub fn restore_state(&mut self, acc: f64, alpha: f32) {
        self.acc = sanitize_remainder(acc, FIXED_HZ);
        self.alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0 - f32::EPSILON)
        } else {
            0.0
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `clock` over a frame-time pattern and returns `(steps, simulated_s)`.
    fn run_pattern(frames: &[f32], paused: bool) -> (u32, f64) {
        let mut clock = FixedClock::new();
        let mut steps = 0u32;
        for &dt in frames {
            let n = clock.advance(dt, paused);
            assert!(
                clock.alpha() >= 0.0 && clock.alpha() < 1.0,
                "alpha {} out of [0, 1)",
                clock.alpha()
            );
            assert!(
                clock.accumulator() >= 0.0 && clock.accumulator() < 1.0 / f64::from(FIXED_HZ),
                "accumulator {} out of [0, step)",
                clock.accumulator()
            );
            steps += n;
        }
        (steps, f64::from(steps) * gwe_core::fixed_clock::fixed_step(FIXED_HZ))
    }

    #[test]
    fn jittery_frame_times_give_the_same_simulated_time() {
        // 4 s of wall time delivered at 60 FPS, 429 FPS (2.33 ms), 15 FPS
        // (66.7 ms) and a jittery 1..40 ms pattern.
        let wall = 4.0f64;
        let patterns: Vec<(&str, Vec<f32>)> = vec![
            ("60fps", vec![1.0 / 60.0; 240]),
            ("429fps", vec![0.00233; 1717]),
            ("15fps", vec![1.0 / 15.0; 60]),
            (
                "jitter",
                (0..300)
                    .map(|i| if i % 2 == 0 { 0.001 } else { 0.0257 })
                    .collect(),
            ),
        ];
        for (name, frames) in patterns {
            let total: f64 = frames.iter().map(|&d| f64::from(d)).sum();
            let (steps, sim) = run_pattern(&frames, false);
            assert!(
                (sim - total).abs() <= f64::from(FIXED_DT) + 1e-6,
                "{name}: simulated {sim:.4} s for {total:.4} s of frames ({steps} steps)"
            );
            assert!(
                (sim - wall).abs() <= 0.15,
                "{name}: simulated {sim:.4} s for {wall} s"
            );
        }
    }

    #[test]
    fn alpha_always_stays_in_unit_interval_and_tracks_the_accumulator() {
        let mut clock = FixedClock::new();
        let mut prev = 0.0f32;
        for i in 0..1200 {
            // 2.33 ms frames (429 FPS) mixed with occasional 10 ms frames.
            let dt = if i % 50 == 0 { 0.010 } else { 0.00233 };
            let steps = clock.advance(dt, false);
            let alpha = clock.alpha();
            assert!((0.0..1.0).contains(&alpha), "alpha {alpha} at frame {i}");
            assert!(steps <= MAX_STEPS_PER_FRAME);
            // Within a frame alpha moves forward by dt / step modulo a wrap
            // when a step was consumed.
            let expected = prev + dt / FIXED_DT - steps as f32;
            assert!(
                (alpha - expected).abs() < 1.0e-4,
                "frame {i}: alpha {alpha} vs expected {expected} (steps {steps})"
            );
            prev = alpha;
        }
    }

    #[test]
    fn paused_frames_do_not_step_or_drift() {
        let mut clock = FixedClock::new();
        // Run to a mid-step accumulator state.
        assert_eq!(clock.advance(0.020, false), 1);
        let alpha_before = clock.alpha();
        assert!(alpha_before > 0.0 && alpha_before < 1.0);
        let acc_before = clock.accumulator();
        // A long pause: no steps, alpha and remainder frozen, no dropped time.
        for _ in 0..600 {
            assert_eq!(clock.advance(1.0 / 60.0, true), 0);
            assert_eq!(clock.alpha(), alpha_before);
            assert_eq!(clock.accumulator(), acc_before);
        }
        assert_eq!(clock.dropped_steps(), 0);
        assert_eq!(clock.dropped_time(), 0.0);
        // Resuming continues exactly where it stopped.
        let n = clock.advance(0.016, false);
        assert!(n >= 1 && n <= 2, "resume ran {n} steps");
        // Invalid frame deltas are rejected and leave the state untouched.
        let acc = clock.accumulator();
        let alpha = clock.alpha();
        assert_eq!(clock.advance(f32::NAN, false), 0);
        assert_eq!(clock.advance(f32::INFINITY, false), 0);
        assert_eq!(clock.advance(-1.0, false), 0);
        assert_eq!(clock.advance(0.0, false), 0);
        assert_eq!(clock.accumulator(), acc);
        assert_eq!(clock.alpha(), alpha);
    }

    #[test]
    fn long_hitch_is_capped_and_surplus_counted() {
        let mut clock = FixedClock::new();
        // 0.25 s frame would be 15 steps: capped at 4, the other 11 dropped.
        let n = clock.advance(0.25, false);
        assert_eq!(n, MAX_STEPS_PER_FRAME);
        assert_eq!(clock.dropped_steps(), 11);
        assert!((clock.dropped_time() - 11.0 / 60.0).abs() < 1.0e-12);
        // The fractional remainder is kept (it is below one step, so alpha ~ 0)
        // instead of being zeroed by the cap.
        assert!(clock.accumulator() < 1.0e-9, "acc {}", clock.accumulator());
        assert!(clock.alpha() < 1.0e-6, "alpha {}", clock.alpha());
        // The next normal frame does not replay the dropped backlog.
        let n = clock.advance(1.0 / 60.0, false);
        assert_eq!(n, 1);
        assert_eq!(clock.dropped_steps(), 11);
    }

    #[test]
    fn a_multi_second_stop_counts_frame_limit_and_cap_losses() {
        let mut clock = FixedClock::new();
        assert_eq!(clock.advance(5.0, false), MAX_STEPS_PER_FRAME);
        // 4.75 s cut by MAX_FRAME_DT plus 11 whole steps (0.183333 s) at the cap.
        assert!((clock.dropped_time() - 4.933_333_333_333_333).abs() < 1.0e-9);
        assert_eq!(clock.dropped_steps(), 11);
        assert_eq!(clock.advance(1.0 / 60.0, false), 1);
    }

    #[test]
    fn cap_keeps_the_fractional_remainder_instead_of_zeroing_it() {
        let mut clock = FixedClock::new();
        // 5 ms does not reach a step and stays in the remainder.
        assert_eq!(clock.advance(0.005, false), 0);
        assert!((clock.accumulator() - f64::from(0.005f32)).abs() < 1.0e-15);
        // 100 ms = 6 steps due: 4 run, 2 dropped, the 5 ms fraction survives.
        assert_eq!(clock.advance(0.100, false), 4);
        assert_eq!(clock.dropped_steps(), 2);
        assert!(
            (clock.accumulator() - 0.005).abs() < 1.0e-8,
            "acc {}",
            clock.accumulator()
        );
        assert!((clock.alpha() - 0.30).abs() < 1.0e-5, "alpha {}", clock.alpha());
        // 8 ms more (13 ms total) still does not reach a step; the old zeroing
        // rule would have dropped the 5 ms for good.
        assert_eq!(clock.advance(0.008, false), 0);
        assert!(
            (clock.accumulator() - 0.013).abs() < 1.0e-8,
            "acc {}",
            clock.accumulator()
        );
        // 8 ms more (21 ms) reaches exactly one step.
        assert_eq!(clock.advance(0.008, false), 1);
    }

    #[test]
    fn reset_clears_remainder_and_keeps_the_dropped_counters() {
        let mut clock = FixedClock::new();
        assert_eq!(clock.advance(0.005, false), 0);
        assert_eq!(clock.advance(0.100, false), 4);
        assert_eq!(clock.dropped_steps(), 2);
        clock.reset();
        assert_eq!(clock.accumulator(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        assert_eq!(clock.dropped_steps(), 2);
        assert!(clock.dropped_time() > 0.0);
        // A clean clock after reset: a 1/60 s frame is exactly one step.
        assert_eq!(clock.advance(1.0 / 60.0, false), 1);
    }

    #[test]
    fn restore_state_round_trips_and_sanitises() {
        let mut clock = FixedClock::new();
        clock.restore_state(0.005, 0.30);
        assert!((clock.accumulator() - 0.005).abs() < 1.0e-12);
        assert!((clock.alpha() - 0.30).abs() < 1.0e-6);
        // A zero-length frame keeps the restored state.
        assert_eq!(clock.advance(0.0, false), 0);
        assert!((clock.accumulator() - 0.005).abs() < 1.0e-12);

        // The stored remainder must stay below one step: an old or corrupted
        // value is clamped, not replayed as a burst of steps.
        clock.restore_state(0.25, 0.5);
        assert!(clock.accumulator() < 1.0 / f64::from(FIXED_HZ));
        assert_eq!(clock.advance(0.0, false), 0);
        assert!(clock.alpha() >= 0.0 && clock.alpha() < 1.0);

        // Non-finite / negative values fall back to zero instead of panicking.
        clock.restore_state(f64::NAN, f32::NAN);
        assert_eq!(clock.accumulator(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        clock.restore_state(-1.0, 2.0);
        assert_eq!(clock.accumulator(), 0.0);
        assert!(clock.alpha() < 1.0);
    }

    #[test]
    fn hundred_then_eight_ms_matches_the_shared_rule() {
        // Review 52 §3.1: frame 1 is 100 ms (6 steps due, capped to 4), frame 2
        // is 8 ms. The player clock runs 4 steps, then 0: the dropped 2 steps
        // never replay and the 8 ms is carried as the remainder.
        let mut clock = FixedClock::new();
        assert_eq!(clock.advance(0.1, false), MAX_STEPS_PER_FRAME);
        assert_eq!(clock.dropped_steps(), 2);
        assert_eq!(clock.advance(0.008, false), 0);
        assert!((clock.accumulator() - 0.008).abs() < 1.0e-8);
        assert!((clock.alpha() - 0.48).abs() < 1.0e-5);
    }
}
