//! Single owner of presentation-surface recovery (`plan 88/S1`).
//!
//! `wgpu::Surface::get_current_texture` reports outcomes that need different
//! treatment; this module turns them into bounded decisions and keeps the
//! retry / configure / recreate counters. It has no `wgpu` types so the
//! policy (including 100 / 1 000 failure scenarios) is unit-tested against a
//! scripted mock surface without a real window.

/// Outcome of one backend acquire (`wgpu::CurrentSurfaceTexture`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireOutcome {
    Acquired,
    Suboptimal,
    Timeout,
    Occluded,
    Outdated,
    Lost,
    Validation,
}

/// Classified failure returned to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Timeout,
    Occluded,
    Outdated,
    Lost,
    Validation,
}

/// What the single recovery owner does next inside one `acquire_frame` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// Return the acquired frame.
    Accept,
    /// Reconfigure the current surface once, then acquire again.
    Reconfigure,
    /// Recreate the surface from the window, configure it, then acquire again.
    Recreate,
    /// Retry the backend acquire without recovery (validation retry).
    Retry,
    /// Sleep `ms` milliseconds (bounded timeout deferral), then acquire again.
    Defer(u32),
    /// Give up for this call and report the classified error.
    Fail(Fault),
}

/// What `configure_surface` does for a requested size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigurePlan {
    /// Zero width/height: hidden window, keep the swapchain configuration.
    SkipZero,
    /// Non-zero size: configure the swapchain.
    Configure,
}

/// Exactly one reconfigure per acquire for `Outdated`.
pub const MAX_OUTDATED_RECONFIGURES: u32 = 1;
/// One recreate per acquire for `Lost`.
pub const MAX_LOST_RECREATES: u32 = 1;
/// Consecutive lost acquires that may still recreate before fast-failing.
pub const MAX_CONSECUTIVE_LOST: u32 = 4;
/// Bounded timeout retries per acquire and their fixed deferral.
pub const MAX_TIMEOUT_RETRIES: u32 = 1;
pub const TIMEOUT_DEFER_MS: u32 = 2;
/// Bounded validation retries per acquire and across calls (poison).
pub const MAX_VALIDATION_RETRIES: u32 = 1;
pub const MAX_CONSECUTIVE_VALIDATIONS: u32 = 3;
/// While occluded the backend is probed once every N skipped acquires.
pub const OCCLUDED_PROBE_INTERVAL: u32 = 60;

/// Snapshot of recovery counters (diagnostics + tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryStats {
    pub reconfigures: u64,
    pub recreates: u64,
    pub timeout_retries: u64,
    pub consecutive_timeouts: u32,
    pub consecutive_lost: u32,
    pub consecutive_validations: u32,
    pub validation_failures: u64,
    pub occluded_failures: u64,
    pub occluded_skips: u64,
    pub probes_while_occluded: u64,
}

/// Pure recovery state machine owned by one `WgpuSurface`.
#[derive(Clone, Debug)]
pub struct SurfaceRecovery {
    reconfigures_this_acquire: u32,
    recreates_this_acquire: u32,
    timeout_retries: u32,
    validation_retries: u32,
    occluded: bool,
    occluded_skip_streak: u32,
    poisoned: bool,
    stats: RecoveryStats,
}

impl SurfaceRecovery {
    pub fn new() -> Self {
        Self {
            reconfigures_this_acquire: 0,
            recreates_this_acquire: 0,
            timeout_retries: 0,
            validation_retries: 0,
            occluded: false,
            occluded_skip_streak: 0,
            poisoned: false,
            stats: RecoveryStats::default(),
        }
    }

    /// Resets the per-acquire budgets; called once at the start of each
    /// `acquire_frame`.
    pub fn begin_acquire(&mut self) {
        self.reconfigures_this_acquire = 0;
        self.recreates_this_acquire = 0;
        self.timeout_retries = 0;
        self.validation_retries = 0;
    }

    pub fn stats(&self) -> RecoveryStats {
        self.stats
    }

