use glam::{Quat, Vec3};
use gwe_net_session::player;
use gwe_sound::PlayerState;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MotionSample {
    run: f32,
    sprint: f32,
    preparation: f32,
    blocked: bool,
}

pub(crate) fn motion_sample(p: &player::PlayerSystem) -> MotionSample {
    let cfg = &p.controller.cfg;
    MotionSample {
        run: cfg.run_speed,
        sprint: cfg.sprint_speed,
        preparation: p.controller.jump_preparation(),
        blocked: false,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Strength {
    pub bob: f32,
    pub roll: f32,
    pub landing: f32,
}

// Enclose every interpolated eye position and all allowed camera offsets.
// One static-world query per motion sample, independent of view count.
fn obstructed(world: &dyn gwe_physics::PhysicsWorld, start: Vec3, end: Vec3) -> bool {
    let center = start.lerp(end, 0.5);
    let half_step = start.distance(end) * 0.5;
    !center.is_finite()
        || half_step > 0.75
        || world.capsule_blocked(
            gwe_physics::Vec3::new(center.x, center.y, center.z),
            0.001,
            half_step + 0.09, // 50 mm dip + 18 mm surge + 8 mm strafe + skin
        )
}

impl MotionSample {
    pub(crate) fn checked(
        mut self,
        p: &player::PlayerSystem,
        world: &dyn gwe_physics::PhysicsWorld,
    ) -> Self {
        let offset = p.view_offset();
        self.blocked = obstructed(
            world,
            p.controller.interpolated_eye(0.) + offset,
            p.controller.eye() + offset,
        );
        self
    }
}

impl Strength {
    pub const FULL: Self = Self {
        bob: 1.,
        roll: 1.,
        landing: 1.,
    };
    pub const MINIMAL: Self = Self {
        bob: 0.25,
        roll: 0.,
        landing: 0.25,
    };
}

#[derive(Default)]
pub(crate) struct Motion {
    last: Option<(PlayerState, f64, u64)>,
    drop_m: f32,
    roll: f32,
    impact: f32,
    braking: f32,
    lateral_m: f32,
    surge_m: f32,
    sprint: bool,
    elapsed: f32,
}

impl Motion {
    fn advance(
        &mut self,
        p: PlayerState,
        cycles: f64,
        MotionSample {
            run,
            sprint,
            preparation,
            ..
        }: MotionSample,
        epoch: u64,
        dt: f32,
        strength: Strength,
    ) {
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
        // Feed ground speed loss into a short dip. The eye filter below
        // rounds the onset without changing aim or pushing through walls.
        self.braking = if p.grounded && prev.grounded {
            let loss = (prev.horizontal_speed() - p.horizontal_speed()).max(0.);
            (self.braking * (-dt / 0.1).exp() + loss * 0.003).min(0.018)
        } else {
            0.
        };
        let stride = cycles.fract() as f32 * std::f32::consts::TAU;
        let weight = if p.grounded {
            (p.horizontal_speed() / 4.).min(1.)
        } else {
            0.
        };
        let (s, c) = p.yaw.sin_cos();
        let lateral = (p.velocity[0] * c - p.velocity[2] * s) / 4.;
        // Drive translation from actual velocity. Duplicate render samples between
        // simulation ticks must neither re-arm the pulse nor interrupt a strafe.
        let side = if p.grounded {
            lateral.clamp(-1., 1.)
        } else {
            0.
        };
        self.lateral_m +=
            (0.008 * side * strength.roll - self.lateral_m) * (1. - (-dt / 0.10).exp());
        let forward = Vec3::from(p.velocity).dot(player::forward_xz(p.yaw));
        let span = sprint - run;
        if span <= 0. || forward <= run + 0.2 * span {
            self.sprint = false;
            self.elapsed = 0.;
        } else if !self.sprint && forward >= run + 0.65 * span {
            self.sprint = true;
            let old = Vec3::from(prev.velocity).dot(player::forward_xz(prev.yaw));
            // Entering a scene already sprinting is not a new start.
            self.elapsed = if old >= run + 0.65 * span || !p.grounded {
                0.14
            } else {
                0.
            };
        }
        self.surge_m = if self.sprint && p.grounded {
            self.elapsed = (self.elapsed + dt).min(0.14);
            let pulse = (std::f32::consts::PI * self.elapsed / 0.14).sin();
            0.018 * strength.bob * pulse * pulse
        } else {
            self.elapsed = 0.14;
            0.
        };
        let bank = weight * (0.18 * stride.sin() - 0.62 * lateral.clamp(-1., 1.));
        self.roll += (bank * strength.roll - self.roll) * (1. - (-dt / 0.11).exp());
        let bob = weight * 0.007 * (1. + (2. * stride).cos());
        // A tap asks for 15 mm, full preparation for 40 mm. Keep the
        // physical camera height and authoritative weapon ray unchanged.
        let target = (bob + self.braking + 0.040 * preparation) * strength.bob
            + self.impact * strength.landing;
        self.drop_m += (target - self.drop_m) * (1. - (-dt / 0.04).exp());
    }

    pub fn apply(
        &mut self,
        views: &mut [gwe_render::RenderView],
        sample: Option<(PlayerState, f64, MotionSample)>,
        epoch: u64,
        dt: f32,
        ads: bool,
        strength: Strength,
    ) {
        let Some((p, cycles, speeds)) = sample else {
            *self = Self::default();
            return;
        };
        self.advance(p, cycles, speeds, epoch, dt, strength);
        if ads {
            return;
        }
        let side = player::right_xz(p.yaw) * self.lateral_m;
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
            let offset = if speeds.blocked {
                Vec3::ZERO
            } else {
                side + axis * self.surge_m - down
            };
            cam.position += offset;
            cam.target += offset;
            cam.up = Quat::from_axis_angle(axis, self.roll.clamp(-0.8, 0.8).to_radians()) * cam.up;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SPEEDS: MotionSample = MotionSample {
        run: 7.2,
        sprint: 8.5,
        preparation: 0.,
        blocked: false,
    };
    #[test]
    fn clearance_covers_interpolated_eye_and_ignores_distant_walls() {
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld};
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.01, 1., 1.))
                    .at(gwe_physics::Vec3::new(0.08, 0., 0.)),
            )
            .unwrap();
        world.step(1. / 60.);
        assert!(obstructed(&world, Vec3::ZERO, -Vec3::X * 0.15));
        assert!(!obstructed(&world, -Vec3::X, -Vec3::X * 0.9));
    }

    #[test]
    fn preparation_scales_with_hold_and_decays_across_frame_rates() {
        let p = PlayerState {
            position: [0.; 3],
            velocity: [0.; 3],
            grounded: true,
            yaw: 0.,
            pitch: 0.,
            eye_height: 1.6,
        };
        for hz in [30, 60, 120, 240] {
            for (charge, expected) in [(0.375, 0.015), (1., 0.040)] {
                let mut m = Motion::default();
                let dt = 1. / hz as f32;
                let sample = MotionSample {
                    preparation: charge,
                    ..SPEEDS
                };
                m.advance(p, 0., SPEEDS, 1, dt, Strength::FULL);
                for _ in 0..hz / 6 {
                    m.advance(p, 0., sample, 1, dt, Strength::FULL);
                }
                assert!((m.drop_m - expected).abs() < 0.001);
                for _ in 0..hz / 5 {
                    m.advance(p, 0., SPEEDS, 1, dt, Strength::FULL);
                }
                assert!(m.drop_m < 0.001);
            }
        }
    }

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
        m.apply(
            &mut views,
            Some((p, 0., SPEEDS)),
            1,
            0.,
            true,
            Strength::FULL,
        );
        assert_eq!(views[0].camera.position, base.position);
        assert_eq!(views[0].camera.up, base.up);
        m.apply(
            &mut views,
            Some((
                p,
                0.,
                MotionSample {
                    blocked: true,
                    ..SPEEDS
                },
            )),
            1,
            0.,
            false,
            Strength::FULL,
        );
        assert_eq!(views[0].camera.position, base.position);
        assert_eq!(views[0].camera.target, base.target);
        m.apply(
            &mut views,
            Some((p, 0., SPEEDS)),
            1,
            0.,
            false,
            Strength::FULL,
        );
        let cam = &views[0].camera;
        assert!((base.position.y - cam.position.y - 0.05).abs() < 0.00001);
        assert!((base.target - base.position).distance(cam.target - cam.position) < 0.00001);
        assert_ne!(cam.up, base.up);
    }

    #[test]
    fn step_roll_and_impact_scale_independently_on_the_same_landing() {
        let run = |strength| {
            let falling = PlayerState {
                position: [0.; 3],
                velocity: [4., -8., 0.],
                grounded: false,
                yaw: 0.,
                pitch: 0.,
                eye_height: 1.6,
            };
            let landed = PlayerState {
                velocity: [4., 0., 0.],
                grounded: true,
                ..falling
            };
            let mut views = gwe_render::default_views((1280, 720));
            let base = views[0].camera;
            let mut motion = Motion::default();
            let dt = 1. / 60.;
            motion.advance(falling, 0.95, SPEEDS, 1, dt, strength);
            motion.apply(
                &mut views,
                Some((landed, 1., SPEEDS)),
                1,
                dt,
                false,
                strength,
            );
            let cam = views[0].camera;
            if strength.roll == 0. {
                assert_eq!(cam.up, base.up);
            } else {
                assert_ne!(cam.up, base.up);
            }
            if strength == Strength::default() {
                assert_eq!(cam.position, base.position);
                assert_eq!(cam.target, base.target);
            }
            (motion.drop_m, motion.roll)
        };

        let off = Strength::default();
        assert_eq!(run(off), (0., 0.));
        let bob = run(Strength { bob: 1., ..off });
        let roll = run(Strength { roll: 1., ..off });
        let landing = run(Strength { landing: 1., ..off });
        let full = run(Strength::FULL);
        let minimal = run(Strength::MINIMAL);
        let damp = 1. - (-1.0f32 / 60. / 0.04).exp();
        assert!((bob.0 - 0.014 * damp).abs() < 1e-7);
        assert!((landing.0 - 0.045 * damp).abs() < 1e-7);
        assert!((full.0 - bob.0 - landing.0).abs() < 1e-7);
        assert_eq!(full.1, roll.1);
        assert_eq!(minimal, (0.25 * full.0, 0.));
    }

    #[test]
    fn ground_stop_dips_once_without_stride_progress() {
        for hz in [30, 60, 144, 240] {
            let mut m = Motion::default();
            let dt = 1. / hz as f32;
            let mut p = PlayerState {
                position: [0.; 3],
                velocity: [0., 0., 6.],
                grounded: true,
                yaw: 0.,
                pitch: 0.,
                eye_height: 1.6,
            };
            m.advance(
                p,
                1.,
                MotionSample {
                    run: 3.,
                    sprint: 5.,
                    ..SPEEDS
                },
                1,
                dt,
                Strength::FULL,
            );
            p.velocity = [0.; 3];
            let mut peak = 0_f32;
            let mut returning = false;
            for _ in 0..hz {
                let last = m.drop_m;
                m.advance(
                    p,
                    1.,
                    MotionSample {
                        run: 3.,
                        sprint: 5.,
                        ..SPEEDS
                    },
                    1,
                    dt,
                    Strength::FULL,
                );
                returning |= m.drop_m < last;
                assert!(!returning || m.drop_m <= last);
                peak = peak.max(m.drop_m);
            }
            assert!((0.009..0.014).contains(&peak));
            assert!(m.drop_m < 0.00001);
            assert_eq!(m.roll, 0.);
        }
    }

    #[test]
    fn sprint_pulses_once_per_acceleration_and_resets_at_a_wall() {
        for hz in [30, 60, 144, 240] {
            let dt = 1. / hz as f32;
            let mut m = Motion::default();
            let mut p = PlayerState {
                position: [0.; 3],
                velocity: [0., 0., -3.],
                grounded: true,
                yaw: 0.,
                pitch: 0.,
                eye_height: 1.6,
            };
            let speeds = MotionSample {
                run: 3.,
                sprint: 5.,
                ..SPEEDS
            };
            m.advance(p, 0., speeds, 1, dt, Strength::FULL);
            for _ in 0..2 {
                let mut peak = 0.0f32;
                for i in 0..hz {
                    p.velocity[2] = if i > hz / 3 && i % 2 == 0 { -4. } else { -5. };
                    m.advance(p, 0., speeds, 1, dt, Strength::FULL);
                    peak = peak.max(m.surge_m);
                    if i > hz / 4 {
                        assert!(m.surge_m < 1e-6);
                    }
                }
                assert!((0.017..=0.0181).contains(&peak));
                p.velocity = [0.; 3];
                m.advance(p, 0., speeds, 1, dt, Strength::FULL);
                assert_eq!(m.surge_m, 0.);
            }
            p.velocity[2] = -5.;
            m.advance(p, 0., speeds, 1, dt, Strength::FULL);
            assert!(m.surge_m > 0.);
            m.advance(p, 0., speeds, 2, dt, Strength::FULL);
            m.advance(p, 0., speeds, 2, dt, Strength::FULL);
            assert!(m.surge_m < 1e-6);
        }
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
                m.advance(p, i as f64 / hz as f64, SPEEDS, 1, dt, Strength::FULL);
                assert!(m.roll.abs() <= 0.8);
            }
            assert!(m.roll < -0.4 && m.drop_m > 0.);
            assert!((0.0079..=0.008).contains(&m.lateral_m));
            p.velocity[0] = -6.;
            for _ in 0..hz {
                m.advance(p, 1., SPEEDS, 1, dt, Strength::FULL);
                assert!(m.lateral_m.abs() <= 0.008);
            }
            assert!(m.lateral_m < -0.0079 && m.roll > 0.4);
            p.grounded = false;
            p.velocity = [0., -9., 0.];
            m.advance(p, 1., SPEEDS, 1, dt, Strength::FULL);
            p.grounded = true;
            p.velocity = [0.; 3];
            m.advance(p, 1., SPEEDS, 1, dt, Strength::FULL);
            let impact = m.impact;
            assert!(impact > 0.);
            m.advance(p, 1., SPEEDS, 1, 0., Strength::FULL);
            assert_eq!(impact, m.impact);
            m.advance(p, 1., SPEEDS, 1, dt, Strength::FULL);
            assert!(m.impact < impact);
            m.advance(p, 1., SPEEDS, 2, dt, Strength::FULL);
            assert_eq!((m.roll, m.drop_m, m.impact), (0., 0., 0.));
        }
    }
}
