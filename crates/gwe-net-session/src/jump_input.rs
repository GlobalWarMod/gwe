//! Ordered jump press / hold / release transitions of the 60 Hz player input
//! tick (plan 96b §3, wave 96bM1).
//!
//! The input layer reports three facts per frame: Jump was pressed (edge), is
//! still held, and was released (edge). Auto-repeat and a duplicate down never
//! produce a second press edge. This module converts those facts into the
//! structure of one jump action: a press starts a preparation when the player
//! has support, every input tick the action stays held advances the full-tick
//! count `h` up to [`JUMP_CHARGE_TICKS`], and the release (or the cap, or a
//! lost hold) closes the preparation with the measured `h`.
//!
//! The old movement profile keeps its base jump heights: the preparation does
//! not delay or scale the impulse yet (the one-shot jump speed on the capsule
//! is the next wave, 96bM2). What this module guarantees for M1 is that:
//! * both edges of a click shorter than one tick are delivered in order;
//! * a second press of the same hold never starts a second preparation;
//! * a press in the air never starts a preparation (the 150 ms buffer stays
//!   the only airborne jump path);
//! * holding cannot recharge after an automatic take-off at the cap.
//!
//! `q = smoothstep(4, 10, h)` (plan 96b §3 state 2) is the consumer-side rule
//! of the measured `h`; the tick counts here are the input contract.

use crate::player::PlayerInput;

/// Full 60 Hz input ticks of holding that end a preparation automatically: the
/// 10th held tick takes off without waiting for the release (plan 96b §3).
pub const JUMP_CHARGE_TICKS: u8 = 10;

/// Shortest hold in full ticks that still counts as a deliberate hold rather
/// than a tap: `q = smoothstep(4, 10, h)` rises from this tick (plan 96b §3).
pub const JUMP_SHORT_TICKS: u8 = 4;

/// Result of one 60 Hz input tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JumpTick {
    /// A new preparation started on this tick (a fresh press with support).
    pub press: bool,
    /// The preparation closed on this tick with this many full held ticks:
    /// the release, the [`JUMP_CHARGE_TICKS`] cap or a lost hold. `None` while
    /// the action is still held (or when nothing was armed).
    pub release: Option<u8>,
}

/// Ordered jump transitions of the input ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JumpInput {
    armed: bool,
    ticks: u8,
}

impl JumpInput {
    /// Whether a press-with-support preparation is still open.
    pub fn armed(&self) -> bool {
        self.armed
    }

    /// Full 60 Hz input ticks the current preparation has been held so far
    /// (`h` in plan 96b §3; `0` when nothing is armed).
    pub fn ticks(&self) -> u8 {
        self.ticks
    }

    /// Drops an open preparation without producing a release (pause, focus
    /// loss, save restore, teleport): the next jump needs a fresh press.
    pub fn reset(&mut self) {
        self.armed = false;
        self.ticks = 0;
    }

    /// Processes one 60 Hz input tick: `grounded` is the support state before
    /// the tick moved the capsule.
    ///
    /// Order inside one tick is explicit: a frame that carries both edges is
    /// resolved by the final `held` state — release-then-press keeps the key
    /// down, press-then-release does not. A press only arms on support; a
    /// press while already armed is ignored (no second impulse on one hold).
    /// A lost `held` (focus loss clears the state without a release edge)
    /// closes the preparation like a release.
    pub fn tick(&mut self, input: &PlayerInput, grounded: bool) -> JumpTick {
        let (press, held, release) = (input.jump, input.jump_held, input.jump_release);
        let mut out = JumpTick::default();
        // Release-then-press: the key is down at the end of the tick.
        let press_last = press && release && held;
        // Press-then-release: the key is up at the end of the tick.
        let press_first = press && !press_last;
        let mut started = false;
        if press_last {
            self.close(&mut out);
            started = self.arm(grounded, &mut out);
        } else if press_first {
            started = self.arm(grounded, &mut out);
            if release {
                self.close(&mut out);
            }
        } else if release {
            // A release without a press closes the running preparation.
            self.close(&mut out);
        }
        if !self.armed {
            return out;
        }
        if !held {
            // Focus loss / pause drops the hold without a release edge.
            self.close(&mut out);
        } else if !started {
            // The press tick itself starts at h = 0; every following held
            // tick counts one full tick and the cap ends the preparation.
            self.ticks = self.ticks.saturating_add(1);
            if self.ticks >= JUMP_CHARGE_TICKS {
                self.ticks = JUMP_CHARGE_TICKS;
                self.close(&mut out);
            }
        }
        out
    }

    fn arm(&mut self, grounded: bool, out: &mut JumpTick) -> bool {
        if self.armed || !grounded {
            return false;
        }
        self.armed = true;
        self.ticks = 0;
        out.press = true;
        true
    }