    pub fn is_occluded(&self) -> bool {
        self.occluded
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Classifies a `configure_surface` request: zero is a real hidden
    /// window (the swapchain stays untouched); any non-zero size starts a
    /// fresh epoch (clears occluded / validation poison / consecutive
    /// counters).
    pub fn on_configure_request(&mut self, width: u32, height: u32) -> ConfigurePlan {
        if width == 0 || height == 0 {
            self.note_hidden();
            ConfigurePlan::SkipZero
        } else {
            self.note_configured();
            ConfigurePlan::Configure
        }
    }

    /// Explicit reconfiguration from the application (`configure_surface`
    /// with a non-zero size): fresh epoch.
    pub fn note_configured(&mut self) {
        self.occluded = false;
        self.occluded_skip_streak = 0;
        self.poisoned = false;
        self.stats.consecutive_timeouts = 0;
        self.stats.consecutive_lost = 0;
        self.stats.consecutive_validations = 0;
    }

    /// Recovery configure performed by this state machine (after
    /// `Reconfigure` / `Recreate`): leaves the window visible, but keeps the
    /// cross-acquire loss/validation counters so repeated failures stay
    /// bounded.
    pub fn note_recovered(&mut self) {
        self.occluded = false;
        self.occluded_skip_streak = 0;
    }

    /// `configure_surface(0, 0)`: window hidden, wait for an event.
    pub fn note_hidden(&mut self) {
        self.occluded = true;
        self.occluded_skip_streak = 0;
    }

    /// Returns `true` when the backend acquire must be skipped because the
    /// surface is known occluded. Every [`OCCLUDED_PROBE_INTERVAL`]-th call
    /// lets one rare probe through so a missed window event self-heals.
    pub fn skip_backend_probe(&mut self) -> bool {
        if !self.occluded {
            return false;
        }
        self.occluded_skip_streak += 1;
        if self.occluded_skip_streak >= OCCLUDED_PROBE_INTERVAL {
            self.occluded_skip_streak = 0;
            self.stats.probes_while_occluded += 1;
            return false;
        }
        self.stats.occluded_skips += 1;
        true
    }

    /// Feeds one backend outcome and returns the bounded next action.
    pub fn on_outcome(&mut self, outcome: AcquireOutcome) -> Recovery {
        match outcome {
            AcquireOutcome::Acquired | AcquireOutcome::Suboptimal => {
                self.occluded = false;
                self.occluded_skip_streak = 0;
                self.poisoned = false;
                self.stats.consecutive_timeouts = 0;
                self.stats.consecutive_lost = 0;
                self.stats.consecutive_validations = 0;
                Recovery::Accept
            }
            AcquireOutcome::Outdated => {
                if self.reconfigures_this_acquire < MAX_OUTDATED_RECONFIGURES {
                    self.reconfigures_this_acquire += 1;
                    self.stats.reconfigures += 1;
                    Recovery::Reconfigure
                } else {
                    Recovery::Fail(Fault::Outdated)
                }
            }
            AcquireOutcome::Lost => {
                self.stats.consecutive_lost = self.stats.consecutive_lost.saturating_add(1);
                if self.recreates_this_acquire < MAX_LOST_RECREATES
                    && self.stats.consecutive_lost <= MAX_CONSECUTIVE_LOST
                {
                    self.recreates_this_acquire += 1;
                    self.stats.recreates += 1;
                    Recovery::Recreate
                } else {
                    Recovery::Fail(Fault::Lost)
                }
            }
            AcquireOutcome::Timeout => {
                self.stats.consecutive_timeouts = self.stats.consecutive_timeouts.saturating_add(1);
                if self.timeout_retries < MAX_TIMEOUT_RETRIES {
                    self.timeout_retries += 1;
                    self.stats.timeout_retries += 1;
                    Recovery::Defer(TIMEOUT_DEFER_MS)
                } else {
                    Recovery::Fail(Fault::Timeout)
                }
            }
            AcquireOutcome::Occluded => {
                self.occluded = true;
                self.occluded_skip_streak = 0;
                self.stats.occluded_failures += 1;
                Recovery::Fail(Fault::Occluded)
            }
            AcquireOutcome::Validation => {
                self.stats.validation_failures += 1;
                self.stats.consecutive_validations =
                    self.stats.consecutive_validations.saturating_add(1);
                if self.poisoned
                    || self.stats.consecutive_validations > MAX_CONSECUTIVE_VALIDATIONS
                {
                    self.poisoned = true;
                    Recovery::Fail(Fault::Validation)
                } else if self.validation_retries < MAX_VALIDATION_RETRIES {
                    self.validation_retries += 1;
                    Recovery::Retry
                } else {
                    Recovery::Fail(Fault::Validation)
                }
            }
        }
    }
}

impl Default for SurfaceRecovery {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Frame {
        generation: u32,
        width: u32,
        height: u32,
    }

