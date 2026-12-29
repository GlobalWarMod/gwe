//! Stage 5A. Derive the campaign timeline directly from the saved tick
//! and frequency, so restoring a world cannot lose fractional milliseconds.
//! Neither host elapsed time nor visual weather phase participates here.

use crate::sim::WorldSim;

/// Time since calendar origin at the last completed simulation tick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CampaignTime {
    /// Complete 24-hour days elapsed.
    pub day: u64,
    /// Milliseconds since the start of this day.
    pub day_ms: u32,
    /// Fractional millisecond numerator, denominator is the simulation Hz.
    pub remainder: u32,
}

impl CampaignTime {
    /// Converts the timestamp saved by existing fixed-rate worlds.
    pub fn from_ticks(ticks: u64, hz: u32) -> Option<Self> {
        Self::at(ticks, hz, 0, 1)
    }

    fn at(ticks: u64, hz: u32, epoch_ms: u64, scale: u32) -> Option<Self> {
        if hz == 0 || !(1..=60).contains(&scale) {
            return None;
        }
        let scaled =
            u128::from(ticks) * 1000 * u128::from(scale) + u128::from(epoch_ms) * u128::from(hz);
        let ms = scaled / u128::from(hz);
        Some(Self {
            day: (ms / 86_400_000) as u64,
            day_ms: (ms % 86_400_000) as u32,
            remainder: (scaled % u128::from(hz)) as u32,
        })
    }
}

impl WorldSim {
    /// Set the calendar origin and integer campaign seconds per physical second.
    /// Only available before the first tick. Runtime changes would reprice elapsed ticks.
    pub fn configure_campaign_clock(
        &mut self,
        epoch_ms: u64,
        scale: u32,
    ) -> Result<(), &'static str> {
        if self.tick != 0 || !(1..=60).contains(&scale) {
            return Err("configure campaign scale 1..=60 before the first tick");
        }
        self.campaign_epoch_ms = epoch_ms;
        self.campaign_scale = scale;
        Ok(())
    }

    /// Keep local tick deadlines intact on travel. Save epochs are whole
    /// milliseconds, so round the elapsed offline interval up by less than 1 ms.
    pub fn align_travel_clock(&mut self, source: &Self) -> Result<(), &'static str> {
        if self.hz == 0 || self.hz != source.hz || self.campaign_scale != source.campaign_scale {
            return Err("incompatible campaign clock");
        }
        self.campaign_epoch_ms = travel_origin(
            source.campaign_epoch_ms,
            source.tick,
            self.tick,
            self.hz,
            self.campaign_scale,
        )?;
        Ok(())
    }

    /// Interprets a saved simulation timestamp including the initial calendar offset.
    pub fn campaign_time(&self) -> Option<CampaignTime> {
        CampaignTime::at(
            self.tick,
            self.hz,
            self.campaign_epoch_ms,
            self.campaign_scale,
        )
    }
}

fn travel_origin(
    epoch: u64,
    source: u64,
    target: u64,
    hz: u32,
    scale: u32,
) -> Result<u64, &'static str> {
    let hz = u128::from(hz);
    let unit = 1000 * u128::from(scale);
    let now = u128::from(epoch) * hz + u128::from(source) * unit;
    let delta = now
        .checked_sub(u128::from(target) * unit)
        .ok_or("destination timeline is newer")?;
    u64::try_from(delta.div_ceil(hz)).map_err(|_| "campaign clock overflow")
}

#[test]
fn travel_origin_preserves_time_when_resuming_a_frozen_level() {
    assert_eq!(travel_origin(0, 60, 30, 60, 5), Ok(2500));
    assert_eq!(travel_origin(1000, 1, 0, 60, 1), Ok(1017));
    assert!(travel_origin(0, 1, 2, 60, 1).is_err());
    assert!(travel_origin(u64::MAX, 1, 0, 60, 1).is_err());
}

/// Called at the end of the zero-based tick. The first call binds online
/// members immediately, without spending the next interval in advance.
pub(crate) fn offline_step_seconds(tick: u64, rate: u64, hz: u32) -> Option<f32> {
    if rate == 0 || hz == 0 || tick % rate != 0 {
        return None;
    }
    let elapsed = if tick == 0 { 1 } else { rate };
    Some((elapsed as f64 / f64::from(hz)) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn campaign_clock_day_boundary_and_fraction_survive_restore() {
        for hz in [30u32, 60, 120, 144] {
            let ticks = 86_400 * u64::from(hz);
            let before = CampaignTime::from_ticks(ticks - 1, hz).unwrap();
            assert_eq!(before.day, 0);
            assert_eq!(
                u64::from(before.day_ms) * u64::from(hz) + u64::from(before.remainder),
                (ticks - 1) * 1000
            );
            assert_eq!(
                CampaignTime::from_ticks(ticks, hz),
                Some(CampaignTime {
                    day: 1,
                    day_ms: 0,
                    remainder: 0
                })
            );
        }
        assert!(CampaignTime::from_ticks(u64::MAX, 1).is_some());
        assert_eq!(CampaignTime::from_ticks(1, 0), None);
    }

    #[test]
    fn scaled_clock_crosses_midnight_at_all_physical_rates() {
        for hz in [30u32, 60, 144] {
            let at = CampaignTime::at(hz.into(), hz, 86_399_000, 6).unwrap();
            assert_eq!((at.day, at.day_ms, at.remainder), (1, 5000, 0));
        }
        assert!(CampaignTime::at(u64::MAX, 1, u64::MAX, 60).is_some());
        assert!(CampaignTime::at(1, 1, 0, 0).is_none());
    }

    #[test]
    fn campaign_clock_multi_day_publications_do_not_drift() {
        for hz in [30u32, 59, 144] {
            for scale in [1u32, 7, 60] {
                let epoch = 86_399_999;
                let end = 7 * 86_400 * u64::from(hz);
                let mut elapsed = 0u64;
                let mut previous = epoch;
                for tick in (0..end).step_by(10937).chain([end]) {
                    let stamp = CampaignTime::at(tick, hz, epoch, scale).unwrap();
                    let ms = stamp.day * 86_400_000 + u64::from(stamp.day_ms);
                    assert!(ms >= previous);
                    elapsed += ms - previous;
                    previous = ms;
                    assert_eq!(
                        elapsed * u64::from(hz) + u64::from(stamp.remainder),
                        tick * 1000 * u64::from(scale)
                    );
                }
                assert_eq!(elapsed, 7 * 86_400_000 * u64::from(scale));
            }
        }
    }

    #[test]
    fn campaign_clock_alife_never_borrows_a_future_interval() {
        for rate in [1u64, 15, 60, 127] {
            let mut spent = 0.0;
            for tick in 0..500 {
                if let Some(seconds) = offline_step_seconds(tick, rate, 60) {
                    spent += f64::from(seconds);
                    assert!((spent - (tick + 1) as f64 / 60.).abs() < 1e-5);
                }
            }
        }
        assert_eq!(offline_step_seconds(0, 0, 60), None);
    }
}
