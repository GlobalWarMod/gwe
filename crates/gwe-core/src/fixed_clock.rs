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

// ---------------------------------------------------------------------------
// Plan 62 §4 T1: the single clock owner of a world
// ---------------------------------------------------------------------------
//
// `plan_fixed_steps` is the shared arithmetic; a driver that only calls it still
// has to own the carried remainder, the tick numbers and the lost time on its
// own. Three drivers did that separately (world `SimRuntime`, player clock,
// `weapon_app`), and the weapon driver dropped the whole remainder once the
// catch-up cap was reached: for a 90 ms frame at 60 Hz with a cap of 4 the
// world kept 6.667 ms of remainder and ran one more step in the next 11 ms
// frame, the weapon zeroed the remainder and ran none (4 + 0 vs 4 + 1).
//
// [`FixedClock`] is the one owner: it takes the raw real frame delta and the
// pause policy, keeps the remainder, the tick numbers and the lost time, and
// hands out a [`FrameSchedule`] — the exact number of fixed steps to run this
// frame, their tick numbers, the remainder and the interpolation [`alpha`].
// Every phase of the frame (player, actions, world physics) runs exactly the
// ticks of that schedule, so for one input tape every consumer runs the same
// steps with the same numbers.

/// Pause policy of a clock owner for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PausePolicy {
    /// The clock runs: the frame delta is accounted and due steps are scheduled.
    #[default]
    Run,
    /// Time is frozen (menu / released cursor / paused local game): the delta is
    /// not accounted, no step is due, the remainder and the interpolation factor
    /// stay exactly as they are and no time is reported as dropped. Resuming
    /// picks up from the same remainder (pause never accumulates debt).
    Hold,
}

impl PausePolicy {
    /// `true` for [`PausePolicy::Hold`].
    pub fn is_held(self) -> bool {
        matches!(self, Self::Hold)
    }

    /// Policy of a boolean pause flag (`true` = paused).
    pub fn from_paused(paused: bool) -> Self {
        if paused {
            Self::Hold
        } else {
            Self::Run
        }
    }
}

/// One scheduling decision of a [`FixedClock`]: what the frame must simulate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameSchedule {
    /// Fixed steps to execute this frame (`0..=max_steps`).
    pub steps: u32,
    /// Tick number of the first step to run (`tick_before + 1`). Only executed
    /// when `steps > 0`; always `>= 1`.
    pub first_tick: u64,
    /// Tick number of the last step to run, equal to [`FixedClock::tick`] after
    /// the frame (`tick_before + steps`).
    pub last_tick: u64,
    /// Whole steps that were due above the catch-up cap and are skipped.
    pub dropped_steps: u32,
    /// Time carried into the next frame, seconds (`0 <= remainder < step`).
    pub remainder: f64,
    /// Render interpolation factor `remainder / step`, always in `[0, 1)`.
    pub alpha: f32,
    /// Step duration of the clock rate (`1 / hz`, seconds).
    pub step: f64,
    /// Frame delta accepted into the accumulator this call (seconds, `0` when
    /// held or when the delta was invalid, at most [`MAX_FRAME_DT`]).
    pub accepted_dt: f64,
    /// Part of the raw frame delta cut off by the [`MAX_FRAME_DT`] clamp
    /// (seconds); a long hitch is clipped and reported, never silently dropped.
    pub clipped_time: f64,
    /// Time of the whole steps skipped at the catch-up cap (`dropped_steps * step`).
    pub dropped_step_time: f64,
    /// `true` when the frame was scheduled under [`PausePolicy::Hold`].
    pub held: bool,
}

impl FrameSchedule {
    /// `true` when the frame must run at least one fixed step.
    pub fn has_steps(&self) -> bool {
        self.steps > 0
    }

    /// Consecutive tick numbers this frame must run, in order
    /// (`first_tick ..= last_tick`; empty for a frame with zero steps).
    ///
    /// One-shot commands and input edges are bound to the first tick of the
    /// frame; the remaining ticks are catch-up ticks that must not repeat them.
    pub fn ticks(&self) -> impl Iterator<Item = u64> + Clone {
        let first = self.first_tick;
        (0..u64::from(self.steps)).map(move |i| first + i)
    }

