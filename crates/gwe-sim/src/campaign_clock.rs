//! Stage 5A. Derive the initial 1:1 timeline directly from the saved tick
//! and frequency, so restoring a world cannot lose fractional milliseconds.
//! Neither host elapsed time nor visual weather phase participates here.

use crate::sim::WorldSim;

/// Time since campaign start at the last completed simulation tick.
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
        if hz == 0 {
            return None;
        }
        let scaled = u128::from(ticks) * 1000;
        let ms = scaled / u128::from(hz);
        Some(Self {
            day: (ms / 86_400_000) as u64,
            day_ms: (ms % 86_400_000) as u32,
            remainder: (scaled % u128::from(hz)) as u32,
        })
    }
}

impl WorldSim {
    /// Interprets a saved simulation timestamp without changing its wire format.
    pub fn campaign_time(&self) -> Option<CampaignTime> {
        CampaignTime::from_ticks(self.tick, self.hz)
    }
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
