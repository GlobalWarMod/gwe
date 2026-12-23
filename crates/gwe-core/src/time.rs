//! Fixed-step simulation clock and interpolation alpha.

/// Default simulation tick rate: 60 Hz.
pub const DEFAULT_TICK_HZ: u32 = 60;

/// Default maximum number of ticks executed for a single [`SimClock::advance`] call.
pub const DEFAULT_MAX_CATCHUP: u32 = 4;

/// Fixed-step simulation clock.
///
/// The clock accumulates real frame time and converts it into a whole number of fixed ticks.
/// Leftover time is exposed as [`alpha`](Self::alpha) for render interpolation between ticks.
/// When a frame takes too long, catch-up is limited to `max_catchup` ticks per `advance` and the
/// excess backlog is dropped so the simulation slows down instead of spiralling.
///
/// ```
/// use gwe_core::SimClock;
///
/// let mut clock = SimClock::new(60);
/// let ticks: Vec<u64> = clock.advance(1.0 / 30.0).collect();
/// assert_eq!(ticks, vec![1, 2]);
/// assert_eq!(clock.tick_count(), 2);
/// ```
#[derive(Clone, Debug)]
pub struct SimClock {
    hz: u32,
    step: f64,
    accumulator: f64,
    max_catchup: u32,
    alpha: f32,
    tick: u64,
}

impl SimClock {
    /// Creates a clock ticking at `hz` hertz (panics if `hz == 0`).
    pub fn new(hz: u32) -> Self {
        assert!(hz > 0, "tick rate must be non-zero");
        Self {
            hz,
            step: 1.0 / hz as f64,
            accumulator: 0.0,
            max_catchup: DEFAULT_MAX_CATCHUP,
            alpha: 0.0,
            tick: 0,
        }
    }

    /// Creates a 60 Hz clock.
    pub fn sixty_hz() -> Self {
        Self::new(DEFAULT_TICK_HZ)
    }

    /// Overrides the maximum catch-up ticks per [`advance`](Self::advance) call (`0` clamps to 1).
    pub fn with_max_catchup(mut self, max_catchup: u32) -> Self {
        self.max_catchup = max_catchup.max(1);
        self
    }

    /// Sets the maximum catch-up ticks per [`advance`](Self::advance) call.
    pub fn set_max_catchup(&mut self, max_catchup: u32) {
        self.max_catchup = max_catchup.max(1);
    }

    /// Tick rate in hertz.
    pub fn hz(&self) -> u32 {
        self.hz
    }

    /// Fixed step duration in seconds.
    pub fn step(&self) -> f32 {
        self.step as f32
    }

    /// Maximum catch-up ticks per advance call.
    pub fn max_catchup(&self) -> u32 {
        self.max_catchup
    }

    /// Total number of ticks emitted by [`advance`](Self::advance).
    pub fn tick_count(&self) -> u64 {
        self.tick
    }

    /// Interpolation factor in `[0, 1)` between the previous and next simulation tick.
    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Accumulated but not yet consumed simulation time in seconds.
    pub fn accumulated(&self) -> f32 {
        self.accumulator as f32
    }

    /// Resets tick counter, accumulator and alpha.
    pub fn reset(&mut self) {
        self.accumulator = 0.0;
        self.alpha = 0.0;
        self.tick = 0;
    }

    /// Feeds real elapsed time `dt` (seconds) and returns an iterator over the due tick indices
    /// (1-based). Each call to `next()` advances [`tick_count`](Self::tick_count) by one.
    ///
    /// Non-finite, zero or negative `dt` is ignored. At most `max_catchup` ticks are produced per
    /// call; any excess backlog is dropped and alpha resets to zero.
    pub fn advance(&mut self, dt: f32) -> Ticks<'_> {
        if dt.is_finite() && dt > 0.0 {
            self.accumulator += dt as f64;
        }

        let due = (self.accumulator / self.step).floor();
        let max = self.max_catchup as f64;
        let pending = if due > max {
            // Overloaded frame: drop the whole backlog so the next frame starts clean.
            self.accumulator = 0.0;
            self.max_catchup
        } else {
            let pending = due.max(0.0) as u32;
            self.accumulator -= pending as f64 * self.step;
            pending
        };

        // Guard against tiny negative values introduced by float rounding.
        let remainder = (self.accumulator / self.step).clamp(0.0, 0.999_999) as f32;
        self.alpha = remainder;

        Ticks {
            clock: self,
            remaining: pending,
        }
    }
}

impl Default for SimClock {
    fn default() -> Self {
        Self::sixty_hz()
    }
}