    /// Simulated time of the steps to run (`steps * step`, seconds).
    pub fn simulated_time(&self) -> f64 {
        f64::from(self.steps) * self.step
    }

    /// Frame time not simulated by this decision: the clipped part above
    /// [`MAX_FRAME_DT`] plus the whole steps skipped at the cap (seconds).
    pub fn lost_time(&self) -> f64 {
        self.clipped_time + self.dropped_step_time
    }

    /// `true` when nothing was clipped or skipped.
    pub fn is_clean(&self) -> bool {
        self.dropped_steps == 0 && self.clipped_time == 0.0
    }
}

/// The single fixed-step clock owner of one world (plan 62 §4 T1).
///
/// Owns the carried remainder, the tick number, the interpolation factor and the
/// cumulative loss counters, and turns a raw real frame delta plus the pause
/// policy into a [`FrameSchedule`] via [`FixedClock::schedule`]. The arithmetic
/// is [`plan_fixed_steps`] (plan 53 §4 T1); this type only adds the durable
/// state every driver previously kept separately.
#[derive(Clone, Debug)]
pub struct FixedClock {
    hz: u32,
    max_steps: u32,
    tick: u64,
    remainder: f64,
    alpha: f32,
    frames: u64,
    held_frames: u64,
    dropped_steps: u64,
    dropped_step_time: f64,
    clipped_time: f64,
}

/// Preserve the ordinary cap for uncapped or independently threaded owners.
pub fn paced_step_limit(hz: u32, normal: u32, output_hz: u32) -> u32 {
    if output_hz == 0 { return normal; }
    let ceiling = (MAX_FRAME_DT * f64::from(hz)).ceil() as u32;
    normal.max(hz.div_ceil(output_hz).saturating_add(1).min(ceiling))
}

impl FixedClock {
    /// Creates a clock at rate `hz` with a catch-up cap of `max_steps` steps per
    /// frame. `hz == 0` is treated as 1 Hz by the rule.
    pub fn new(hz: u32, max_steps: u32) -> Self {
        Self {
            hz: hz.max(1),
            max_steps,
            tick: 0,
            remainder: 0.0,
            alpha: 0.0,
            frames: 0,
            held_frames: 0,
            dropped_steps: 0,
            dropped_step_time: 0.0,
            clipped_time: 0.0,
        }
    }

    /// Creates a clock at rate `hz` with [`DEFAULT_MAX_STEPS_PER_FRAME`].
    pub fn with_default_cap(hz: u32) -> Self {
        Self::new(hz, DEFAULT_MAX_STEPS_PER_FRAME)
    }

    /// Fixed rate of the clock (hertz, never 0).
    pub fn hz(&self) -> u32 {
        self.hz
    }

    /// Catch-up cap in steps per frame.
    pub fn max_steps(&self) -> u32 {
        self.max_steps
    }

    /// Duration of one fixed step (seconds).
    pub fn step(&self) -> f64 {
        fixed_step(self.hz)
    }

    /// Number of the most recent executed fixed tick (`0` before the first step).
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Carried remainder of the last frame (seconds, `0 <= remainder < step`).
    pub fn remainder(&self) -> f64 {
        self.remainder
    }

    /// Interpolation factor of the carried remainder (`0 <= alpha < 1`).
    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Frames scheduled so far (including held frames).
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Frames scheduled under [`PausePolicy::Hold`].
    pub fn held_frames(&self) -> u64 {
        self.held_frames
    }

    /// Cumulative whole steps skipped at the catch-up cap.
    pub fn dropped_steps(&self) -> u64 {
        self.dropped_steps
    }

    /// Cumulative time of the steps skipped at the cap (seconds).
    pub fn dropped_step_time(&self) -> f64 {
        self.dropped_step_time
    }

    /// Cumulative frame time clipped by the [`MAX_FRAME_DT`] limit (seconds).
    pub fn clipped_time(&self) -> f64 {
        self.clipped_time
    }

    /// Cumulative time not simulated: clipped frame time plus dropped steps.
    pub fn lost_time(&self) -> f64 {
        self.clipped_time + self.dropped_step_time
    }