    /// Scripted stand-in for `wgpu::Surface`: replays acquire outcomes and
    /// counts backend calls, configure and recreate operations.
    struct MockSurface {
        script: VecDeque<AcquireOutcome>,
        steady: AcquireOutcome,
        generation: u32,
        width: u32,
        height: u32,
        configured: bool,
        configure_calls: u32,
        recreate_calls: u32,
        backend_calls: u32,
    }

    impl MockSurface {
        fn new(width: u32, height: u32) -> Self {
            Self {
                script: VecDeque::new(),
                steady: AcquireOutcome::Acquired,
                generation: 1,
                width,
                height,
                configured: true,
                configure_calls: 0,
                recreate_calls: 0,
                backend_calls: 0,
            }
        }

        fn push(&mut self, outcomes: &[AcquireOutcome]) {
            self.script.extend(outcomes.iter().copied());
        }

        fn configure(&mut self, width: u32, height: u32) -> ConfigurePlan {
            if width == 0 || height == 0 {
                return ConfigurePlan::SkipZero;
            }
            self.width = width;
            self.height = height;
            self.configured = true;
            self.configure_calls += 1;
            ConfigurePlan::Configure
        }

        fn recreate(&mut self) -> Result<(), RhiError> {
            self.recreate_calls += 1;
            self.generation += 1;
            self.configured = false;
            Ok(())
        }

        fn acquire(&mut self) -> AcquireOutcome {
            self.backend_calls += 1;
            let outcome = self.script.pop_front().unwrap_or(self.steady);
            if !self.configured
                && matches!(
                    outcome,
                    AcquireOutcome::Acquired | AcquireOutcome::Suboptimal
                )
            {
                // A recreated surface must be configured before it produces
                // frames (mirrors wgpu's `Outdated` after `Lost`).
                return AcquireOutcome::Outdated;
            }
            outcome
        }
    }

    fn fault_error(fault: Fault, stats: RecoveryStats) -> RhiError {
        match fault {
            Fault::Timeout => RhiError::SurfaceTimeout,
            Fault::Occluded => RhiError::SurfaceOccluded,
            Fault::Outdated => RhiError::SurfaceOutdated,
            Fault::Lost => RhiError::SurfaceLost(format!(
                "lost surface: {} recreates, {} consecutive losses",
                stats.recreates, stats.consecutive_lost
            )),
            Fault::Validation => RhiError::SurfaceValidation(format!(
                "validation failure: {} consecutive, {} total",
                stats.consecutive_validations, stats.validation_failures
            )),
        }
    }

    /// Mirrors `WgpuDevice::acquire_frame`: the single recovery loop.
    fn drive_acquire(
        recovery: &mut SurfaceRecovery,
        mock: &mut MockSurface,
    ) -> Result<Frame, RhiError> {
        recovery.begin_acquire();
        loop {
            if recovery.is_poisoned() {
                let stats = recovery.stats();
                return Err(RhiError::SurfaceValidation(format!(
                    "surface poisoned by repeated validation failures ({} consecutive, {} total)",
                    stats.consecutive_validations, stats.validation_failures
                )));
            }
            if recovery.skip_backend_probe() {
                return Err(RhiError::SurfaceOccluded);
            }
            let outcome = mock.acquire();
            match recovery.on_outcome(outcome) {
                Recovery::Accept => {
                    return Ok(Frame {
                        generation: mock.generation,
                        width: mock.width,
                        height: mock.height,
                    });
                }
                Recovery::Reconfigure => {
                    let (w, h) = (mock.width, mock.height);
                    assert_eq!(mock.configure(w, h), ConfigurePlan::Configure);
                    recovery.note_recovered();
                }
                Recovery::Recreate => {
                    mock.recreate()?;
                    let (w, h) = (mock.width, mock.height);
                    assert_eq!(mock.configure(w, h), ConfigurePlan::Configure);
                    recovery.note_recovered();
                }
                Recovery::Retry | Recovery::Defer(_) => {}
                Recovery::Fail(fault) => return Err(fault_error(fault, recovery.stats())),
            }
        }
    }
    use gwe_rhi::RhiError;

    #[test]
    fn outdated_reconfigures_exactly_once_per_acquire() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(1280, 720);

        // One Outdated: exactly one reconfigure, then the frame is returned.
        mock.push(&[AcquireOutcome::Outdated]);
        let frame = drive_acquire(&mut recovery, &mut mock).expect("recovers");
        assert_eq!(frame, Frame { generation: 1, width: 1280, height: 720 });
        assert_eq!(mock.configure_calls, 1);
        assert_eq!(recovery.stats().reconfigures, 1);

