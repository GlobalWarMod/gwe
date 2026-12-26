//! Shared fixed-timestep scheduling rule (plan 53 §4 T1, plan 52 §3.1).
//!
//! Two drivers turned a real frame delta into a number of fixed steps, each with its
//! own copy of the accumulator arithmetic:
//!
//! * the player clock [`gwe_net_session::player_clock::FixedClock`] (offline player and
//!   the network client's self-prediction);
//! * the windowed world clock `gwe_app::sim_app::SimRuntime` (`--play --sim`).
//!
//! For the same frame sequence they could take a different number of steps: the old
//! player clock zeroed the whole remainder once 4 steps were due, the old world
//! accumulator kept up to one extra step, and the step constant was evaluated once as
//! `f32` and once as `f64`. [`plan_fixed_steps`] is the single rule both consumers now
//! call, with one precision path (`f64` seconds, `f32` only at the interface).
//!
//! # Rule
//!
//! Inputs: the carried remainder `remainder` (seconds), the real frame delta
//! `frame_dt` (`f32`, seconds), the pause flag `paused`, the fixed rate `hz` (hertz)
//! and the catch-up cap `max_steps` (fixed steps per frame).
//!
//! | Input | Effect |
//! |---|---|
//! | `paused == true` | No time is added and no step runs: the remainder and the interpolation factor stay exactly as they were, time dropped counters stay zero. Pause never accumulates debt. |
//! | `frame_dt` is NaN, ±INF or `<= 0` | Rejected: the delta contributes `0` s (the carried remainder is still scheduled, which yields `0` steps for a valid remainder). No state is corrupted and no time is counted as dropped. |
//! | `frame_dt > MAX_FRAME_DT` (`0.25` s) | Clamped to `MAX_FRAME_DT`; the excess is reported in [`StepPlan::over_limit_time`]. |
//! | `hz == 0` | Treated as `1` Hz (`step = 1` s), so the rule never divides by zero or panics. |
//! | `max_steps == 0` | No step may run; every due whole step is reported in [`StepPlan::dropped_steps`]. |
//!
//! Every whole step that is due — executed or dropped — is consumed from the carried
//! time, so the returned [`StepPlan::remainder`] is always smaller than one step
//! (`0 <= remainder < step`) and the render factor [`StepPlan::alpha`] is always in
//! `[0, 1)`. Time is conserved:
//!
//! ```text
//! carried_remainder + accepted_dt
//!     == steps * step + dropped_steps * step + new_remainder
//! ```
//!
//! Nothing is discarded silently: the time skipped at the cap is
//! [`StepPlan::dropped_step_time`] (`dropped_steps * step`), the time cut off by the
//! frame limit is [`StepPlan::over_limit_time`], their sum is
//! [`StepPlan::dropped_time`].
//!
//! The function performs no allocation and returns a [`StepPlan`] by value.

/// Largest real frame delta accepted by the rule (seconds). Time above it is dropped
/// and reported in [`StepPlan::over_limit_time`].
pub const MAX_FRAME_DT: f64 = 0.25;

/// Catch-up cap of the local windowed drivers: at most 4 fixed steps per frame at
/// 60 Hz (plan 53 §4).
pub const DEFAULT_MAX_STEPS_PER_FRAME: u32 = 4;

/// Fixed step of `hz` hertz in seconds: `1 / hz` computed once in `f64`
/// (`hz == 0` is treated as 1 Hz).
pub fn fixed_step(hz: u32) -> f64 {
    1.0 / hz.max(1) as f64
}

/// Sanitises a stored remainder: non-finite, negative or `-0.0` becomes `0`; anything
/// else is clamped to `[0, step)` (the largest `f64` strictly below one step).
pub fn sanitize_remainder(remainder: f64, hz: u32) -> f64 {
    if !(remainder > 0.0) {
        return 0.0;
    }
    let cap = fixed_step(hz) * (1.0 - f64::EPSILON);
    if remainder > cap {
        cap
    } else {
        remainder
    }
}

/// Render interpolation factor of a remainder: `remainder / step`, always in `[0, 1)`.
pub fn interpolation_alpha(remainder: f64, hz: u32) -> f32 {
    let step = fixed_step(hz);
    let ratio = sanitize_remainder(remainder, hz) / step;
    (ratio as f32).clamp(0.0, 1.0 - f32::EPSILON)
}