    /// Schedules one frame from the raw real frame delta `raw_dt` (seconds, as
    /// the frame timer reports it — the clock itself applies the
    /// [`MAX_FRAME_DT`] clamp and reports the clipped part) under `policy`.
    ///
    /// The returned schedule is the only source of the frame's step count and
    /// tick numbers: the caller runs exactly `schedule.ticks()` in every phase.
    pub fn schedule(&mut self, raw_dt: f32, policy: PausePolicy) -> FrameSchedule {
        self.schedule_paced(raw_dt, policy, 0)
    }

    /// Synchronous fallback when a deliberate output limit exceeds the normal
    /// catch-up window. Allow the requested interval plus one jitter step,
    /// bounded by the existing wall-time clamp. Never adapt to a slow GPU.
    pub fn schedule_paced(&mut self, raw_dt: f32, policy: PausePolicy, output_hz: u32) -> FrameSchedule {
        let held = policy.is_held();
        let limit = paced_step_limit(self.hz, self.max_steps, output_hz);
        let plan = plan_fixed_steps(self.remainder, raw_dt, held, self.hz, limit);
        self.frames += 1;
        if held {
            self.held_frames += 1;
            // Pause freezes the remainder and the interpolation factor.
            let tick = self.tick;
            return FrameSchedule {
                steps: 0,
                first_tick: tick + 1,
                last_tick: tick,
                dropped_steps: 0,
                remainder: self.remainder,
                alpha: self.alpha,
                step: plan.step,
                accepted_dt: 0.0,
                clipped_time: 0.0,
                dropped_step_time: 0.0,
                held: true,
            };
        }
        let tick_before = self.tick;
        self.tick += u64::from(plan.steps);
        self.remainder = plan.remainder;
        self.alpha = plan.alpha;
        self.dropped_steps += u64::from(plan.dropped_steps);
        self.dropped_step_time += plan.dropped_step_time;
        self.clipped_time += plan.over_limit_time;
        FrameSchedule {
            steps: plan.steps,
            first_tick: tick_before + 1,
            last_tick: self.tick,
            dropped_steps: plan.dropped_steps,
            remainder: plan.remainder,
            alpha: plan.alpha,
            step: plan.step,
            accepted_dt: plan.accepted_dt,
            clipped_time: plan.over_limit_time,
            dropped_step_time: plan.dropped_step_time,
            held: false,
        }
    }

    /// Restores the durable state from a save: the tick counter and the carried
    /// remainder (sanitised: non-finite or negative becomes `0`, the rest is
    /// clamped below one step; alpha follows the remainder). The diagnostic
    /// counters are kept.
    pub fn restore(&mut self, tick: u64, remainder: f64) {
        self.tick = tick;
        self.remainder = sanitize_remainder(remainder, self.hz);
        self.alpha = interpolation_alpha(self.remainder, self.hz);
    }