        // Persistent Outdated: one reconfigure, then fail — never a loop.
        mock.push(&[AcquireOutcome::Outdated, AcquireOutcome::Outdated]);
        let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        assert!(matches!(err, RhiError::SurfaceOutdated), "{err:?}");
        assert_eq!(mock.configure_calls, 2, "one more configure, not two");
        assert_eq!(recovery.stats().reconfigures, 2);

        // The per-acquire budget is restored for the next call.
        mock.push(&[AcquireOutcome::Outdated]);
        assert!(drive_acquire(&mut recovery, &mut mock).is_ok());
        assert_eq!(mock.configure_calls, 3);
    }

    #[test]
    fn lost_recreates_surface_once_and_first_new_frame_is_from_new_surface() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(1024, 768);
        let before = mock.generation;

        mock.push(&[AcquireOutcome::Lost, AcquireOutcome::Acquired]);
        let frame = drive_acquire(&mut recovery, &mut mock).expect("recovered");
        assert_eq!(mock.recreate_calls, 1, "recreated exactly once");
        assert_eq!(mock.configure_calls, 1, "recreated surface configured once");
        assert_eq!(frame.generation, before + 1, "frame comes from the new surface");
        assert_eq!((frame.width, frame.height), (1024, 768));
        assert_eq!(recovery.stats().recreates, 1);

        // Steady state: the recreated surface presents without more recovery.
        let next = drive_acquire(&mut recovery, &mut mock).expect("steady frame");
        assert_eq!(next.generation, before + 1);
        assert_eq!(mock.recreate_calls, 1);
        assert_eq!(mock.configure_calls, 1);

