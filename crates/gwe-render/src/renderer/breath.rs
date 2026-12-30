//! Small, world-space exhalations for the primary first-person camera.
//! Shares the transparent depth pass, never evicts a shot or a decal.
use crate::bullet_fx::{billboard_axes, push_billboard, BULLET_FX_MAX_QUADS};
use glam::Vec3;

const INTERVAL: f32 = 3.4;
const PUFF_LIFE: f32 = 1.05;
const STAGGER: f32 = 0.21;
const COUNT: usize = 3;

#[derive(Default, Clone, Copy)]
struct Puff {
    origin: Vec3,
    direction: Vec3,
    velocity: Vec3,
    age: f32,
}

#[derive(Default)]
pub(super) struct Breath {
    puffs: [Option<Puff>; COUNT],
    elapsed: f32,
    intensity: f32,
    previous: Option<Vec3>,
}

impl Breath {
    pub(super) fn active(&self) -> bool {
        self.intensity > 0. && self.puffs.iter().any(Option::is_some)
    }

    pub(super) fn advance(&mut self, camera: &crate::view::Camera, dt: f32, intensity: f32) {
        if !(intensity > 0.) || !dt.is_finite() {
            if self.previous.is_some() {
                *self = Self::default();
            }
            return;
        }
        let eye = camera.position;
        let delta = eye - self.previous.unwrap_or(eye);
        self.previous = Some(eye);
        self.intensity = intensity.min(2.);
        if delta.length_squared() > 1. || dt > 0.5 {
            self.puffs.fill(None);
            self.elapsed = 0.;
            return;
        }
        if dt <= 0. {
            return;
        }
        let velocity = (delta / dt).clamp_length_max(6.);
        let forward = (camera.target - eye).normalize_or_zero();
        let up = camera.up.normalize_or_zero();
        let start = self.elapsed;
        self.elapsed = (start + dt) % INTERVAL;
        for (i, puff) in self.puffs.iter_mut().enumerate() {
            if let Some(p) = puff {
                p.age += dt;
                if p.age >= PUFF_LIFE {
                    *puff = None;
                }
            }
            let at = 0.095 + STAGGER * i as f32;
            let age = (self.elapsed - at).rem_euclid(INTERVAL);
            if age < dt {
                *puff = Some(Puff {
                    origin: eye - up * 0.113 + forward * 0.14,
                    direction: forward,
                    velocity,
                    age,
                });
            }
        }
    }

    pub(super) fn append(
        &self,
        out: &mut Vec<f32>,
        quads: u32,
        cam: [f32; 3],
        wind: [f32; 3],
        light: f32,
    ) -> u32 {
        let mut count = 0;
        for (i, p) in self.puffs.iter().enumerate() {
            let Some(p) = p else { continue };
            if quads + count >= BULLET_FX_MAX_QUADS as u32 {
                break;
            }
            let t = p.age / PUFF_LIFE;
            let lift = Vec3::Y * (0.13 * t * t);
            let center = p.origin
                + p.direction * (0.62 * t * (1.65 - t))
                + lift
                + Vec3::from_array(wind) * (0.42 * t * t)
                + p.velocity * (p.age * (1. - 0.45 * t));
            let near = ((center.distance(Vec3::from_array(cam)) - 0.15) * 7.).clamp(0., 1.);
            let opacity = self.intensity * near * (t * 6.).min(1.) * (1. - t).powi(2) * 0.33;
            if opacity < 0.001 {
                continue;
            }
            let pos = center.to_array();
            let brightness = light.clamp(0., 1.3);
            push_billboard(
                out,
                pos,
                billboard_axes(pos, cam, i as f32 * 2.4 + t * 0.53),
                0.037 + 0.165 * t,
                [
                    0.71 * brightness,
                    0.79 * brightness,
                    0.86 * brightness,
                    opacity,
                ],
                [3., 1. + t],
            );
            count += 1;
        }
        count
    }
}

impl super::Renderer {
    pub fn update_cold_breath(&mut self, dt: f32, intensity: f32) {
        self.breath.advance(
            &self.views[super::PRIMARY_VIEW_INDEX].camera,
            dt,
            if self.underground { 0. } else { intensity },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn puffs_follow_time_clear_immediately_and_respect_the_pool() {
        let camera = crate::view::Camera::look_at(Vec3::ZERO, Vec3::Z, 60.);
        for fps in [30, 60, 120] {
            let mut b = Breath::default();
            for _ in 0..fps / 2 {
                b.advance(&camera, 1. / fps as f32, 1.);
            }
            let mut vertices = Vec::new();
            assert_eq!(b.append(&mut vertices, 0, [0.; 3], [0.; 3], 1.), 2);
            assert_eq!(
                b.append(
                    &mut vertices,
                    BULLET_FX_MAX_QUADS as u32,
                    [0.; 3],
                    [0.; 3],
                    1.
                ),
                0
            );
            b.advance(&camera, 0., 0.);
            assert!(!b.active());
            for _ in 0..fps * 2 {
                b.advance(&camera, 1. / fps as f32, 1.);
            }
            assert!(!b.active());
        }
    }
}
