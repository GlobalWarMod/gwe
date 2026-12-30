//! Temperature and precipitation phase for an artistic temperate climate.

use std::f32::consts::{PI, TAU};

const DAYS_PER_YEAR: f32 = 365.0;
// January through December, with evenly spaced values at mid-month.
const MONTHLY_MEAN_C: [f32; 12] = [
    -5.0, -3.0, 2.0, 9.0, 15.0, 19.0, 22.0, 21.0, 15.0, 9.0, 3.0, -2.0,
];
const ANOMALY_KNOTS: u32 = 52;
const DEFAULT_RAIN_THRESHOLD_C: f32 = 2.5;

#[derive(Clone, Copy)]
pub(crate) struct ThermalConfig {
    pub seed: u32,
    pub offset: f32,
    pub override_c: Option<f32>,
    pub underground: bool,
    pub overcast: f32,
    /// Surface ground response time in climate seconds.
    pub ground_tau: f32,
    pub rain_threshold: f32,
}

pub(crate) struct ThermalSample {
    pub air: f32,
    pub ground: f32,
    pub snow_fraction: f32,
    /// Winter, spring, summer, autumn.
    pub season: [f32; 4],
}

#[derive(Default)]
pub(crate) struct ClimateTemperature {
    pub(crate) ground: Option<f32>,
}

impl ClimateTemperature {
    /// `day` already includes the fraction of the day. `hour` drives the
    /// diurnal profile, and `dt` is elapsed climate time in seconds.
    pub(crate) fn sample(
        &mut self,
        day: f32,
        hour: f32,
        dt: f32,
        reset: bool,
        config: ThermalConfig,
    ) -> ThermalSample {
        let year = day / DAYS_PER_YEAR;
        let air = config.override_c.unwrap_or_else(|| {
            let profile = if config.underground {
                // Rock damps seasonal swings and shifts the warmest point into autumn.
                10.0 + 2.0 * ((year - 0.70) * TAU).cos()
            } else {
                let month = (year * 12.0 - 0.5).rem_euclid(12.0);
                let from = month as usize % 12;
                let to = (from + 1) % 12;
                let mean = MONTHLY_MEAN_C[from]
                    + (MONTHLY_MEAN_C[to] - MONTHLY_MEAN_C[from]) * smoothstep(month.fract());
                let amplitude = 5.0 - 3.0 * config.overcast.clamp(0.0, 1.0);
                mean + daily_wave(hour) * amplitude + anomaly(year, config.seed)
            };
            profile + config.offset
        });

        let ground = match (reset, self.ground) {
            (true, _) | (_, None) => air,
            (false, Some(previous)) if dt <= 0.0 => previous,
            (false, Some(_)) if config.ground_tau <= 0.0 => air,
            (false, Some(previous)) => {
                let tau = config.ground_tau * if config.underground { 4.0 } else { 1.0 };
                // Accurate even when a frame is much shorter than the response time.
                let response = -(-dt / tau).exp_m1();
                previous + (air - previous) * response
            }
        };
        self.ground = Some(ground);

        let snow_fraction = if config.underground {
            0.0
        } else {
            let threshold = if config.rain_threshold.is_finite() && config.rain_threshold > 0.0 {
                config.rain_threshold
            } else {
                DEFAULT_RAIN_THRESHOLD_C
            };
            1.0 - smoothstep((air / threshold).clamp(0.0, 1.0))
        };

        // Center winter in mid-January, then advance one season per quarter.
        let quarter = (year * 4.0 - 1.0 / 6.0).rem_euclid(4.0);
        let from = quarter as usize % 4;
        let to = smoothstep(quarter.fract());
        let mut season = [0.0; 4];
        season[from] = 1.0 - to;
        season[(from + 1) % 4] = to;

        ThermalSample {
            air,
            ground,
            snow_fraction,
            season,
        }
    }
}