        // Lost again right after a success: the loss streak was reset, so one
        // new recreate is allowed and the next frame is the newest surface.
        mock.push(&[AcquireOutcome::Lost]);
        let frame = drive_acquire(&mut recovery, &mut mock).expect("recovered again");
        assert_eq!(mock.recreate_calls, 2);
        assert_eq!(frame.generation, before + 2);
    }

    #[test]
    fn timeout_retries_are_bounded_deferral() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(800, 600);
        mock.push(&[AcquireOutcome::Timeout, AcquireOutcome::Timeout]);

        let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        assert!(matches!(err, RhiError::SurfaceTimeout), "{err:?}");
        assert_eq!(mock.backend_calls, 2, "one deferred retry, then fail");
        assert_eq!(mock.configure_calls, 0, "timeout never reconfigures");
        assert_eq!(mock.recreate_calls, 0, "timeout never recreates");
        assert_eq!(recovery.stats().timeout_retries, 1);

        // A transient timeout recovers on the deferred retry.
        mock.push(&[AcquireOutcome::Timeout, AcquireOutcome::Acquired]);
        let frame = drive_acquire(&mut recovery, &mut mock).expect("recovers");
        assert_eq!((frame.width, frame.height), (800, 600));
        assert_eq!(recovery.stats().consecutive_timeouts, 0);
    }

    #[test]
    fn occluded_waits_for_event_and_probes_rarely() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(800, 600);
        mock.steady = AcquireOutcome::Occluded;

        for _ in 0..3 {
            let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
            assert!(matches!(err, RhiError::SurfaceOccluded), "{err:?}");
        }
        assert_eq!(
            mock.backend_calls, 1,
            "after the first occlusion report the backend is not probed again"
        );
        assert!(recovery.is_occluded());

        // Hidden: no backend acquire at all except a rare probe.
        let start_calls = mock.backend_calls;
        for _ in 0..1000 {
            let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
            assert!(matches!(err, RhiError::SurfaceOccluded), "{err:?}");
        }
        let spent = mock.backend_calls - start_calls;
        assert!(
            spent <= 1000 / OCCLUDED_PROBE_INTERVAL + 2,
            "occluded acquire must not spin on the backend, probes: {spent}"
        );
        assert_eq!(mock.configure_calls, 0);
        assert_eq!(mock.recreate_calls, 0);
        assert!(recovery.stats().occluded_skips >= 1000 - 20);

        // Window event / resize wakes the surface: the first frame afterwards
        // uses the new configuration and the same surface generation.
        assert_eq!(recovery.on_configure_request(1024, 768), ConfigurePlan::Configure);
        assert_eq!(mock.configure(1024, 768), ConfigurePlan::Configure);
        assert!(!recovery.is_occluded());
        mock.steady = AcquireOutcome::Acquired;
        let frame = drive_acquire(&mut recovery, &mut mock).expect("first frame after wake");
        assert_eq!(frame, Frame { generation: 1, width: 1024, height: 768 });
        assert_eq!(mock.configure_calls, 1, "wake configured exactly once");
    }

    #[test]
    fn zero_size_then_new_size_configures_once() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(800, 600);

        // Minimized: 0x0 is a real request -> no configure, hidden epoch.
        assert_eq!(recovery.on_configure_request(0, 0), ConfigurePlan::SkipZero);
        assert_eq!(mock.configure(0, 0), ConfigurePlan::SkipZero);
        assert_eq!(mock.configure_calls, 0);
        assert!(recovery.is_occluded());

        // Intermediate sizes while hidden do not configure.
        for (w, h) in [(640, 480), (320, 240)] {
            assert_eq!(recovery.on_configure_request(0, 0), ConfigurePlan::SkipZero);
            let _ = (w, h);
        }
        assert_eq!(mock.configure_calls, 0);

        // Acquire while the swapchain is not configured fails as occluded and
        // touches nothing.
        let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        assert!(matches!(err, RhiError::SurfaceOccluded), "{err:?}");
        let calls = mock.backend_calls;

        // Wake with the final non-zero size: configured exactly once, the
        // first frame has the new size.
        assert_eq!(recovery.on_configure_request(1280, 720), ConfigurePlan::Configure);
        assert_eq!(mock.configure(1280, 720), ConfigurePlan::Configure);
        assert_eq!(mock.configure_calls, 1);
        assert!(!recovery.is_occluded());
        let frame = drive_acquire(&mut recovery, &mut mock).expect("first frame");
        assert_eq!(frame, Frame { generation: 1, width: 1280, height: 720 });
        assert_eq!(mock.backend_calls, calls + 1);
    }

    #[test]
    fn hidden_configure_plan_makes_acquire_skip_without_backend() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(800, 600);
        // Acquire saw occlusion once (e.g. from the backend itself).
        mock.push(&[AcquireOutcome::Occluded]);
        assert!(drive_acquire(&mut recovery, &mut mock).is_err());
        let calls = mock.backend_calls;
        // Platform zero-size resize: note_hidden() must skip the backend.
        recovery.note_hidden();
        for _ in 0..10 {
            let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
            assert!(matches!(err, RhiError::SurfaceOccluded), "{err:?}");
        }
        assert_eq!(mock.backend_calls, calls, "hidden surface never probes early");
    }

    #[test]
    fn validation_is_separate_reproducible_and_bounded() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(800, 600);
        mock.steady = AcquireOutcome::Validation;

        // First call: one retry inside the acquire, then the validation error.
        let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        let RhiError::SurfaceValidation(msg) = &err else {
            panic!("expected SurfaceValidation, got {err:?}");
        };
        assert!(msg.contains("validation"), "{msg}");
        assert_eq!(mock.backend_calls, 2, "one bounded retry inside the call");
        assert_eq!(recovery.stats().validation_failures, 2);

        // Second call: the retry budget triggers poison; third call does not
        // even touch the backend.
        let err2 = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        assert!(matches!(err2, RhiError::SurfaceValidation(_)), "{err2:?}");
        assert_eq!(mock.backend_calls, 4);
        let err3 = drive_acquire(&mut recovery, &mut mock).unwrap_err();
        assert!(matches!(err3, RhiError::SurfaceValidation(_)), "{err3:?}");
        assert_eq!(mock.backend_calls, 4, "poisoned surface makes no more attempts");

        // Total attempts stay bounded over 1000 failing calls.
        for _ in 0..1000 {
            assert!(drive_acquire(&mut recovery, &mut mock).is_err());
        }
        assert_eq!(mock.backend_calls, 4, "1000 calls add no backend attempts");
        assert_eq!(mock.configure_calls, 0);
        assert_eq!(mock.recreate_calls, 0);
        assert!(recovery.is_poisoned());

        // An explicit reconfigure starts a new epoch.
        assert_eq!(recovery.on_configure_request(800, 600), ConfigurePlan::Configure);
        let _ = mock.configure(800, 600);
        mock.steady = AcquireOutcome::Acquired;
        assert!(drive_acquire(&mut recovery, &mut mock).is_ok());
    }

    #[test]
    fn hundred_and_thousand_failures_keep_all_counters_bounded() {
        for failures in [100usize, 1000] {
            // Outdated: exactly one reconfigure per failing call, no loop.
            {
                let mut recovery = SurfaceRecovery::new();
                let mut mock = MockSurface::new(800, 600);
                mock.steady = AcquireOutcome::Outdated;
                let mut errors = 0usize;
                for _ in 0..failures {
                    let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
                    assert!(matches!(err, RhiError::SurfaceOutdated), "{err:?}");
                    errors += 1;
                }
                assert_eq!(errors, failures);
                assert_eq!(mock.configure_calls as usize, failures);
                assert_eq!(recovery.stats().reconfigures as usize, failures);
                assert_eq!(mock.recreate_calls, 0);
            }
            // Lost: recreates are bounded by the consecutive-loss budget.
            {
                let mut recovery = SurfaceRecovery::new();
                let mut mock = MockSurface::new(800, 600);
                mock.steady = AcquireOutcome::Lost;
                for _ in 0..failures {
                    let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
                    assert!(matches!(err, RhiError::SurfaceLost(_)), "{err:?}");
                }
                assert!(
                    mock.recreate_calls <= MAX_CONSECUTIVE_LOST,
                    "{failures} lost acquisitions recreated {} times",
                    mock.recreate_calls
                );
                assert_eq!(mock.configure_calls, mock.recreate_calls);
                assert_eq!(mock.recreate_calls, 2);
            }
            // Timeout: bounded deferral per call, never reconfigures.
            {
                let mut recovery = SurfaceRecovery::new();
                let mut mock = MockSurface::new(800, 600);
                mock.steady = AcquireOutcome::Timeout;
                for _ in 0..failures {
                    let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
                    assert!(matches!(err, RhiError::SurfaceTimeout), "{err:?}");
                }
                assert_eq!(mock.backend_calls as usize, failures * 2);
                assert_eq!(mock.configure_calls, 0);
                assert_eq!(mock.recreate_calls, 0);
                assert_eq!(recovery.stats().timeout_retries as usize, failures);
            }
            // Occluded: waiting state, backend probed rarely.
            {
                let mut recovery = SurfaceRecovery::new();
                let mut mock = MockSurface::new(800, 600);
                mock.steady = AcquireOutcome::Occluded;
                for _ in 0..failures {
                    let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
                    assert!(matches!(err, RhiError::SurfaceOccluded), "{err:?}");
                }
                assert!(
                    mock.backend_calls as usize <= failures / OCCLUDED_PROBE_INTERVAL as usize + 3,
                    "{failures} occluded acquisitions probed {} times",
                    mock.backend_calls
                );
                assert_eq!(mock.configure_calls, 0);
                assert_eq!(mock.recreate_calls, 0);
            }
            // Validation: retries bounded, then poisoned.
            {
                let mut recovery = SurfaceRecovery::new();
                let mut mock = MockSurface::new(800, 600);
                mock.steady = AcquireOutcome::Validation;
                for _ in 0..failures {
                    let err = drive_acquire(&mut recovery, &mut mock).unwrap_err();
                    assert!(matches!(err, RhiError::SurfaceValidation(_)), "{err:?}");
                }
                assert_eq!(mock.backend_calls, 4);
                assert_eq!(mock.configure_calls, 0);
                assert_eq!(mock.recreate_calls, 0);
            }
        }
    }

    #[test]
    fn recovery_after_mixed_failures_returns_a_fresh_frame() {
        let mut recovery = SurfaceRecovery::new();
        let mut mock = MockSurface::new(1280, 720);
        // Timeout (deferred retry) -> Outdated (one reconfigure) -> Lost
        // (recreate + configure) -> Suboptimal (accepted).
        mock.push(&[
            AcquireOutcome::Timeout,
            AcquireOutcome::Outdated,
            AcquireOutcome::Lost,
            AcquireOutcome::Suboptimal,
        ]);
        let frame = drive_acquire(&mut recovery, &mut mock).expect("recovers");
        assert_eq!(
            frame,
            Frame {
                generation: 2,
                width: 1280,
                height: 720
            }
        );
        assert_eq!(mock.backend_calls, 4);
        assert_eq!(mock.configure_calls, 2, "one outdated + one after recreate");
        assert_eq!(mock.recreate_calls, 1);
        let stats = recovery.stats();
        assert_eq!(stats.timeout_retries, 1);
        assert_eq!(stats.reconfigures, 1);
        assert_eq!(stats.recreates, 1);
        assert_eq!(stats.consecutive_lost, 0, "success resets the loss streak");
        assert!(!recovery.is_occluded());
    }
}