/// Iterator over the ticks due after [`SimClock::advance`].
///
/// Yields 1-based tick indices and advances the clock once per yielded tick.
pub struct Ticks<'a> {
    clock: &'a mut SimClock,
    remaining: u32,
}

impl Iterator for Ticks<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.clock.tick += 1;
        Some(self.clock.tick)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.remaining as usize;
        (n, Some(n))
    }
}

impl ExactSizeIterator for Ticks<'_> {
    fn len(&self) -> usize {
        self.remaining as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: f32 = 1.0 / 60.0;

    #[test]
    fn one_step_produces_one_tick() {
        let mut clock = SimClock::sixty_hz();
        assert_eq!(clock.hz(), 60);
        assert!((clock.step() - STEP).abs() < 1e-6);
        let ticks: Vec<u64> = clock.advance(STEP).collect();
        assert_eq!(ticks, vec![1]);
        assert_eq!(clock.tick_count(), 1);
        assert!(clock.alpha() < 1e-4, "alpha={}", clock.alpha());
    }

    #[test]
    fn small_dt_accumulates_and_drifts_free() {
        let mut clock = SimClock::new(60);
        let quarter = STEP / 4.0;
        for i in 1..=3 {
            let ticks: Vec<u64> = clock.advance(quarter).collect();
            assert!(ticks.is_empty(), "unexpected tick at quarter {i}");
            assert!((clock.alpha() - i as f32 * 0.25).abs() < 1e-3, "alpha={}", clock.alpha());
        }
        let ticks: Vec<u64> = clock.advance(quarter).collect();
        assert_eq!(ticks, vec![1]);
        assert_eq!(clock.tick_count(), 1);
        assert!(clock.alpha() < 1e-3, "alpha={}", clock.alpha());
    }

    #[test]
    fn catch_up_runs_multiple_ticks() {
        let mut clock = SimClock::new(60).with_max_catchup(8);
        let ticks: Vec<u64> = clock.advance(STEP * 3.0).collect();
        assert_eq!(ticks, vec![1, 2, 3]);
        let ticks: Vec<u64> = clock.advance(STEP * 2.0 + STEP * 0.5).collect();
        assert_eq!(ticks, vec![4, 5]);
        assert!((clock.alpha() - 0.5).abs() < 1e-3);
        assert_eq!(clock.tick_count(), 5);
    }

    #[test]
    fn catch_up_is_capped_and_backlog_dropped() {
        let mut clock = SimClock::new(60).with_max_catchup(4);
        let ticks: Vec<u64> = clock.advance(2.0).collect();
        assert_eq!(ticks, vec![1, 2, 3, 4]);
        assert_eq!(clock.alpha(), 0.0);
        // Dropped backlog must not trigger extra ticks on the next (zero-length) frame.
        assert_eq!(clock.advance(0.0).count(), 0);
        assert_eq!(clock.advance(STEP * 0.5).count(), 0);
        assert_eq!(clock.tick_count(), 4);
        assert!((clock.alpha() - 0.5).abs() < 1e-3);
    }

    #[test]
    fn iterator_len_matches_pending_ticks() {
        let mut clock = SimClock::new(60);
        let mut ticks = clock.advance(STEP * 2.0);
        assert_eq!(ticks.len(), 2);
        assert_eq!(ticks.next(), Some(1));
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks.next(), Some(2));
        assert_eq!(ticks.len(), 0);
        assert_eq!(ticks.next(), None);
        assert_eq!(clock.tick_count(), 2);
    }

    #[test]
    fn invalid_dt_is_ignored() {
        let mut clock = SimClock::new(60);
        assert_eq!(clock.advance(-1.0).count(), 0);
        assert_eq!(clock.advance(f32::NAN).count(), 0);
        assert_eq!(clock.advance(f32::INFINITY).count(), 0);
        assert_eq!(clock.tick_count(), 0);
        assert_eq!(clock.alpha(), 0.0);
    }

    #[test]
    fn reset_clears_state() {
        let mut clock = SimClock::new(60);
        assert_eq!(clock.advance(STEP * 1.5).count(), 1);
        clock.reset();
        assert_eq!(clock.tick_count(), 0);
        assert_eq!(clock.alpha(), 0.0);
        assert_eq!(clock.advance(STEP * 0.5).count(), 0);
        assert!((clock.alpha() - 0.5).abs() < 1e-3);
    }

    #[test]
    fn high_frequency_does_not_lose_ticks() {
        let mut clock = SimClock::new(240).with_max_catchup(16);
        let mut total = 0u64;
        let frame = 1.0 / 60.0;
        for _ in 0..60 {
            total += clock.advance(frame).count() as u64;
        }
        assert_eq!(total, 240);
        assert_eq!(clock.tick_count(), 240);
    }
}
