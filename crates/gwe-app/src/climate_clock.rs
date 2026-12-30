const DAYS_PER_YEAR: u32 = 365;
const HOURS_PER_DAY: f32 = 24.0;
const SECONDS_PER_HOUR: f64 = 3600.0;
const SECONDS_PER_DAY: f64 = 86_400.0;
const SECONDS_PER_YEAR: f64 = SECONDS_PER_DAY * DAYS_PER_YEAR as f64;
const MS_PER_YEAR: u128 = 86_400_000 * DAYS_PER_YEAR as u128;

#[derive(Debug)]
pub(crate) struct CalendarSample {
    pub day: f32,
    pub hour: f32,
    /// Seconds of campaign or autonomous calendar time. A fixed date uses frame time.
    pub elapsed: f32,
    /// A time source or its settings changed, or the campaign timestamp went backwards.
    pub reset: bool,
}

#[derive(Default)]
pub(crate) struct ClimateClock {
    settings: Option<(u32, f32, f32)>,
    stamp: Option<(u64, u128)>,
    pub(crate) year_seconds: f64,
    pub(crate) resume: Option<f64>,
}

impl ClimateClock {
    /// A committed seamless transfer aligns campaign time but advances the world epoch.
    pub(crate) fn travel(&mut self, stamp: Option<(u64, u128)>) {
        if let (Some((epoch, _)), Some((next, _))) = (&mut self.stamp, stamp) {
            *epoch = next;
        }
    }

    pub(crate) fn advance(
        &mut self,
        stamp: Option<(u64, u128)>,
        dt: f32,
        start_day: u32,
        start_hour: f32,
        day_seconds: f32,
    ) -> CalendarSample {
        let start_hour = if start_hour.is_finite() {
            start_hour
        } else {
            0.0
        };
        let cycle = if stamp.is_none() && day_seconds.is_finite() {
            day_seconds.max(0.0)
        } else {
            0.0
        };
        let settings = (start_day, start_hour, cycle);
        let date_changed = self.settings.replace(settings) != Some(settings);
        let previous_stamp = std::mem::replace(&mut self.stamp, stamp);
        let start = f64::from(start_day % DAYS_PER_YEAR) * SECONDS_PER_DAY
            + f64::from(start_hour) * SECONDS_PER_HOUR;

        let (elapsed, reset) = match (previous_stamp, stamp) {
            (previous, Some((epoch, ms))) => {
                // Reduce the timestamp before conversion to retain its sub-day precision.
                self.year_seconds =
                    (start + (ms % MS_PER_YEAR) as f64 / 1000.0).rem_euclid(SECONDS_PER_YEAR);
                match previous {
                    Some((old_epoch, old_ms))
                        if !date_changed && old_epoch == epoch && old_ms <= ms =>
                    {
                        ((ms - old_ms) as f64 / 1000.0, false)
                    }
                    _ => (0.0, true),
                }
            }
            (previous, None) if date_changed || previous.is_some() => {
                self.year_seconds = start.rem_euclid(SECONDS_PER_YEAR);
                (0.0, true)
            }
            (_, None) => {
                let dt = if dt.is_finite() {
                    f64::from(dt.max(0.0))
                } else {
                    0.0
                };
                if cycle > 0.0 {
                    let elapsed = dt * SECONDS_PER_DAY / f64::from(cycle);
                    self.year_seconds = (self.year_seconds + elapsed % SECONDS_PER_YEAR)
                        .rem_euclid(SECONDS_PER_YEAR);
                    (elapsed, false)
                } else {
                    // A fixed date still allows precipitation to accumulate.
                    (dt, false)
                }
            }
        };

        if let Some(seconds) = self.resume.take() {
            if stamp.is_none() {
                self.year_seconds = seconds;
            }
        }
        let day = self.year_seconds / SECONDS_PER_DAY;
        let hour = (self.year_seconds % SECONDS_PER_DAY) / SECONDS_PER_HOUR;
        CalendarSample {
            // Conversion to f32 can round up to the following day before midnight.
            day: (day as f32).min(
                ((day.floor() + 1.0) as f32)
                    .min(DAYS_PER_YEAR as f32)
                    .next_down(),
            ),
            hour: (hour as f32).min(HOURS_PER_DAY.next_down()),
            elapsed: elapsed.min(f64::from(f32::MAX)) as f32,
            reset,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(actual: f32, expected: f32, tolerance: f32) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{actual} != {expected}"
        );
    }