/// Result of one fixed-step scheduling decision made by [`plan_fixed_steps`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepPlan {
    /// Fixed steps to execute this frame (`0..=max_steps`).
    pub steps: u32,
    /// Time carried into the next frame, seconds (`0 <= remainder < step`).
    pub remainder: f64,
    /// Render interpolation factor `remainder / step`, always in `[0, 1)`.
    pub alpha: f32,
    /// Whole steps that were due above the catch-up cap and are intentionally skipped.
    pub dropped_steps: u32,
    /// Frame delta rejected by the [`MAX_FRAME_DT`] clamp (seconds).
    pub over_limit_time: f64,
    /// Time of the dropped whole steps (`dropped_steps * step`, seconds).
    pub dropped_step_time: f64,
    /// Frame delta accepted into the accumulator this call (seconds, `0` when paused
    /// or when the delta was invalid, at most [`MAX_FRAME_DT`]).
    pub accepted_dt: f64,
    /// Step duration of the requested rate (`1 / hz`, seconds).
    pub step: f64,
}

impl StepPlan {
    /// Total time not simulated by this decision: frame time above [`MAX_FRAME_DT`]
    /// plus the whole steps skipped at the catch-up cap (seconds).
    pub fn dropped_time(&self) -> f64 {
        self.over_limit_time + self.dropped_step_time
    }

    /// Simulated time of the steps to run (`steps * step`, seconds).
    pub fn simulated_time(&self) -> f64 {
        f64::from(self.steps) * self.step
    }
}

