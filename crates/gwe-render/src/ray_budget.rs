use crate::gpu_marks::HarvestOutcome;

pub(super) struct Controller {
    fps: u32,
    light_limit: f64,
    average_ms: Option<f64>,
    slow: u8,
    fast: u8,
}

impl Controller {
    pub(super) fn new(target: u32) -> Self {
        let fps = if (60..=1000).contains(&target) {
            target
        } else {
            60
        };
        Self {
            fps,
            light_limit: 0.0,
            average_ms: None,
            slow: 0,
            fast: 0,
        }
    }

    /// Identical per-frame settings must preserve the hysteresis counters.
    pub(super) fn set_target(&mut self, target: u32) {
        let next = Self::new(target);
        if self.fps != next.fps {
            *self = Self {
                light_limit: self.light_limit,
                ..next
            };
        }
    }

    pub(super) fn set_light_limit(&mut self, ms: f32) {
        if self.light_limit != f64::from(ms) {
            *self = Self {
                light_limit: f64::from(ms),
                ..Self::new(self.fps)
            };
        }
    }

    #[cfg(test)]
    fn observe(&mut self, frame: &HarvestOutcome, budget: &mut f32) {
        self.observe_lighting(frame, budget, None);
    }

    /// Keep sampling in raster mode so spare GPU time can restore ray queries.
    pub(super) fn observe_lighting(
        &mut self,
        frame: &HarvestOutcome,
        budget: &mut f32,
        lighting: Option<f64>,
    ) {
        let target = 1000.0 / f64::from(self.fps);
        let mut ms = frame.measured_ms;
        if frame.frame_index.is_none() || frame.missing_slots != 0 || !ms.is_finite() || ms <= 0.0 {
            return;
        }
        // Normalize the pass limit to the frame target so both limits share
        // the same smoothed hysteresis, including recovery in raster mode.
        if self.light_limit > 0.0 {
            if let Some(light) = lighting.filter(|x| x.is_finite() && *x > 0.0) {
                ms = ms.max(light * target / self.light_limit);
            }
        }
        let avg = self.average_ms.get_or_insert(ms);
        *avg += (ms - *avg) / 8.0;
        // At 60 fps, cut back above 18 ms and recover below 14 ms.
        self.slow = if *avg > target * 1.08 {
            self.slow + 1
        } else {
            0
        };
        self.fast = if *avg < target * 0.84 {
            self.fast + 1
        } else {
            0
        };
        let old = *budget;
        if self.slow >= 8 {
            self.slow = 0;
            *budget = (old - 0.25).max(0.0);
        } else if self.fast >= 60 {
            self.fast = 0;
            *budget = (old + 0.25).min(1.0);
        }
        if old != *budget {
            eprintln!(
                "RT budget {old:.2} -> {budget:.2}, normalized load {:.2}, target {} fps, lighting limit {:.2} ms",
                *avg / target, self.fps, self.light_limit
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ms: f64) -> HarvestOutcome {
        HarvestOutcome {
            frame_index: Some(1),
            measured_ms: ms,
            missing_slots: 0,
            late: false,
        }
    }

    #[test]
    fn lighting_limit_operates_independently_of_frame_target() {
        let mut c = Controller::new(60);
        let mut budget = 1.0;
        c.set_light_limit(1.0);
        c.set_target(120);
        for _ in 0..8 {
            c.observe_lighting(&sample(4.0), &mut budget, Some(1.5));
        }
        assert_eq!(budget, 0.75);
        c.set_light_limit(0.0);
        for _ in 0..60 {
            c.observe_lighting(&sample(4.0), &mut budget, Some(1.5));
        }
        assert_eq!(budget, 1.0);
    }

    #[test]
    fn overload_disables_rays_and_sustained_headroom_recovers() {
        let mut controller = Controller::new(60);
        let mut budget = 1.0;
        for i in 1..=40 {
            controller.observe(&sample(25.0), &mut budget);
            assert_eq!(budget, (1.0 - (i / 8) as f32 * 0.25).max(0.0));
        }
        for _ in 0..59 {
            controller.observe(&sample(8.0), &mut budget);
        }
        assert_eq!(budget, 0.0);
        for _ in 0..240 {
            controller.observe(&sample(8.0), &mut budget);
        }
        assert_eq!(budget, 1.0);
    }

    #[test]
    fn partial_frames_spikes_and_dead_band_do_not_change_quality() {
        let mut controller = Controller::new(0);
        let mut budget = 0.5;
        controller.observe(&sample(16.0), &mut budget);
        controller.observe(&sample(36.0), &mut budget);
        for _ in 0..128 {
            controller.observe(&sample(16.0), &mut budget);
            controller.observe(&sample(f64::NAN), &mut budget);
            controller.observe(
                &HarvestOutcome {
                    missing_slots: 1,
                    ..sample(1.0)
                },
                &mut budget,
            );
        }
        assert_eq!(budget, 0.5);
        assert!(controller.average_ms.unwrap() > 15.99);
    }

    #[test]
    fn retarget_only_resets_counters_on_change() {
        let mut controller = Controller::new(60);
        let mut budget = 1.0;
        for _ in 0..7 {
            controller.observe(&sample(20.0), &mut budget);
        }
        controller.set_target(120);
        for _ in 0..7 {
            controller.set_target(120);
            controller.observe(&sample(10.0), &mut budget);
        }
        assert_eq!(budget, 1.0);
        controller.observe(&sample(10.0), &mut budget);
        assert_eq!(budget, 0.75);
    }

    #[test]
    fn thresholds_scale_with_requested_fps() {
        let mut controller = Controller::new(120);
        let mut budget = 1.0;
        for _ in 0..8 {
            controller.observe(&sample(10.0), &mut budget);
        }
        assert_eq!(budget, 0.75);
        assert_eq!(Controller::new(1000).fps, 1000);
        assert_eq!(Controller::new(1001).fps, 60);
    }
}