fn smoothstep(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

fn daily_wave(hour: f32) -> f32 {
    let since_dawn = (hour - 6.0).rem_euclid(24.0);
    let phase = if since_dawn < 9.0 {
        since_dawn / 9.0
    } else {
        (24.0 - since_dawn) / 15.0
    };
    -(phase * PI).cos()
}

fn anomaly(year: f32, seed: u32) -> f32 {
    let week = year * ANOMALY_KNOTS as f32;
    let from = week as u32 % ANOMALY_KNOTS;
    let a = anomaly_knot(from, seed);
    let b = anomaly_knot((from + 1) % ANOMALY_KNOTS, seed);
    a + (b - a) * smoothstep(week.fract())
}

fn anomaly_knot(week: u32, seed: u32) -> f32 {
    let mut bits = seed ^ week.wrapping_mul(0x9e37_79b9);
    bits = (bits ^ (bits >> 16)).wrapping_mul(0x7feb_352d);
    bits = (bits ^ (bits >> 15)).wrapping_mul(0x846c_a68b);
    bits ^= bits >> 16;
    // Convert the high 24 bits to a stable sample in [-3, +3] Celsius.
    (bits >> 8) as f32 * (6.0 / 16_777_215.0) - 3.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ThermalConfig {
        ThermalConfig {
            seed: 42,
            offset: 0.0,
            override_c: None,
            underground: false,
            overcast: 0.0,
            ground_tau: 3600.0,
            rain_threshold: 2.5,
        }
    }

    fn assert_near(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.001, "{actual} vs {expected}");
    }

    #[test]
    fn precipitation_uses_air_temperature_and_configured_threshold() {
        let mut climate = ClimateTemperature::default();
        let mut config = config();
        config.offset = 10.0;
        for (air, expected_snow) in [(-5.0, 1.0), (0.0, 1.0), (1.25, 0.5), (2.5, 0.0), (5.0, 0.0)] {
            config.override_c = Some(air);
            let sample = climate.sample(100.0, 0.0, 0.0, false, config);
            assert_eq!(sample.air, air);
            assert_eq!(sample.ground, -5.0);
            assert_near(sample.snow_fraction, expected_snow);
        }
        config.override_c = Some(1.0);
        config.rain_threshold = 2.0;
        assert_near(
            climate.sample(100.0, 0.0, 0.0, false, config).snow_fraction,
            0.5,
        );
    }

    #[test]
    fn ground_respects_pause_reset_and_response_time() {
        let mut climate = ClimateTemperature::default();
        let mut config = config();
        config.override_c = Some(-5.0);
        assert_eq!(climate.sample(0.0, 0.0, 0.0, false, config).ground, -5.0);

        config.override_c = Some(5.0);
        let dt = config.ground_tau;
        let response = climate.sample(0.0, 0.0, dt, false, config).ground;
        assert_near(response, 5.0 - 10.0 / std::f32::consts::E);
        assert_eq!(
            climate.sample(0.0, 0.0, 0.0, false, config).ground,
            response
        );
        assert_eq!(climate.sample(0.0, 0.0, 0.0, true, config).ground, 5.0);

        config.override_c = Some(-5.0);
        config.ground_tau = 0.0;
        assert_eq!(climate.sample(0.0, 0.0, 0.0, false, config).ground, 5.0);
        assert_eq!(climate.sample(0.0, 0.0, 1.0, false, config).ground, -5.0);
    }

    #[test]
    fn calendar_is_periodic_at_new_year_and_midnight() {
        let mut climate = ClimateTemperature::default();
        let config = config();
        let start = climate.sample(0.0, 0.0, 0.0, true, config);
        // Compare consecutive clock ticks, not hours 3.6 seconds apart.
        let end = climate.sample(365.0_f32.next_down(), 24.0_f32.next_down(), 0.0, true, config);
        assert_near(start.air, end.air);
        for (start, end) in start.season.into_iter().zip(end.season) {
            assert_near(start, end);
        }
        let midnight = climate.sample(123.0, 0.0, 0.0, true, config);
        let before = climate.sample(123.0_f32.next_down(), 24.0_f32.next_down(), 0.0, true, config);
        assert_near(midnight.air, before.air);
    }

    #[test]
    fn season_weights_follow_the_year() {
        let mut climate = ClimateTemperature::default();
        for day in 0..365 {
            let season = climate.sample(day as f32, 12.0, 0.0, true, config()).season;
            assert_near(season.iter().sum(), 1.0);
            assert!(season.iter().all(|weight| (0.0..=1.0).contains(weight)));
        }
        for (index, day) in [15.0, 106.0, 197.0, 289.0].into_iter().enumerate() {
            let season = climate.sample(day, 12.0, 0.0, true, config()).season;
            assert!(season[index] > 0.99);
        }
    }

    #[test]
    fn seed_and_overcast_control_surface_profile() {
        let mut climate = ClimateTemperature::default();
        let mut config = config();
        let day = 180.25;
        let morning = climate.sample(day, 6.0, 0.0, true, config).air;
        assert_eq!(climate.sample(day, 6.0, 0.0, true, config).air, morning);
        assert_near(
            climate.sample(day, 15.0, 0.0, true, config).air - morning,
            10.0,
        );
        config.overcast = 1.0;
        let cloudy_morning = climate.sample(day, 6.0, 0.0, true, config).air;
        assert_near(
            climate.sample(day, 15.0, 0.0, true, config).air - cloudy_morning,
            4.0,
        );
        config.seed += 1;
        assert_ne!(
            climate.sample(day, 6.0, 0.0, true, config).air,
            cloudy_morning
        );
    }

    #[test]
    fn underground_has_a_separate_profile_and_no_snow() {
        let mut climate = ClimateTemperature::default();
        let mut config = config();
        config.underground = true;
        let air = climate.sample(180.0, 6.0, 0.0, true, config).air;
        assert!((8.0..=12.0).contains(&air));
        assert_eq!(climate.sample(180.0, 15.0, 0.0, true, config).air, air);
        config.override_c = Some(-5.0);
        let sample = climate.sample(180.0, 15.0, config.ground_tau, false, config);
        assert_eq!(sample.air, -5.0);
        assert_eq!(sample.snow_fraction, 0.0);
        assert_near(sample.ground, -5.0 + (air + 5.0) * (-0.25_f32).exp());
    }
}
