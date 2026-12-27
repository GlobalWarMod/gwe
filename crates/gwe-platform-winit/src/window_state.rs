//! Pure window state machine for the winit adapter (`plan 88/S1`).
//!
//! Kept free of winit types so the coalescing rules are unit-tested without a
//! real window: actual zero sizes are preserved end to end, resize bursts
//! collapse into one final non-zero value, occlusion / zero size marks the
//! window hidden, and the hidden -> visible wake emits an explicit present
//! clock reset.

/// Action the adapter must take for the application after
/// [`WindowState::flush`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAction {
    /// Deliver `InputEvent::Resized` with the coalesced value.
    Resized { width: u32, height: u32 },
    /// Deliver `InputEvent::Occluded` (hidden state changed).
    Occluded(bool),
    /// Deliver `InputEvent::PresentReset` (woke up after being hidden).
    PresentReset,
    /// Ask the OS for one fresh redraw (first frame after wake).
    RequestRedraw,
}

/// Coalesces resize / occlusion notifications and tracks hidden state.
#[derive(Clone, Debug)]
pub struct WindowState {
    /// Latest client size reported by the OS; `0` is a real value.
    reported: (u32, u32),
    /// Last client size delivered to the application.
    delivered: (u32, u32),
    /// Last raw OS occlusion flag (`WindowEvent::Occluded`).
    occluded: bool,
    /// Last hidden state delivered (`None` = nothing delivered yet, which
    /// counts as visible).
    delivered_hidden: Option<bool>,
}

