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
//! physics position with [`FixedClock::alpha`] (`accumulator / step`), so the
//! 60 Hz physics state still renders smoothly at any frame rate instead of
//! holding each step for several frames (camera judder at 400+ FPS).

/// Fixed physics step of the player (seconds): 60 Hz, the same rate as the
/// world simulation (`WorldSim`) and the headless stepping.
pub const FIXED_DT: f32 = 1.0 / 60.0;

/// Maximum fixed player steps run inside one render frame (spike guard against
/// a catch-up spiral after a hitch).
pub const MAX_STEPS_PER_FRAME: u32 = 4;

/// Largest real frame delta accepted by the accumulator (seconds).
pub const MAX_FRAME_DT: f32 = 0.25;

/// Fixed-step accumulator plus the render interpolation factor.
#[derive(Clone, Debug, Default)]
pub struct FixedClock {
    /// Real time (seconds) accumulated but not yet simulated (`0 <= acc < FIXED_DT`).
    acc: f64,
    /// Render interpolation factor `acc / FIXED_DT` in `[0, 1)`.
    alpha: f32,
}

impl FixedClock {
    /// Creates a clock with no accumulated time.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `frame_dt` real seconds and returns how many fixed steps to run
    /// (`0..=MAX_STEPS_PER_FRAME`).
    ///
    /// A paused frame runs nothing and leaves the residual time and the
    /// interpolation factor frozen. The time due beyond the step cap of a long
    /// hitch is dropped instead of accumulating a backlog, and `alpha` always
    /// stays in `[0, 1)`.
    pub fn advance(&mut self, frame_dt: f32, paused: bool) -> u32 {
        if paused || !frame_dt.is_finite() || frame_dt <= 0.0 {
            return 0;
        }
        let step = f64::from(FIXED_DT);
        self.acc += f64::from(frame_dt.min(MAX_FRAME_DT));
        let due = (self.acc / step).floor().max(0.0) as u32;
        let steps = due.min(MAX_STEPS_PER_FRAME);
        if due >= MAX_STEPS_PER_FRAME {
            // Hitch: drop the surplus instead of catching up for several frames.
            self.acc = 0.0;
        } else {
            self.acc = (self.acc - f64::from(steps) * step).max(0.0);
        }
        self.alpha = (self.acc / step).clamp(0.0, 1.0) as f32;
        steps
    }

    /// Render interpolation factor between the previous and the current physics
    /// state: `accumulated / FIXED_DT`, always in `[0, 1)`.
    pub fn alpha(&self) -> f32 {
        self.alpha.clamp(0.0, 1.0 - f32::EPSILON)
    }

    /// Drops the residual time and the interpolation factor (teleport / reset).
    pub fn reset(&mut self) {
        self.acc = 0.0;
        self.alpha = 0.0;
    }

    /// Residual real time accumulated but not yet simulated (seconds, save
    /// state of plan 44A; additive accessor).
    pub fn accumulator(&self) -> f64 {
        self.acc
    }

    /// Restores the accumulator and interpolation factor from a save
    /// (additive; NaN / out-of-range values are sanitised instead of
    /// panicking: `acc` is clamped to `[0, FIXED_DT)` and `alpha` to `[0, 1)`).
    pub fn restore_state(&mut self, acc: f64, alpha: f32) {
        let step = f64::from(FIXED_DT);
        self.acc = if acc.is_finite() {
            acc.clamp(0.0, step * (1.0 - 1.0e-9))
        } else {
            0.0
        };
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
            steps += n;
        }
        (steps, f64::from(steps) * f64::from(FIXED_DT))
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
            // Within a frame alpha moves forward by dt / FIXED_DT modulo a wrap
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
        // A long pause: no steps, alpha frozen.
        for _ in 0..600 {
            assert_eq!(clock.advance(1.0 / 60.0, true), 0);
            assert_eq!(clock.alpha(), alpha_before);
        }
        // Resuming continues exactly where it stopped.
        let n = clock.advance(0.016, false);
        assert!(n >= 1 && n <= 2, "resume ran {n} steps");
        // Invalid frame deltas are ignored.
        assert_eq!(clock.advance(f32::NAN, false), 0);
        assert_eq!(clock.advance(-1.0, false), 0);
        assert_eq!(clock.advance(0.0, false), 0);
    }

    #[test]
    fn long_hitch_is_capped_and_surplus_dropped() {
        let mut clock = FixedClock::new();
        // 0.25 s frame would be 15 steps: capped at 4, the rest dropped.
        let n = clock.advance(0.25, false);
        assert_eq!(n, MAX_STEPS_PER_FRAME);
        assert_eq!(clock.alpha(), 0.0);
        // The next normal frame does not replay the dropped backlog.
        let n = clock.advance(1.0 / 60.0, false);
        assert_eq!(n, 1);
    }
}
