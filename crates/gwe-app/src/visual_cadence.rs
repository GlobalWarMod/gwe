//! Deterministic headless rendering clock. Does not pace the CPU, change
//! physics ticks, or depend on the requested length of a capture.
use super::CameraSweep;

#[derive(Clone, Debug)]
pub(super) struct Cadence {
    ends: Vec<f64>,
}

impl Cadence {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut ends = Vec::new();
        let mut seconds = 0.;
        for part in text.split(',') {
            let hz: f64 = part.trim().parse().map_err(|_| "bad --visual-fps rate")?;
            if !(1.0..=1000.).contains(&hz) || ends.len() == 64 {
                return Err("--visual-fps expects 1..64 rates of 1..1000 Hz".into());
            }
            seconds += hz.recip();
            ends.push(seconds);
        }
        Ok(Self { ends })
    }

    pub(super) fn elapsed(&self, frame: u64) -> f64 {
        let intervals = frame.saturating_sub(1);
        let count = self.ends.len() as u64;
        let remainder = (intervals % count) as usize;
        (intervals / count) as f64 * self.ends[count as usize - 1]
            + if remainder == 0 { 0. } else { self.ends[remainder - 1] }
    }

    pub(super) fn pose(&self, sweep: CameraSweep, start: [f32; 5], frame: u64) -> [f32; 5] {
        if frame <= sweep.first || frame >= sweep.last {
            return sweep.sample(start, frame);
        }
        let a = self.elapsed(sweep.first);
        let b = self.elapsed(sweep.last);
        let t = ((self.elapsed(frame) - a) / (b - a)) as f32;
        std::array::from_fn(|i| start[i] * (1. - t) + sweep.end[i] * t)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct WindSweep([f32; 5]);

impl WindSweep {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut values = [0.; 5];
        let mut fields = text.split(',');
        for value in &mut values {
            *value = fields.next().and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite()).ok_or("bad --wind-sweep field")?;
        }
        let [v0, a0, v1, a1, seconds] = values;
        if fields.next().is_some() || !(0.0..=100.).contains(&v0)
            || !(0.0..=100.).contains(&v1) || seconds <= 0. || !(a1 - a0).is_finite()
        {
            return Err("--wind-sweep expects two speeds in 0..100 m/s, headings and a positive duration".into());
        }
        Ok(Self(values))
    }

    pub(super) fn sample(self, time: f64) -> (f32, f32) {
        let [v0, a0, v1, a1, seconds] = self.0;
        let t = (time as f32 / seconds).clamp(0., 1.);
        let turn = (a1 - a0 + 180.).rem_euclid(360.) - 180.;
        (v0 + (v1 - v0) * t, (a0 + turn * t).rem_euclid(360.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_cadence_moves_in_seconds_and_repeats() {
        let c = Cadence::parse("120,30").unwrap();
        let sweep = CameraSweep::parse("1,3,10,0,0,50,0").unwrap();
        assert_eq!(c.elapsed(1), 0.);
        assert!((c.elapsed(49) - 1.).abs() < 1e-10);
        assert_eq!(c.pose(sweep, [0.; 5], 2), [2., 0., 0., 10., 0.]);
        assert_eq!(c.pose(sweep, [0.; 5], 4), sweep.end);
        for bad in ["", "0", "nan", "inf", "30,", "1001", "-1"] {
            assert!(Cadence::parse(bad).is_err());
        }
        assert!(Cadence::parse(&["30"; 65].join(",")).is_err());
    }

    #[test]
    fn wind_sweep_wraps_and_stops() {
        let wind = WindSweep::parse("8,359,20,1,2").unwrap();
        assert_eq!(wind.sample(1.), (14., 0.));
        assert_eq!(wind.sample(9.), (20., 1.));
        for bad in ["", "1,0,1,0,0", "1,0,1,0,2,3", "-2,1,3,4,5", "1,2,5,nan,3"] {
            assert!(WindSweep::parse(bad).is_err());
        }
    }
}
