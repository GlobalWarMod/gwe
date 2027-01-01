use crate::gpu_marks::HarvestOutcome;

const RECOVERY: u16 = 60;

// Cap only existing effects. Keep the requested settings as the ceiling and
// restore them as the controller recovers; changing tiers needs no pipeline build.
pub(super) fn effect_quality(
    profile: u32,
    budget: f32,
    [diffuse, reflection]: [u32; 2],
    bounces: u32,
    dynamic: bool,
) -> ([u32; 2], u32, bool) {
    if profile == 0 || budget >= 1.0 {
        return ([diffuse, reflection], bounces, dynamic);
    }
    let diffuse_limit = if profile == 3 && budget >= 0.75 { 2 } else { 1 };
    let reflection_limit = match profile {
        2 if budget >= 0.75 => 2,
        _ if budget >= 0.5 => 1,
        2 => 1,
        _ => 0,
    };
    (
        [diffuse.min(diffuse_limit), reflection.min(reflection_limit)],
        bounces.min(diffuse_limit),
        dynamic && (budget >= 0.75 || profile == 3 && budget >= 0.5),
    )
}

#[derive(Default)]
struct Guard {
    // GPU marks arrive several frames after submission. A new tier must
    // never react to the old tier's measurements.
    first_frame: u64,
    heavy: u8,
    trial_left: u16,
    failures: u8,
}

impl Guard {
    fn changed(&mut self, increased: bool, first_frame: u64) {
        if increased {
            self.trial_left = RECOVERY;
        } else {
            self.failures = if self.trial_left > 0 {
                (self.failures + 1).min(3)
            } else {
                0
            };
            self.trial_left = 0;
        }
        self.first_frame = first_frame;
        self.heavy = 0;
    }
}