    fn close(&mut self, out: &mut JumpTick) {
        if self.armed {
            if out.release.is_none() {
                out.release = Some(self.ticks);
            }
            self.armed = false;
            self.ticks = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press() -> PlayerInput {
        PlayerInput {
            jump: true,
            jump_held: true,
            ..Default::default()
        }
    }

    fn hold() -> PlayerInput {
        PlayerInput {
            jump_held: true,
            ..Default::default()
        }
    }

    fn release() -> PlayerInput {
        PlayerInput {
            jump_release: true,
            ..Default::default()
        }
    }

    fn idle() -> PlayerInput {
        PlayerInput::default()
    }

    #[test]
    fn press_hold_release_measures_full_input_ticks() {
        let mut j = JumpInput::default();
        let first = j.tick(&press(), true);
        assert_eq!(first, JumpTick { press: true, release: None });
        assert!(j.armed() && j.ticks() == 0, "press tick starts at h = 0");
        for expected in 1..=5u8 {
            let t = j.tick(&hold(), true);
            assert_eq!(t, JumpTick::default(), "holding produces no edge");
            assert!(j.armed());
            assert_eq!(j.ticks(), expected);
        }
        // Held ticks keep counting even after the capsule left the support:
        // the old profile already took off on the press, the duration is the
        // input hold length.
        let t = j.tick(&hold(), false);
        assert_eq!(t, JumpTick::default());
        assert_eq!(j.ticks(), 6);
        let t = j.tick(&release(), false);
        assert_eq!(t, JumpTick { press: false, release: Some(6) });
        assert!(!j.armed() && j.ticks() == 0);
        // Extra ticks after the release do nothing.
        assert_eq!(j.tick(&release(), true), JumpTick::default());
        assert_eq!(j.tick(&idle(), true), JumpTick::default());
    }

    #[test]
    fn click_shorter_than_one_tick_delivers_press_then_release() {
        let mut j = JumpInput::default();
        let click = PlayerInput {
            jump: true,
            jump_held: false,
            jump_release: true,
            ..Default::default()
        };
        let t = j.tick(&click, true);
        assert!(t.press, "the press edge must be delivered");
        assert_eq!(t.release, Some(0), "and closed in the same tick");
        assert!(!j.armed());
        // Next idle tick is neutral.
        assert_eq!(j.tick(&idle(), true), JumpTick::default());
    }

    #[test]
    fn release_then_press_in_one_tick_closes_old_and_opens_new() {
        let mut j = JumpInput::default();
        j.tick(&press(), true);
        for _ in 0..3 {
            j.tick(&hold(), true);
        }
        assert_eq!(j.ticks(), 3);
        let both = PlayerInput {
            jump: true,
            jump_held: true,
            jump_release: true,
            ..Default::default()
        };
        let t = j.tick(&both, true);
        assert_eq!(t.release, Some(3), "the old preparation closes with its h");
        assert!(t.press, "the new press starts a fresh preparation");
        assert!(j.armed() && j.ticks() == 0);
    }

    #[test]
    fn auto_repeat_and_duplicate_press_never_restart_the_preparation() {
        let mut j = JumpInput::default();
        assert!(j.tick(&press(), true).press);
        // A synthetic duplicate down while the hold is open is not a second
        // press; the tick still counts as a held tick (h = 1).
        let t = j.tick(&press(), true);
        assert!(!t.press, "duplicate press never restarts the preparation");
        assert!(t.release.is_none());
        assert!(j.armed() && j.ticks() == 1);
        let t = j.tick(&press(), true);
        assert!(!t.press);
        assert_eq!(j.ticks(), 2, "holds keep counting full input ticks");
        // Releasing closes exactly once with the accumulated duration.
        let t = j.tick(&release(), true);
        assert_eq!(t.release, Some(2));
        assert!(!j.armed());
        let again = j.tick(&press(), true);
        assert!(again.press, "a fresh press after the release arms again");
        assert!(j.armed() && j.ticks() == 0);
    }

    #[test]
    fn tenth_held_tick_closes_automatically_and_ends_the_action() {
        let mut j = JumpInput::default();
        j.tick(&press(), true);
        for expected in 1..JUMP_CHARGE_TICKS {
            let t = j.tick(&hold(), true);
            assert!(t.release.is_none(), "tick {expected} is before the cap");
            assert_eq!(j.ticks(), expected);
        }
        let capped = j.tick(&hold(), true);
        assert_eq!(capped, JumpTick { press: false, release: Some(JUMP_CHARGE_TICKS) });
        assert!(!j.armed(), "further holding does not start another jump");
        for _ in 0..20 {
            let t = j.tick(&hold(), true);
            assert_eq!(t, JumpTick::default());
            assert!(!j.armed());
        }
        // Releasing after the cap is silent.
        assert_eq!(j.tick(&release(), true), JumpTick::default());
        // A new press after the release is accepted.
        assert!(j.tick(&press(), true).press);
    }

    #[test]
    fn press_in_the_air_never_arms_a_preparation() {
        let mut j = JumpInput::default();
        let t = j.tick(&press(), false);
        assert!(!t.press && t.release.is_none());
        assert!(!j.armed());
        for _ in 0..12 {
            assert_eq!(j.tick(&hold(), false), JumpTick::default());
            assert!(!j.armed());
        }
        // Landing while the key is still held needs a fresh press.
        assert_eq!(j.tick(&hold(), true), JumpTick::default());
        assert!(!j.armed());
        // The grounded press after landing works.
        assert!(j.tick(&press(), true).press);
    }

    #[test]
    fn lost_hold_without_release_edge_closes_and_reset_drops_the_state() {
        let mut j = JumpInput::default();
        j.tick(&press(), true);
        j.tick(&hold(), true);
        j.tick(&hold(), true);
        // Focus loss clears `held` without a release edge.
        let t = j.tick(&idle(), true);
        assert_eq!(t.release, Some(2));
        assert!(!j.armed());
        // `reset` (pause / restore) drops an open preparation silently.
        j.tick(&press(), true);
        j.tick(&hold(), true);
        j.reset();
        assert!(!j.armed() && j.ticks() == 0);
        assert_eq!(j.tick(&release(), true), JumpTick::default());
    }

    #[test]
    fn plan_timing_constants_are_pinned() {
        assert_eq!(JUMP_CHARGE_TICKS, 10);
        assert_eq!(JUMP_SHORT_TICKS, 4);
        assert!((crate::player::JUMP_BUFFER_SECS - 0.15).abs() < 1e-7);
        assert!((crate::player::EDGE_GRACE_SECS - 0.10).abs() < 1e-7);
    }
}