/// The single fixed-step rule of the engine (plan 53 §4 T1).
///
/// `remainder` is the carried remainder of the previous call (seconds), `frame_dt`
/// the real frame delta (`f32` seconds), `paused` the pause flag, `hz` the fixed rate
/// in hertz and `max_steps` the catch-up cap in steps per frame. See the module
/// documentation for the full rule table; the invariants are
/// `0 <= remainder < 1 / hz`, `0 <= alpha < 1`, `steps <= max_steps` and
/// `carried + accepted_dt == (steps + dropped_steps) * step + remainder`.
pub fn plan_fixed_steps(
    remainder: f64,
    frame_dt: f32,
    paused: bool,
    hz: u32,
    max_steps: u32,
) -> StepPlan {
    let step = fixed_step(hz);
    let carried = sanitize_remainder(remainder, hz);

    // A paused frame never accumulates debt; an invalid delta contributes no time.
    let (accepted_dt, over_limit_time) = if paused || !frame_dt.is_finite() || frame_dt <= 0.0 {
        (0.0, 0.0)
    } else {
        let dt = f64::from(frame_dt);
        let accepted = dt.min(MAX_FRAME_DT);
        (accepted, dt - accepted)
    };

    let total = carried + accepted_dt;
    let due_ratio = total / step;
    let due = if due_ratio.is_finite() && due_ratio > 0.0 {
        due_ratio.floor().min(f64::from(u32::MAX)) as u64
    } else {
        0
    };
    let steps = due.min(u64::from(max_steps));
    let dropped_steps = due - steps;

    // Consume every whole step, executed or dropped, and carry only the fraction.
    let remainder_new = sanitize_remainder(total - due as f64 * step, hz);
    let alpha = interpolation_alpha(remainder_new, hz);

    let plan = StepPlan {
        steps: steps as u32,
        remainder: remainder_new,
        alpha,
        dropped_steps: dropped_steps.min(u64::from(u32::MAX)) as u32,
        over_limit_time,
        dropped_step_time: dropped_steps as f64 * step,
        accepted_dt,
        step,
    };
    debug_assert!(plan.remainder >= 0.0 && plan.remainder < step);
    debug_assert!(plan.alpha >= 0.0 && plan.alpha < 1.0);
    debug_assert!(plan.steps <= max_steps);
    debug_assert!(
        (total - (steps + dropped_steps) as f64 * step - plan.remainder).abs() <= 1.0e-12,
        "fixed-step time is not conserved: total {total}, steps {}, dropped {}, remainder {}",
        plan.steps,
        plan.dropped_steps,
        plan.remainder
    );
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared post-conditions of every decision for a valid carried remainder.
    fn check_invariants(plan: &StepPlan, carried: f64, max_steps: u32) {
        assert!(plan.steps <= max_steps, "steps {} > cap {max_steps}", plan.steps);
        assert!(
            plan.remainder >= 0.0 && plan.remainder < plan.step,
            "remainder {} outside [0, {})",
            plan.remainder,
            plan.step
        );
        assert!(
            (0.0..1.0).contains(&plan.alpha),
            "alpha {} outside [0, 1)",
            plan.alpha
        );
        assert!(plan.accepted_dt >= 0.0 && plan.accepted_dt <= MAX_FRAME_DT);
        assert!(plan.over_limit_time >= 0.0);
        let consumed = f64::from(plan.steps + plan.dropped_steps) * plan.step;
        let residual = carried + plan.accepted_dt - consumed;
        assert!(
            (plan.remainder - residual).abs() <= 1.0e-12,
            "time not conserved: carried {carried} + accepted {} != consumed {consumed} + remainder {}",
            plan.accepted_dt,
            plan.remainder
        );
    }

    #[test]
    fn rule_table_covers_empty_and_carried_remainder() {
        const MAX: u32 = 4;
        // (carried remainder, frame dt ms, expected steps, expected dropped steps,
        // expected alpha)
        let cases: &[(f64, f32, u32, u32, f32)] = &[
            (0.0, 0.0, 0, 0, 0.0),
            (0.0, 8.0, 0, 0, 0.48),
            (0.0, 17.0, 1, 0, 0.02),
            (0.0, 33.0, 1, 0, 0.98),
            (0.0, 67.0, 4, 0, 0.02),
            (0.0, 100.0, 4, 2, 0.0),
            (0.0, 250.0, 4, 11, 0.0),
            (0.005, 0.0, 0, 0, 0.30),
            (0.005, 8.0, 0, 0, 0.78),
            (0.005, 17.0, 1, 0, 0.32),
            (0.005, 33.0, 2, 0, 0.28),
            (0.005, 67.0, 4, 0, 0.32),
            (0.005, 100.0, 4, 2, 0.30),
            (0.005, 250.0, 4, 11, 0.30),
        ];
        for &(carried, ms, steps, dropped, alpha) in cases {
            let dt = ms / 1000.0;
            let plan = plan_fixed_steps(carried, dt, false, 60, MAX);
            let label = format!("carried {carried} s + {ms} ms");
            assert_eq!(plan.steps, steps, "{label}: steps");
            assert_eq!(plan.dropped_steps, dropped, "{label}: dropped steps");
            assert!(
                (plan.alpha - alpha).abs() < 1.0e-5,
                "{label}: alpha {} vs {alpha}",
                plan.alpha
            );
            assert_eq!(plan.over_limit_time, 0.0, "{label}: over limit");
            assert!(
                (plan.dropped_step_time - dropped as f64 / 60.0).abs() < 1.0e-12,
                "{label}: dropped step time {}",
                plan.dropped_step_time
            );
            assert_eq!(
                plan.accepted_dt,
                f64::from(dt),
                "{label}: accepted delta"
            );
            check_invariants(&plan, carried, MAX);
        }
    }

    #[test]
    fn long_stop_caps_steps_and_counts_all_dropped_time() {
        for stop in [1.0f32, 5.0, 1000.0] {
            let plan = plan_fixed_steps(0.0, stop, false, 60, 4);
            assert_eq!(plan.steps, 4, "stop {stop}");
            assert_eq!(plan.dropped_steps, 11, "stop {stop}");
            assert!(
                (plan.over_limit_time - (f64::from(stop) - MAX_FRAME_DT)).abs() < 1.0e-12,
                "stop {stop}: over limit {}",
                plan.over_limit_time
            );
            assert!(
                (plan.dropped_step_time - 11.0 / 60.0).abs() < 1.0e-12,
                "stop {stop}: dropped step time {}",
                plan.dropped_step_time
            );
            let expected_dropped = f64::from(stop) - 4.0 / 60.0 - plan.remainder;
            assert!(
                (plan.dropped_time() - expected_dropped).abs() < 1.0e-9,
                "stop {stop}: dropped {} vs {expected_dropped}",
                plan.dropped_time()
            );
            // The backlog is gone: the next normal frame runs exactly one step.
            let next = plan_fixed_steps(plan.remainder, 1.0 / 60.0, false, 60, 4);
            assert_eq!(next.steps, 1, "stop {stop}: next 1/60 s frame");
            assert_eq!(next.dropped_steps, 0);
            check_invariants(&plan, 0.0, 4);
        }
        // A 5 s stop: 4 steps run (0.066667 s), 11 whole steps dropped (0.183333 s),
        // 4.75 s cut by the frame limit, remainder below one step.
        let plan = plan_fixed_steps(0.0, 5.0, false, 60, 4);
        assert!((plan.over_limit_time - 4.75).abs() < 1.0e-12);
        assert!((plan.dropped_time() - 4.933_333_333_333_333).abs() < 1.0e-9);
        assert!((plan.simulated_time() + plan.dropped_time() + plan.remainder - 5.0).abs() < 1.0e-9);
    }

    #[test]
    fn invalid_frame_delta_is_rejected_without_corrupting_state() {
        let carried = 0.005;
        let reference = plan_fixed_steps(carried, 0.008, false, 60, 4);
        for bad in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -1.0,
            -0.0,
            -1.0e9,
        ] {
            let plan = plan_fixed_steps(carried, bad, false, 60, 4);
            assert_eq!(plan.steps, 0, "{bad}: steps");
            assert_eq!(plan.dropped_steps, 0, "{bad}: dropped");
            assert_eq!(plan.accepted_dt, 0.0, "{bad}: accepted");
            assert_eq!(plan.over_limit_time, 0.0, "{bad}: over limit");
            assert_eq!(plan.dropped_time(), 0.0, "{bad}: dropped time");
            assert_eq!(plan.remainder, carried, "{bad}: remainder");
            assert!(
                (plan.alpha - 0.30).abs() < 1.0e-5,
                "{bad}: alpha {}",
                plan.alpha
            );
            // The following valid frame behaves as if the bad frame never happened.
            let after = plan_fixed_steps(plan.remainder, 0.008, false, 60, 4);
            assert_eq!(after, reference, "{bad}: next frame differs");
        }
    }

    #[test]
    fn hundred_then_eight_ms_runs_four_steps_then_keeps_the_fraction() {
        let first = plan_fixed_steps(0.0, 0.1, false, 60, 4);
        assert_eq!(first.steps, 4);
        assert_eq!(first.dropped_steps, 2);
        assert!(first.remainder < 1.0e-8, "remainder {}", first.remainder);
        assert!(first.alpha < 1.0e-5, "alpha {}", first.alpha);

        let second = plan_fixed_steps(first.remainder, 0.008, false, 60, 4);
        assert_eq!(second.steps, 0, "the dropped steps must not replay");
        assert_eq!(second.dropped_steps, 0);
        assert!(
            (second.remainder - 0.008).abs() < 1.0e-8,
            "remainder {}",
            second.remainder
        );
        assert!((second.alpha - 0.48).abs() < 1.0e-5, "alpha {}", second.alpha);

        // Identical to a clock that only ever saw the 8 ms frame.
        let fresh = plan_fixed_steps(0.0, 0.008, false, 60, 4);
        assert!((second.remainder - fresh.remainder).abs() < 1.0e-8);
        assert!((second.alpha - fresh.alpha).abs() < 1.0e-6);
        check_invariants(&first, 0.0, 4);
        check_invariants(&second, first.remainder, 4);
    }

    #[test]
    fn regular_frame_rates_do_not_drift() {
        for frames_per_second in [60u32, 120, 240] {
            let frames = 10_000u32;
            let dt = 1.0f32 / frames_per_second as f32;
            let mut remainder = 0.0;
            let mut steps = 0u64;
            for frame in 0..frames {
                let plan = plan_fixed_steps(remainder, dt, false, 60, 4);
                assert!(
                    (0.0..1.0).contains(&plan.alpha),
                    "{frames_per_second} fps frame {frame}: alpha {}",
                    plan.alpha
                );
                assert_eq!(
                    plan.dropped_steps, 0,
                    "{frames_per_second} fps frame {frame} hit the cap"
                );
                check_invariants(&plan, remainder, 4);
                remainder = plan.remainder;
                steps += u64::from(plan.steps);
            }
            let total = f64::from(dt) * f64::from(frames);
            let simulated = steps as f64 * fixed_step(60);
            assert!(
                (simulated + remainder - total).abs() <= 1.0e-9 + total * 1.0e-12,
                "{frames_per_second} fps: simulated {simulated} + remainder {remainder} vs total {total}"
            );
            let expected = (total / fixed_step(60)).floor();
            assert!(
                (steps as f64 - expected).abs() <= 1.0,
                "{frames_per_second} fps: {steps} steps vs expected {expected}"
            );
        }
    }

    #[test]
    fn other_fixed_rates_do_not_drift() {
        for hz in [30u32, 60, 120, 240] {
            let frames = 6_000u32;
            let dt = 1.0f32 / 60.0;
            let mut remainder = 0.0;
            let mut steps = 0u64;
            for _ in 0..frames {
                let plan = plan_fixed_steps(remainder, dt, false, hz, 8);
                assert_eq!(plan.dropped_steps, 0, "{hz} Hz: cap hit");
                check_invariants(&plan, remainder, 8);
                remainder = plan.remainder;
                steps += u64::from(plan.steps);
            }
            let total = f64::from(dt) * f64::from(frames);
            let simulated = steps as f64 * fixed_step(hz);
            assert!(
                (simulated + remainder - total).abs() <= 1.0e-9 + total * 1.0e-12,
                "{hz} Hz: simulated {simulated} + remainder {remainder} vs total {total}"
            );
            let expected = (total * f64::from(hz)).floor();
            assert!(
                (steps as f64 - expected).abs() <= 1.0,
                "{hz} Hz: {steps} steps vs expected {expected}"
            );
        }
    }

    #[test]
    fn pause_never_accumulates_debt() {
        let frames = [0.008f32, 0.017, 0.033, 0.067, 0.008, 0.004, 0.021];
        let mut paused_remainder = 0.0;
        let mut reference_remainder = 0.0;
        let mut paused_steps = 0u64;
        let mut reference_steps = 0u64;
        for _ in 0..3 {
            for &dt in &frames {
                let reference = plan_fixed_steps(reference_remainder, dt, false, 60, 4);
                reference_remainder = reference.remainder;
                reference_steps += u64::from(reference.steps);

                let mut remainder = paused_remainder;
                for _ in 0..16 {
                    let paused = plan_fixed_steps(remainder, 1.0, true, 60, 4);
                    assert_eq!(paused.steps, 0);
                    assert_eq!(paused.dropped_steps, 0);
                    assert_eq!(paused.accepted_dt, 0.0);
                    assert_eq!(paused.over_limit_time, 0.0);
                    assert_eq!(paused.dropped_time(), 0.0);
                    assert_eq!(paused.remainder, remainder, "pause moved the remainder");
                    assert_eq!(paused.alpha, interpolation_alpha(remainder, 60));
                    remainder = paused.remainder;
                }
                let resumed = plan_fixed_steps(remainder, dt, false, 60, 4);
                paused_remainder = resumed.remainder;
                paused_steps += u64::from(resumed.steps);
                assert_eq!(resumed, reference, "resume must match the un-paused run");
            }
        }
        assert_eq!(paused_steps, reference_steps);
        assert_eq!(paused_remainder, reference_remainder);
    }

    #[test]
    fn alpha_is_always_in_unit_interval_near_step_boundaries() {
        let step = fixed_step(60);
        for i in 0..200u32 {
            let carried = step * (f64::from(i) / 200.0);
            for j in 0..60u32 {
                let dt = (step * f64::from(j) / 60.0) as f32;
                let plan = plan_fixed_steps(carried, dt, false, 60, 4);
                assert!(
                    (0.0..1.0).contains(&plan.alpha),
                    "carried {carried} dt {dt}: alpha {}",
                    plan.alpha
                );
                assert!(plan.remainder >= 0.0 && plan.remainder < step);
                check_invariants(&plan, carried, 4);
            }
        }
        // The top of the representable range still maps below 1.
        let top = step * (1.0 - f64::EPSILON);
        let alpha = interpolation_alpha(top, 60);
        assert!((0.0..1.0).contains(&alpha), "top alpha {alpha}");
        // Sanitiser: NaN, negative, infinity and above-one-step values.
        assert_eq!(sanitize_remainder(f64::NAN, 60), 0.0);
        assert_eq!(sanitize_remainder(f64::NEG_INFINITY, 60), 0.0);
        assert_eq!(sanitize_remainder(-0.5, 60), 0.0);
        assert_eq!(sanitize_remainder(-0.0, 60), 0.0);
        assert_eq!(sanitize_remainder(f64::INFINITY, 60), top);
        assert!(sanitize_remainder(step, 60) < step);
        assert!(sanitize_remainder(0.25, 60) < step);
    }

    #[test]
    fn zero_rate_and_zero_cap_are_handled() {
        // hz == 0 behaves as 1 Hz and never divides by zero.
        let plan = plan_fixed_steps(0.0, 0.25, false, 0, 4);
        assert_eq!(plan.step, 1.0);
        assert_eq!(plan.steps, 0);
        assert_eq!(plan.dropped_steps, 0);
        assert!((plan.remainder - 0.25).abs() < 1.0e-12);
        assert!((plan.alpha - 0.25).abs() < 1.0e-7);

        // max_steps == 0 runs nothing and reports every due step as dropped.
        let plan = plan_fixed_steps(0.0, 0.1, false, 60, 0);
        assert_eq!(plan.steps, 0);
        assert_eq!(plan.dropped_steps, 6);
        assert!((plan.dropped_step_time - 0.1).abs() < 1.0e-12);
        assert!(plan.remainder < 1.0e-8, "remainder {}", plan.remainder);
        assert_eq!(plan.over_limit_time, 0.0);
        check_invariants(&plan, 0.0, 0);
    }
}
