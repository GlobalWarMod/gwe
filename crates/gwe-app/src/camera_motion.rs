use glam::{Quat, Vec3};
use gwe_sound::PlayerState;

#[derive(Default)]
pub(crate) struct Motion {
    last: Option<(PlayerState, f64, u64)>,
    drop_m: f32,
    roll: f32,
    impact: f32,
}

impl Motion {
    fn advance(&mut self, p: PlayerState, cycles: f64, epoch: u64, dt: f32) {
        let Some((prev, phase, old_epoch)) = self.last else {
            self.last = Some((p, cycles, epoch));
            return;
        };
        if epoch != old_epoch
            || cycles < phase
            || Vec3::from(prev.position).distance(Vec3::from(p.position)) > 1.5
        {
            *self = Self {
                last: Some((p, cycles, epoch)),
                ..Self::default()
            };
            return;
        }
        if dt <= 0. {
            return;
        }
        self.last = Some((p, cycles, epoch));
        self.impact *= (-dt / 0.12).exp();
        if p.grounded && !prev.grounded {
            self.impact = ((-prev.velocity[1] - 1.) / 7.).clamp(0., 1.) * 0.045;
        }
        let stride = cycles.fract() as f32 * std::f32::consts::TAU;
        let weight = if p.grounded && cycles > phase {
            (p.horizontal_speed() / 4.).min(1.)
        } else {
            0.
        };
        let (s, c) = p.yaw.sin_cos();
        let lateral = (p.velocity[0] * c - p.velocity[2] * s) / 4.;
        let bank = weight * (0.18 * stride.sin() - 0.62 * lateral.clamp(-1., 1.));
        self.roll += (bank - self.roll) * (1. - (-dt / 0.11).exp());
        let target = weight * 0.007 * (1. + (2. * stride).cos()) + self.impact;
        self.drop_m += (target - self.drop_m) * (1. - (-dt / 0.04).exp());
    }

    pub fn apply(
        &mut self,
        views: &mut [gwe_render::RenderView],
        sample: Option<(PlayerState, f64)>,
        epoch: u64,
        dt: f32,
        ads: bool,
    ) {
        let Some((p, cycles)) = sample else {
            *self = Self::default();
            return;
        };
        self.advance(p, cycles, epoch, dt);
        if ads {
            return;
        }
        // Stay on the capsule axis, below the eye. No lateral wall clearance needed.
        let down = Vec3::Y
            * self
                .drop_m
                .clamp(0., 0.05)
                .min((p.eye_height - 0.1).max(0.));
        for v in views {
            let cam = &mut v.camera;
            let axis = (cam.target - cam.position).normalize_or_zero();
            if axis == Vec3::ZERO {
                continue;
            }
            cam.position -= down;
            cam.target -= down;
            cam.up = Quat::from_axis_angle(axis, self.roll.clamp(-0.8, 0.8).to_radians()) * cam.up;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ads_keeps_the_base_view_and_hip_motion_preserves_forward() {
        let mut views = gwe_render::default_views((1280, 720));
        let base = views[0].camera.clone();
        let p = PlayerState {
            position: [0.; 3],
            velocity: [0.; 3],
            grounded: true,
            yaw: 0.,
            pitch: 0.,
            eye_height: 1.6,
        };
        let mut m = Motion {
            drop_m: 0.08,
            roll: 2.,
            ..Default::default()
        };
        m.apply(&mut views, Some((p, 0.)), 1, 0., true);
        assert_eq!(views[0].camera.position, base.position);
        assert_eq!(views[0].camera.up, base.up);
        m.apply(&mut views, Some((p, 0.)), 1, 0., false);
        let cam = &views[0].camera;
        assert!((base.position.y - cam.position.y - 0.05).abs() < 0.00001);
        assert!((base.target - base.position).distance(cam.target - cam.position) < 0.00001);
        assert_ne!(cam.up, base.up);
    }

    #[test]
    fn bounded_strafe_landing_pause_and_reset() {
        for hz in [30, 60, 144, 240] {
            let mut m = Motion::default();
            let dt = 1. / hz as f32;
            let mut p = PlayerState {
                position: [0.; 3],
                velocity: [6., 0., 0.],
                grounded: true,
                yaw: 0.,
                pitch: 0.,
                eye_height: 1.6,
            };
            for i in 0..=hz {
                m.advance(p, i as f64 / hz as f64, 1, dt);
                assert!(m.roll.abs() <= 0.8);
            }
            assert!(m.roll < -0.4 && m.drop_m > 0.);
            p.grounded = false;
            p.velocity = [0., -9., 0.];
            m.advance(p, 1., 1, dt);
            p.grounded = true;
            p.velocity = [0.; 3];
            m.advance(p, 1., 1, dt);
            let impact = m.impact;
            assert!(impact > 0.);
            m.advance(p, 1., 1, 0.);
            assert_eq!(impact, m.impact);
            m.advance(p, 1., 1, dt);
            assert!(m.impact < impact);
            m.advance(p, 1., 2, dt);
            assert_eq!((m.roll, m.drop_m, m.impact), (0., 0., 0.));
        }
    }
}