pub(super) struct Controller {
    fps: u32,
    light_limit: f64,
    average_ms: Option<f64>,
    slow: u8,
    fast: u16,
    guard: Option<Guard>,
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
            guard: None,
        }
    }

    /// Identical per-frame settings must preserve the hysteresis counters.
    pub(super) fn set_target(&mut self, target: u32, first_frame: u64) {
        let fps = Self::new(target).fps;
        if self.fps != fps {
            self.fps = fps;
            self.reset(self.guard.is_some(), first_frame);
        }
    }

    fn reset_samples(&mut self) {
        self.average_ms = None;
        self.slow = 0;
        self.fast = 0;
    }

    fn reset(&mut self, guarded: bool, first_frame: u64) {
        self.guard = guarded.then_some(Guard {
            first_frame,
            ..Guard::default()
        });
        self.reset_samples();
    }

    pub(super) fn reset_guard(&mut self, first_frame: u64) {
        if self.guard.is_some() {
            self.reset(true, first_frame);
        }
    }

    /// Called only when RayOptions actually change. Preserve legacy timing
    /// on unrelated changes when the guard is off.
    pub(super) fn options_changed(&mut self, ms: f32, guarded: bool, first_frame: u64) {
        if self.light_limit != f64::from(ms) || self.guard.is_some() || guarded {
            self.light_limit = f64::from(ms);
            self.reset(guarded, first_frame);
        }
    }

    #[cfg(test)]
    fn observe(&mut self, frame: &HarvestOutcome, budget: &mut f32) {
        self.observe_lighting(frame, budget, None, 2);
    }

    /// Keep sampling in raster mode so spare GPU time can restore ray queries.
    pub(super) fn observe_lighting(
        &mut self,
        frame: &HarvestOutcome,
        budget: &mut f32,
        lighting: Option<f64>,
        next_frame: u64,
    ) {
        let target = 1000.0 / f64::from(self.fps);
        let mut ms = frame.measured_ms;
        let Some(origin) = frame.frame_index else {
            return;
        };
        if frame.missing_slots != 0 || !ms.is_finite() || ms <= 0.0 {
            return;
        }
        // Normalize the pass limit to the frame target so both limits share
        // the same smoothed hysteresis, including recovery in raster mode.
        if self.light_limit > 0.0 {
            if let Some(light) = lighting.filter(|x| x.is_finite() && *x > 0.0) {
                ms = ms.max(light * target / self.light_limit);
            } else if self.guard.is_some() {
                return;
            }
        }
        let mut emergency = false;
        let mut recovery = RECOVERY;
        if let Some(guard) = &mut self.guard {
            if origin < guard.first_frame {
                return;
            }
            guard.heavy = if ms > target * 1.35 {
                (guard.heavy + 1).min(4)
            } else {
                0
            };
            emergency = guard.heavy == 4;
            recovery = RECOVERY << guard.failures;
            // Count raw overload above, but keep a one-off stall from
            // poisoning the average at startup or after a tier transition.
            self.average_ms.get_or_insert(target);
            ms = ms.min(target * 1.5);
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
            (self.fast + 1).min(recovery)
        } else {
            0
        };
        let old = *budget;
        if emergency || self.slow >= 8 {
            self.slow = 0;
            *budget = (old - 0.25).max(0.0);
        } else if self.fast >= recovery && (self.guard.is_none() || ms <= target * 1.08) {
            self.fast = 0;
            *budget = (old + 0.25).min(1.0);
        }
        if old != *budget {
            eprintln!(
                "RT budget {old:.2} -> {budget:.2}, normalized load {:.2}, target {} fps, lighting limit {:.2} ms",
                *avg / target, self.fps, self.light_limit
            );
            if let Some(guard) = &mut self.guard {
                guard.changed(*budget > old, next_frame);
                self.reset_samples();
            }
        } else if let Some(guard) = &mut self.guard {
            if guard.trial_left > 0 {
                guard.trial_left -= 1;
                if guard.trial_left == 0 {
                    guard.failures = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_profiles_cap_only_requested_quality() {
        assert_eq!(effect_quality(0, 0.25, [2, 2], 2, true), ([2, 2], 2, true));
        assert_eq!(effect_quality(1, 0.75, [2, 2], 2, true), ([1, 1], 1, true));
        assert_eq!(effect_quality(2, 0.75, [2, 2], 2, true), ([1, 2], 1, true));
        assert_eq!(effect_quality(3, 0.75, [2, 2], 2, true), ([2, 1], 2, true));
        assert_eq!(effect_quality(3, 0.5, [2, 2], 2, true), ([1, 1], 1, true));
        assert_eq!(effect_quality(1, 0.25, [0, 0], 0, false), ([0, 0], 0, false));
        assert_eq!(effect_quality(1, 1.0, [2, 2], 2, true), ([2, 2], 2, true));
    }

    fn sample(ms: f64) -> HarvestOutcome {
        HarvestOutcome {
            frame_index: Some(1),
            measured_ms: ms,
            missing_slots: 0,
            late: false,
        }
    }

    fn feed(c: &mut Controller, budget: &mut f32, index: u64, light: f64) {
        let frame = HarvestOutcome {
            frame_index: Some(index),
            ..sample(4.0)
        };
        c.observe_lighting(&frame, budget, Some(light), index + 1);
    }

    #[test]
    fn guard_reacts_only_to_sustained_overload_and_current_tier_samples() {
        let mut c = Controller::new(60);
        let mut budget = 1.0;
        c.options_changed(1.0, true, 0);
        feed(&mut c, &mut budget, 0, 100.0);
        for i in 1..20 {
            feed(&mut c, &mut budget, i, 1.0);
        }
        for i in 20..23 {
            feed(&mut c, &mut budget, i, 1.4);
        }
        assert_eq!(budget, 1.0);
        c.observe_lighting(&sample(4.0), &mut budget, None, 25);
        let delayed = HarvestOutcome {
            frame_index: Some(23),
            ..sample(4.0)
        };
        c.observe_lighting(&delayed, &mut budget, Some(1.4), 28);
        assert_eq!(budget, 0.75);
        for i in 24..31 {
            feed(&mut c, &mut budget, i, 1.4);
        }
        assert_eq!(budget, 0.75);
        feed(&mut c, &mut budget, 31, 1.4);
        assert_eq!(budget, 0.5);
    }

    #[test]
    fn failed_recoveries_back_off_but_sustained_headroom_restores_full_quality() {
        let mut c = Controller::new(60);
        c.options_changed(1.0, true, 0);
        let mut budget = 0.0;
        let mut index = 0;
        for required in [60, 120, 240, 480, 480] {
            for _ in 0..required - 1 {
                c.set_target(60, index);
                feed(&mut c, &mut budget, index, 0.5);
                index += 1;
            }
            assert_eq!(budget, 0.0);
            // The smoothed load crosses the recovery threshold on sample 3.
            for _ in 0..3 {
                feed(&mut c, &mut budget, index, 0.5);
                index += 1;
            }
            assert_eq!(budget, 0.25);
            for _ in 0..4 {
                feed(&mut c, &mut budget, index, 1.6);
                index += 1;
            }
            assert_eq!(budget, 0.0);
        }
        for i in index..index + 700 {
            feed(&mut c, &mut budget, i, 0.5);
        }
        assert_eq!(budget, 1.0);
        assert_eq!(c.guard.unwrap().failures, 0);
    }

    #[test]
    fn guard_reduces_oscillation_between_adjacent_tiers() {
        let changes = |guarded| {
            let mut c = Controller::new(60);
            c.options_changed(1.0, guarded, 0);
            let mut budget = 0.5;
            let mut count = 0;
            for index in 0..600 {
                let old = budget;
                let light = if old > 0.5 { 1.18 } else { 0.7 };
                feed(&mut c, &mut budget, index, light);
                if budget != old {
                    count += 1;
                }
            }
            count
        };
        let legacy = changes(false);
        let guarded = changes(true);
        assert!(
            guarded > 0 && guarded * 2 <= legacy,
            "{guarded} vs {legacy}"
        );
    }

    #[test]
    fn guard_ignores_missing_marks_and_resets_on_reconfiguration() {
        let mut c = Controller::new(60);
        c.options_changed(1.0, true, 0);
        let mut budget = 0.5;
        for i in 0..100 {
            for light in [None, Some(0.0), Some(f64::NAN)] {
                c.observe_lighting(&sample(1.0), &mut budget, light, i);
            }
            for frame in [
                HarvestOutcome {
                    frame_index: None,
                    ..sample(30.)
                },
                HarvestOutcome {
                    missing_slots: 1,
                    ..sample(30.)
                },
                sample(f64::NAN),
            ] {
                c.observe_lighting(&frame, &mut budget, Some(2.0), i);
            }
        }
        assert_eq!(budget, 0.5);
        assert!(c.average_ms.is_none());
        for i in 100..103 {
            feed(&mut c, &mut budget, i, 2.0);
        }
        c.set_target(90, 103);
        for i in 103..106 {
            feed(&mut c, &mut budget, i, 2.0);
        }
        c.options_changed(1.2, true, 106);
        for i in 106..109 {
            feed(&mut c, &mut budget, i, 2.0);
        }
        assert_eq!(budget, 0.5);
        c.options_changed(1.2, false, 109);
        for i in 109..116 {
            feed(&mut c, &mut budget, i, 2.0);
        }
        assert_eq!(budget, 0.5);
        feed(&mut c, &mut budget, 116, 2.0);
        assert_eq!(budget, 0.25);
    }

    #[test]
    fn lighting_limit_operates_independently_of_frame_target() {
        let mut c = Controller::new(60);
        let mut budget = 1.0;
        c.options_changed(1.0, false, 0);
        c.set_target(120, 0);
        for _ in 0..8 {
            c.observe_lighting(&sample(4.0), &mut budget, Some(1.5), 2);
        }
        assert_eq!(budget, 0.75);
        c.options_changed(0.0, false, 0);
        for _ in 0..60 {
            c.observe_lighting(&sample(4.0), &mut budget, Some(1.5), 2);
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
        controller.set_target(120, 0);
        for _ in 0..7 {
            controller.set_target(120, 0);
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