impl WindowState {
    /// Starts tracking a fresh window of `width` x `height` pixels.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            reported: (width, height),
            delivered: (width, height),
            occluded: false,
            delivered_hidden: None,
        }
    }

    /// Records an OS resize; nothing is delivered until [`WindowState::flush`].
    pub fn on_resized(&mut self, width: u32, height: u32) {
        self.reported = (width, height);
    }

    /// Records an OS occlusion notification (`WindowEvent::Occluded`).
    pub fn on_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
    }


    /// Hidden = occluded, minimized or zero-sized client area.
    pub fn is_hidden(&self) -> bool {
        self.occluded || self.reported.0 == 0 || self.reported.1 == 0
    }

    /// Whether a redraw should reach the application right now.
    pub fn accepts_redraw(&self) -> bool {
        !self.is_hidden()
    }

    /// Emits the actions for everything observed since the previous flush.
    ///
    /// Coalescing rules:
    /// - a burst of resizes yields at most one `Resized` with the last
    ///   reported value (the last non-zero size is applied once);
    /// - an actual zero size is delivered as `0` x `0`;
    /// - while hidden, non-zero resizes are deferred and delivered once on
    ///   wake;
    /// - hidden -> visible emits `Occluded(false)`, `PresentReset`, the new
    ///   size (when changed) and one redraw request.
    pub fn flush(&mut self) -> Vec<WindowAction> {
        let hidden = self.is_hidden();
        let was_hidden = self.delivered_hidden.unwrap_or(false);
        let mut actions = Vec::new();
        if hidden != was_hidden {
            actions.push(WindowAction::Occluded(hidden));
            if was_hidden {
                actions.push(WindowAction::PresentReset);
            }
        }
        self.delivered_hidden = Some(hidden);

        let zero = self.reported.0 == 0 || self.reported.1 == 0;
        if hidden {
            // Only the transition to an actual zero size is delivered while
            // hidden; non-zero resizes wait for the wake frame.
            if zero && self.reported != self.delivered {
                self.delivered = self.reported;
                actions.push(WindowAction::Resized {
                    width: 0,
                    height: 0,
                });
            }
        } else if self.reported != self.delivered {
            self.delivered = self.reported;
            actions.push(WindowAction::Resized {
                width: self.delivered.0,
                height: self.delivered.1,
            });
        }

        if was_hidden && !hidden {
            actions.push(WindowAction::RequestRedraw);
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resized(width: u32, height: u32) -> WindowAction {
        WindowAction::Resized { width, height }
    }

    #[test]
    fn zero_size_is_delivered_and_marks_hidden() {
        let mut st = WindowState::new(800, 600);
        assert!(st.flush().is_empty(), "no events before any change");
        assert!(st.accepts_redraw());

        st.on_resized(0, 0);
        assert!(st.is_hidden(), "zero size hides the window");
        assert!(!st.accepts_redraw(), "no redraw while hidden");
        // The actual zero value is delivered by flush below.
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true), resized(0, 0)]);
        assert!(st.flush().is_empty(), "repeated flush repeats nothing");
    }

    #[test]
    fn resize_burst_applies_last_nonzero_once() {
        let mut st = WindowState::new(800, 600);
        st.on_resized(900, 620);
        st.on_resized(1024, 640);
        st.on_resized(1280, 720);
        assert_eq!(st.flush(), vec![resized(1280, 720)]);
        assert!(st.flush().is_empty());

        // Same size repeated by the OS is not delivered again.
        st.on_resized(1280, 720);
        assert!(st.flush().is_empty());
    }

    #[test]
    fn zero_then_new_size_wakes_once_with_reset() {
        let mut st = WindowState::new(800, 600);
        st.on_resized(0, 0);
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true), resized(0, 0)]);

        // Minimized: several intermediate sizes collapse to the last one.
        st.on_resized(640, 480);
        st.on_resized(1024, 768);
        assert_eq!(
            st.flush(),
            vec![
                WindowAction::Occluded(false),
                WindowAction::PresentReset,
                resized(1024, 768),
                WindowAction::RequestRedraw,
            ]
        );
        assert!(st.flush().is_empty(), "the wake size is applied exactly once");
        assert!(st.accepts_redraw());
    }

    #[test]
    fn zero_burst_that_ends_nonzero_without_flush_is_a_single_resize() {
        let mut st = WindowState::new(800, 600);
        st.on_resized(0, 0);
        st.on_resized(1024, 768);
        assert_eq!(st.flush(), vec![resized(1024, 768)]);
        assert!(!st.is_hidden());
    }

    #[test]
    fn occlusion_hides_and_wake_resets_present_clock() {
        let mut st = WindowState::new(800, 600);
        st.on_occluded(true);
        assert!(st.is_hidden());
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true)]);
        assert!(st.flush().is_empty(), "occluded state is reported once");

        // Resizes while occluded are deferred, not applied once per event.
        st.on_resized(900, 620);
        st.on_resized(1100, 700);
        assert_eq!(st.flush(), vec![]);
        // Resizes while occluded stay deferred; the wake flush below
        // delivers the last one once.

        st.on_occluded(false);
        assert_eq!(
            st.flush(),
            vec![
                WindowAction::Occluded(false),
                WindowAction::PresentReset,
                resized(1100, 700),
                WindowAction::RequestRedraw,
            ]
        );
        assert!(st.accepts_redraw());
        assert!(st.flush().is_empty());
    }

    #[test]
    fn repeated_occlusion_flags_are_deduplicated() {
        let mut st = WindowState::new(800, 600);
        st.on_occluded(true);
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true)]);
        st.on_occluded(true);
        assert!(st.flush().is_empty());
        st.on_occluded(false);
        assert_eq!(
            st.flush(),
            vec![
                WindowAction::Occluded(false),
                WindowAction::PresentReset,
                WindowAction::RequestRedraw,
            ]
        );
    }

    #[test]
    fn zero_size_occlusion_reports_hide_once() {
        let mut st = WindowState::new(800, 600);
        st.on_resized(0, 0);
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true), resized(0, 0)]);
        // OS confirms occlusion after the zero resize: no duplicate event.
        st.on_occluded(true);
        assert!(st.flush().is_empty());
        // Wake: the OS clears occlusion and reports the restored size.
        st.on_occluded(false);
        st.on_resized(1280, 720);
        assert_eq!(
            st.flush(),
            vec![
                WindowAction::Occluded(false),
                WindowAction::PresentReset,
                resized(1280, 720),
                WindowAction::RequestRedraw,
            ]
        );
        // Still occluded per OS: another hide is reported.
        st.on_occluded(true);
        assert_eq!(st.flush(), vec![WindowAction::Occluded(true)]);
    }
}