    /// Resets the clock to its constructed state (a new epoch / a new world):
    /// tick 0, no remainder, zero loss counters.
    pub fn reset(&mut self) {
        self.tick = 0;
        self.remainder = 0.0;
        self.alpha = 0.0;
        self.frames = 0;
        self.held_frames = 0;
        self.dropped_steps = 0;
        self.dropped_step_time = 0.0;
        self.clipped_time = 0.0;
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    fn ms(value: f32) -> f32 {
        value / 1000.0
    }

    /// Mixed frame tape used by the owner tests: zero, one, two and four steps,
    /// the 90 + 11 ms cap overflow pair, a 500 ms hitch, tiny and invalid deltas.
    const TAPE_MS: &[f32] = &[
        8.0, 0.5, 0.0, 17.0, 33.0, 67.0, 90.0, 11.0, 500.0, 8.0, 8.0, 8.0, 16.0, 17.0, 1.0, 4.0,
    ];

    #[test]
    fn the_90_plus_11_ms_tape_keeps_the_remainder_of_both_consumers() {
        // Plan 62 §4 T1 model: 60 Hz, cap 4. Old weapon driver dropped the
        // remainder after the cap (4 + 0); the shared owner keeps it (4 + 1).
        let mut world = FixedClock::new(60, 4);
        let first = world.schedule(ms(90.0), PausePolicy::Run);
        assert_eq!(first.steps, 4);
        assert_eq!(first.dropped_steps, 1);
        assert_eq!(first.ticks().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert!(
            (first.remainder - 6.666_666e-3).abs() < 1.0e-6,
            "remainder {}",
            first.remainder
        );
        assert!((first.alpha - 0.4).abs() < 1.0e-4, "alpha {}", first.alpha);
        assert_eq!(world.tick(), 4);

        let second = world.schedule(ms(11.0), PausePolicy::Run);
        assert_eq!(second.steps, 1, "6.667 + 11 ms reaches the next step");
        assert_eq!(second.dropped_steps, 0);
        assert_eq!(second.ticks().collect::<Vec<_>>(), vec![5]);
        assert!(
            (second.remainder - 1.0e-3).abs() < 1.0e-6,
            "remainder {}",
            second.remainder
        );
        assert_eq!(world.tick(), 5);
        assert_eq!(world.dropped_steps(), 1);
        assert!((world.dropped_step_time() - 1.0 / 60.0).abs() < 1.0e-12);
        assert_eq!(world.clipped_time(), 0.0);

        // A second consumer (weapon) with the same rate and cap on the same
        // tape runs the same 4 + 1 ticks with the same numbers.
        let mut weapon = FixedClock::new(60, 4);
        let a = weapon.schedule(ms(90.0), PausePolicy::Run);
        let b = weapon.schedule(ms(11.0), PausePolicy::Run);
        assert_eq!(a.steps + b.steps, 5);
        assert_eq!(weapon.tick(), world.tick());
        assert_eq!(weapon.remainder(), world.remainder());
        assert_eq!(weapon.dropped_steps(), world.dropped_steps());
        assert_eq!(weapon.dropped_step_time(), world.dropped_step_time());
        // The old weapon rule (zero the accumulator once a step is left over)
        // ran 4 + 0 on this tape.
        let mut old_accum = 0.0f64;
        let step = 1.0f64 / 60.0;
        let mut old_steps = 0u32;
        for dt in [ms(90.0), ms(11.0)] {
            old_accum += f64::from(dt);
            let mut n = 0;
            while old_accum + 1.0e-9 >= step && n < 4 {
                old_accum -= step;
                n += 1;
            }
            if old_accum >= step {
                old_accum = 0.0;
            }
            old_steps += n;
        }
        assert_eq!(old_steps, 4, "the old weapon driver lost the 5th tick");
    }

    #[test]
    fn zero_one_two_and_four_steps_carry_the_same_remainder() {
        let step_ms = 1.0e3 / 60.0;
        for (dt_ms, expected_steps) in [
            (step_ms * 0.48, 0u32),
            (step_ms * 1.02, 1),
            (step_ms * 2.02, 2),
            (step_ms * 4.02, 4),
        ] {
            let mut clock = FixedClock::new(60, 4);
            let plan = clock.schedule(dt_ms / 1000.0, PausePolicy::Run);
            assert_eq!(plan.steps, expected_steps, "dt {dt_ms} ms");
            assert_eq!(plan.dropped_steps, 0, "dt {dt_ms} ms");
            assert_eq!(plan.ticks().count(), expected_steps as usize);
            assert_eq!(clock.tick(), u64::from(expected_steps));
            if expected_steps > 0 {
                assert_eq!(plan.first_tick, 1);
                assert_eq!(plan.last_tick, u64::from(expected_steps));
            } else {
                assert_eq!(plan.ticks().collect::<Vec<_>>(), Vec::<u64>::new());
                assert_eq!(plan.last_tick, 0);
            }
            assert!(plan.remainder >= 0.0 && plan.remainder < plan.step);
            assert!((0.0..1.0).contains(&plan.alpha));
            assert!(plan.is_clean());
            assert_eq!(plan.lost_time(), 0.0);
        }
    }

    #[test]
    fn zero_step_frames_keep_the_continuous_remainder_between_frames() {
        // 8 ms frames at 60 Hz: zero steps on the first, remainder kept;
        // the next frame that reaches a step runs it, tick numbers consecutive.
        let mut clock = FixedClock::new(60, 4);
        let a = clock.schedule(0.008, PausePolicy::Run);
        assert_eq!(a.steps, 0);
        assert!((a.remainder - 0.008).abs() < 1.0e-9);
        assert!((a.alpha - 0.48).abs() < 1.0e-4);
        let b = clock.schedule(0.008, PausePolicy::Run);
        assert_eq!(b.steps, 0);
        assert!((b.remainder - 0.016).abs() < 1.0e-9);
        let c = clock.schedule(0.008, PausePolicy::Run);
        assert_eq!(c.steps, 1, "3 x 8 ms = 24 ms > 16.667 ms");
        assert_eq!(c.ticks().collect::<Vec<_>>(), vec![1]);
        assert!(c.remainder < c.step);
        assert_eq!(clock.tick(), 1);
        // 0 ms frames never move the remainder or the tick number.
        let before = clock.remainder();
        for _ in 0..10 {
            let idle = clock.schedule(0.0, PausePolicy::Run);
            assert_eq!(idle.steps, 0);
            assert_eq!(idle.remainder, before);
        }
        assert_eq!(clock.tick(), 1);
    }

    #[test]
    fn a_500_ms_hitch_is_clipped_and_reported_then_recovers() {
        let mut clock = FixedClock::new(60, 4);
        // 500 ms raw: 250 ms clipped, 250 ms accepted = 15 whole steps due.
        let plan = clock.schedule(0.5, PausePolicy::Run);
        assert_eq!(plan.steps, 4);
        assert_eq!(plan.dropped_steps, 11, "15 due minus 4 run");
        assert!((plan.clipped_time - 0.25).abs() < 1.0e-12);
        assert!((plan.dropped_step_time - 11.0 / 60.0).abs() < 1.0e-9);
        assert!(plan.remainder < plan.step);
        assert!(
            (plan.simulated_time() + plan.lost_time() + plan.remainder - 0.5).abs() < 1.0e-6,
            "time not conserved"
        );
        assert_eq!(clock.dropped_steps(), 11);
        assert!((clock.clipped_time() - 0.25).abs() < 1.0e-12);
        assert!((clock.lost_time() - (0.25 + 11.0 / 60.0)).abs() < 1.0e-9);
        // The backlog is gone: a regular 1/60 s frame runs exactly one step.
        let next = clock.schedule(1.0 / 60.0, PausePolicy::Run);
        assert_eq!(next.steps, 1);
        assert_eq!(next.dropped_steps, 0);
        assert_eq!(next.ticks().collect::<Vec<_>>(), vec![5]);
        assert_eq!(clock.tick(), 5);
    }

    #[test]
    fn hold_policy_keeps_remainder_alpha_and_tick_number() {
        let frames = [0.008f32, 0.017, 0.033, 0.067, 0.008, 0.004, 0.021];
        let mut paused = FixedClock::new(60, 4);
        let mut reference = FixedClock::new(60, 4);
        for _ in 0..3 {
            for &dt in &frames {
                let free = reference.schedule(dt, PausePolicy::Run);
                let before = (paused.remainder(), paused.alpha(), paused.tick());
                for _ in 0..16 {
                    let held = paused.schedule(1.0, PausePolicy::Hold);
                    assert!(held.held);
                    assert_eq!(held.steps, 0);
                    assert_eq!(held.dropped_steps, 0);
                    assert_eq!(held.accepted_dt, 0.0);
                    assert_eq!(held.clipped_time, 0.0);
                    assert_eq!(held.lost_time(), 0.0);
                    assert_eq!(held.remainder, before.0, "pause moved the remainder");
                    assert_eq!(held.alpha, before.1, "pause moved the alpha");
                    assert_eq!(paused.tick(), before.2, "pause moved the tick number");
                }
                assert_eq!(paused.lost_time(), 0.0);
                let resumed = paused.schedule(dt, PausePolicy::Run);
                assert_eq!(resumed, free, "resume must match the un-paused run");
                assert_eq!(paused.tick(), reference.tick());
                assert_eq!(paused.remainder(), reference.remainder());
            }
        }
        assert_eq!(paused.held_frames(), 3 * frames.len() as u64 * 16);
        assert_eq!(paused.dropped_steps(), reference.dropped_steps());
        assert!((paused.clipped_time() - reference.clipped_time()).abs() < 1.0e-12);
        assert_eq!(PausePolicy::from_paused(true), PausePolicy::Hold);
        assert_eq!(PausePolicy::from_paused(false), PausePolicy::Run);
    }

    #[test]
    fn invalid_deltas_do_not_move_the_clock_or_its_loss_counters() {
        let mut clock = FixedClock::new(60, 4);
        let _ = clock.schedule(0.005, PausePolicy::Run);
        let reference = clock.clone();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, -0.0] {
            let plan = clock.schedule(bad, PausePolicy::Run);
            assert_eq!(plan.steps, 0, "{bad}");
            assert_eq!(plan.dropped_steps, 0, "{bad}");
            assert_eq!(plan.clipped_time, 0.0, "{bad}");
            assert_eq!(plan.lost_time(), 0.0, "{bad}");
            assert_eq!(clock.tick(), reference.tick(), "{bad}");
            assert_eq!(clock.remainder(), reference.remainder(), "{bad}");
        }
        assert_eq!(clock.dropped_steps(), reference.dropped_steps());
        assert_eq!(clock.clipped_time(), reference.clipped_time());
    }

    #[test]
    fn tick_numbers_follow_the_restored_save_and_reset_on_a_new_epoch() {
        let mut clock = FixedClock::new(60, 4);
        clock.restore(4242, 0.005);
        assert_eq!(clock.tick(), 4242);
        assert!((clock.remainder() - 0.005).abs() < 1.0e-12);
        assert!((clock.alpha() - 0.30).abs() < 1.0e-5);
        let plan = clock.schedule(0.008, PausePolicy::Run);
        assert_eq!(plan.steps, 0);
        let plan = clock.schedule(0.017, PausePolicy::Run);
        assert_eq!(plan.steps, 1);
        assert_eq!(plan.ticks().collect::<Vec<_>>(), vec![4243]);
        assert_eq!(clock.tick(), 4243);

        // A corrupt remainder is sanitised, keeping the tick counter.
        clock.restore(4242, f64::NAN);
        assert_eq!(clock.remainder(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        clock.restore(4242, 0.25);
        assert!(clock.remainder() < clock.step());

        // Loss diagnostics survive a restore but reset with the epoch.
        clock.schedule(5.0, PausePolicy::Run);
        assert!(clock.dropped_steps() > 0);
        clock.restore(10, 0.0);
        assert!(clock.dropped_steps() > 0, "diagnostics survive a restore");
        clock.reset();
        assert_eq!(clock.tick(), 0);
        assert_eq!(clock.remainder(), 0.0);
        assert_eq!(clock.alpha(), 0.0);
        assert_eq!(clock.dropped_steps(), 0);
        assert_eq!(clock.clipped_time(), 0.0);
        assert_eq!(clock.frames(), 0);
    }

    #[test]
    fn a_long_registered_tape_has_consecutive_ticks_and_conserved_time() {
        let mut clock = FixedClock::new(60, 4);
        let mut total_ticks = 0u64;
        let mut simulated = 0.0f64;
        let mut previous_last = 0u64;
        for round in 0..50 {
            for &dt_ms in TAPE_MS {
                let plan = clock.schedule(ms(dt_ms), PausePolicy::Run);
                let ticks: Vec<u64> = plan.ticks().collect();
                assert_eq!(ticks.len(), plan.steps as usize);
                if plan.steps > 0 {
                    assert_eq!(ticks[0], previous_last + 1, "round {round} dt {dt_ms}");
                    assert_eq!(*ticks.last().unwrap(), plan.last_tick);
                    assert_eq!(ticks.last().unwrap() - ticks[0] + 1, u64::from(plan.steps));
                }
                assert_eq!(plan.last_tick, clock.tick());
                previous_last = plan.last_tick;
                total_ticks += u64::from(plan.steps);
                simulated += plan.simulated_time();
                assert!(plan.remainder >= 0.0 && plan.remainder < plan.step);
                assert!((0.0..1.0).contains(&plan.alpha));
                assert!(plan.dropped_steps <= 4 || plan.dropped_steps > 0);
            }
        }
        assert_eq!(clock.tick(), total_ticks);
        // Conservation: simulated + lost (clipped + skipped) + carried remainder
        // == total raw frame time fed into the clock.
        let mut raw_total = 0.0f64;
        for _ in 0..50 {
            for &dt_ms in TAPE_MS {
                raw_total += f64::from(ms(dt_ms)).max(0.0);
            }
        }
        let residual = raw_total - simulated - clock.lost_time() - clock.remainder();
        assert!(residual.abs() < 1.0e-6, "time not conserved: residual {residual}");
        assert!(clock.dropped_steps() > 0);
        assert!(clock.clipped_time() > 0.0);
    }
}