    #[test]
    fn autonomous_day_cycle_is_independent_of_frame_rate() {
        for hz in [30, 60, 120] {
            let mut clock = ClimateClock::default();
            let first = clock.advance(None, 0.0, 100, 8.0, 24.0);
            assert!(first.reset);
            let mut elapsed = 0.0;
            let mut sample = first;
            for _ in 0..hz * 3 {
                sample = clock.advance(None, 1.0 / hz as f32, 100, 8.0, 24.0);
                assert!(!sample.reset);
                elapsed += f64::from(sample.elapsed);
            }
            near(sample.day, 100.0 + 11.0 / 24.0, 1e-5);
            near(sample.hour, 11.0, 1e-5);
            assert!((elapsed - 10_800.0).abs() < 0.001);
        }
    }

    #[test]
    fn autonomous_clock_wraps_at_midnight_and_new_year() {
        let mut clock = ClimateClock::default();
        let initial = clock.advance(None, 0.0, 364, 23.5, 24.0);
        assert!(initial.reset);
        let midnight = clock.advance(None, 0.5, 364, 23.5, 24.0);
        assert_eq!(midnight.day, 0.0);
        assert_eq!(midnight.hour, 0.0);
        assert_eq!(midnight.elapsed, 1800.0);
        assert!(!midnight.reset);
    }

    #[test]
    fn campaign_clock_wraps_at_midnight_and_new_year() {
        let mut clock = ClimateClock::default();
        for (start_day, next_day) in [(50, 51), (364, 0)] {
            let before = clock.advance(Some((7, 3_599_999)), 0.0, start_day, 23.0, 0.0);
            assert_eq!(before.day.floor(), start_day as f32);
            assert!((23.99..24.0).contains(&before.hour));
            let midnight = clock.advance(Some((7, 3_600_000)), 9.0, start_day, 23.0, 0.0);
            assert_eq!(midnight.day, next_day as f32);
            assert_eq!(midnight.hour, 0.0);
            assert_eq!(midnight.elapsed, 0.001);
            assert!(!midnight.reset);
        }
    }

    #[test]
    fn large_campaign_stamps_keep_their_millisecond_offset() {
        let mut clock = ClimateClock::default();
        let base = MS_PER_YEAR * (u128::MAX / MS_PER_YEAR - 1);
        let first = clock.advance(Some((1, base)), 0.0, 0, 0.0, 0.0);
        assert!(first.reset);
        assert_eq!(first.elapsed, 0.0);
        let next = clock.advance(Some((1, base + 1)), 4.0, 0, 0.0, 0.0);
        assert_eq!(next.elapsed, 0.001);
        near(next.hour, 0.001 / 3600.0, 1e-12);
    }

    #[test]
    fn repeated_campaign_stamp_pauses_but_a_fixed_autonomous_date_can_accumulate() {
        let mut clock = ClimateClock::default();
        let stamp = Some((9, 1_000));
        let first = clock.advance(stamp, 0.0, 35, 18.0, 12.0);
        let paused = clock.advance(stamp, 25.0, 35, 18.0, 12.0);
        assert_eq!(paused.day, first.day);
        assert_eq!(paused.hour, first.hour);
        assert_eq!(paused.elapsed, 0.0);
        assert!(!paused.reset);

        let exit = clock.advance(None, 25.0, 35, 18.0, 0.0);
        assert!(exit.reset);
        assert_eq!(exit.elapsed, 0.0);
        let fixed = clock.advance(None, 25.0, 35, 18.0, 0.0);
        assert_eq!(fixed.day, 35.75);
        assert_eq!(fixed.hour, 18.0);
        assert_eq!(fixed.elapsed, 25.0);
        assert!(!fixed.reset);
    }

    #[test]
    fn rebases_on_epoch_rollback_and_date_settings() {
        let mut clock = ClimateClock::default();
        for (stamp, start_day, start_hour) in [
            ((1, 86_400_000), 10, 4.0),
            ((2, 172_800_000), 10, 4.0),
            ((2, 86_400_000), 10, 4.0),
            ((2, 86_401_000), 80, 4.0),
            ((2, 86_402_000), 80, 6.0),
        ] {
            let rebased = clock.advance(Some(stamp), 9.0, start_day, start_hour, 24.0);
            assert!(rebased.reset);
            assert_eq!(rebased.elapsed, 0.0);
        }
        let resumed = clock.advance(Some((2, 86_403_000)), 9.0, 80, 6.0, 24.0);
        assert!(!resumed.reset);
        assert_eq!(resumed.elapsed, 1.0);
        assert_eq!(resumed.day.floor(), 81.0);
        near(resumed.hour, 6.0 + 3.0 / 3600.0, 1e-6);
    }
    #[test]
    fn aligned_travel_keeps_weather_but_does_not_hide_rollback() {
        let mut clock = ClimateClock::default();
        clock.advance(Some((4, 4000)), 0., 0, 12., 0.);
        clock.travel(Some((5, 4100)));
        assert!(!clock.advance(Some((5, 4100)), 0., 0, 12., 0.).reset);
        clock.travel(Some((6, 2000)));
        assert!(clock.advance(Some((6, 2000)), 0., 0, 12., 0.).reset);
    }
}
