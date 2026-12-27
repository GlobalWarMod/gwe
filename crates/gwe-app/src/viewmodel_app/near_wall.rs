//! Camera-relative weapon raise based on the xray-16 near-wall handling pose.

use glam::{Mat3, Mat4, Quat, Vec3};
use gwe_physics::{PhysicsWorld, Vec3 as PhysicsVec3};
use gwe_render::Camera;
use std::time::{Duration, Instant};

const NEAR_DISTANCE: f32 = 0.5;
const FAR_DISTANCE: f32 = 1.0;
const TIME_CONSTANT: f32 = 0.1;

// Keep the xray raise angles reflected into the GWE camera axes. The GWE
// rig already positions the grip down and forward, so move that pivot
// slightly down and tuck it back instead of reusing xray's eye-relative offset.
const OFFSET: Vec3 = Vec3::new(0.015, -0.035, 0.19);
// Reserve depth against the scene wall while preserving the apparent HUD size.
const RAISED_DEPTH_SCALE: f32 = 0.34;
const ROTATION: Vec3 = Vec3::new(0.9219, 0.0972, 0.2525);

#[derive(Clone, Copy)]
pub(crate) struct Ray {
    origin: Vec3,
    direction: Vec3,
}

impl Ray {
    fn from_camera(camera: &Camera) -> Option<Self> {
        let direction = (camera.target - camera.position).try_normalize()?;
        // A ray directed steeply down is meant to inspect the floor/body.
        (camera.position.is_finite() && direction.y > -0.6).then_some(Self {
            origin: camera.position,
            direction,
        })
    }

    fn distance(self, world: &dyn PhysicsWorld) -> Option<f32> {
        let _zone = gwe_profiler::zone!("viewmodel/near_wall/ray");
        let hit = world.cast_ray_world(
            PhysicsVec3::new(self.origin.x, self.origin.y, self.origin.z),
            PhysicsVec3::new(self.direction.x, self.direction.y, self.direction.z),
            FAR_DISTANCE,
        );
        (hit.hit && hit.distance.is_finite() && (0.0..FAR_DISTANCE).contains(&hit.distance))
            .then_some(hit.distance)
    }

    pub(crate) fn sample(self, world: &dyn PhysicsWorld) -> Sample {
        Sample {
            ray: self,
            distance: self.distance(world),
            at: Instant::now(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    ray: Ray,
    distance: Option<f32>,
    at: Instant,
}

impl Sample {
    fn distance_for(self, ray: Ray) -> Option<f32> {
        // The worker answer may survive multiple render frames. Drop it
        // after a camera cut, a quick turn or an overdue publication.
        if self.at.elapsed() > Duration::from_millis(100)
            || self.ray.origin.distance_squared(ray.origin) > 0.15 * 0.15
            || self.ray.direction.dot(ray.direction) < 0.995
        {
            return None;
        }
        self.distance
    }
}

pub(crate) enum Source<'a> {
    Local(Option<&'a dyn PhysicsWorld>),
    Worker(Option<Sample>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Raise {
    transform: Mat4,
    depth_scale: f32,
}

pub(super) struct Pose {
    weight: f32,
    profiled: bool,
}

impl Pose {
    pub(super) fn new(profiled: bool) -> Self {
        Self {
            weight: 0.0,
            profiled,
        }
    }

    pub(super) fn reset(&mut self) {
        self.weight = 0.0;
    }

    pub(super) fn update(
        &mut self,
        camera: &Camera,
        source: Source<'_>,
        dt: f32,
        aim_weight: f32,
    ) -> (Option<Raise>, Option<Ray>) {
        let ray = if dt.is_finite() && dt > 0.0 && aim_weight < 1.0 {
            Ray::from_camera(camera)
        } else {
            None
        };
        let (distance, outgoing) = match source {
            Source::Local(world) => (
                ray.zip(world).and_then(|(ray, world)| ray.distance(world)),
                None,
            ),
            Source::Worker(sample) => (
                ray.zip(sample)
                    .and_then(|(ray, sample)| sample.distance_for(ray)),
                ray,
            ),
        };
        let previous = self.weight;
        if dt.is_finite() && dt > 0.0 {
            let target = distance.map_or(0.0, |distance| {
                ((FAR_DISTANCE - distance) / (FAR_DISTANCE - NEAR_DISTANCE)).clamp(0.0, 1.0)
            });
            self.weight += (target - self.weight) * (-(-dt / TIME_CONSTANT).exp_m1());
            if (self.weight - target).abs() < 0.001 {
                self.weight = target;
            }
        }
        if (previous > 0.01) != (self.weight > 0.01) {
            log::debug!(
                "near-wall stance: weight {:.3}, distance {:?}",
                self.weight,
                distance
            );
        }
        (self.transform(aim_weight), outgoing)
    }

    fn transform(&self, aim_weight: f32) -> Option<Raise> {
        let weight = self.weight * (1.0 - aim_weight);
        if weight <= 0.0 {
            return None;
        }
        // Asset fallback models lack a calibrated grip pivot. Use a milder
        // pose to keep them in frame with the built-in HUD placement.
        let strength = if self.profiled { 1.0 } else { 0.60 };
        let rotation = ROTATION * (weight * strength);
        let rotation = Quat::from_rotation_z(rotation.z)
            * Quat::from_rotation_y(rotation.y)
            * Quat::from_rotation_x(rotation.x);
        Some(Raise {
            transform: Mat4::from_rotation_translation(rotation, OFFSET * (weight * strength)),
            depth_scale: 1.0 - weight * (1.0 - RAISED_DEPTH_SCALE),
        })
    }
}

/// Raises around the posed item origin in view axes, then fits the raised HUD
/// into depth in front of the obstacle. Scaling about the eye preserves
/// screen positions of the weapon, hands and their shared attachment.
pub(super) fn apply(raise: Raise, camera_world: Mat4, model: Mat4) -> Mat4 {
    let view = Mat3::from_mat4(camera_world);
    let pivot = model.w_axis + (view * raise.transform.w_axis.truncate()).extend(0.0);
    let rotation = view * Mat3::from_mat4(raise.transform) * view.transpose();
    let mut model = Mat4::from_mat3(rotation * raise.depth_scale) * model;
    let eye = camera_world.w_axis;
    model.w_axis = eye + (pivot - eye) * raise.depth_scale;
    model
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::{BodyDesc, CharacterControllerDesc, ColliderShape};
    use gwe_physics_rapier::RapierPhysicsWorld;

    fn camera() -> Camera {
        Camera::look_at(Vec3::Y, Vec3::Y - Vec3::Z, 75.0)
    }

    #[test]
    fn wall_raises_the_barrel_and_sight_or_open_space_restore_the_normal_pose() {
        let mut world = RapierPhysicsWorld::new();
        world
            .create_character(&CharacterControllerDesc::human(PhysicsVec3::new(
                0.0, 1.0, -0.3,
            )))
            .unwrap();
        world.step(1.0 / 60.0);
        let ray = Ray::from_camera(&camera()).unwrap();
        assert!(
            world
                .cast_ray(
                    PhysicsVec3::new(0.0, 1.0, 0.0),
                    PhysicsVec3::new(0.0, 0.0, -1.0),
                    FAR_DISTANCE,
                )
                .hit,
            "the character would block an unfiltered ray"
        );
        assert_eq!(
            ray.distance(&world),
            None,
            "a character alone cannot raise the HUD"
        );
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 0.1))
                    .at(PhysicsVec3::new(0.0, 1.0, -0.65)),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        let distance = ray.distance(&world).unwrap();
        assert!((distance - 0.55).abs() < 1e-4);
        let mut pose = Pose::new(true);
        for _ in 0..60 {
            pose.update(&camera(), Source::Local(Some(&world)), 1.0 / 60.0, 0.0);
        }
        assert!((pose.weight - 0.9).abs() < 0.001);
        let raised = pose.transform(0.0).unwrap();
        assert!(raised.transform.transform_vector3(Vec3::NEG_Z).y > 0.6);
        assert!(raised.transform.transform_point3(Vec3::ZERO).y < 0.0);
        let item = Mat4::from_translation(Vec3::new(0.12, -0.16, -0.42));
        let applied = apply(raised, Mat4::IDENTITY, item);
        assert!(applied.w_axis.z > item.w_axis.z, "the grip retracts");
        assert!(applied.transform_vector3(Vec3::NEG_Z).normalize().y > 0.6);
        let fallback = Pose {
            weight: pose.weight,
            profiled: false,
        }
        .transform(0.0)
        .unwrap();
        assert!(fallback.transform.transform_vector3(Vec3::NEG_Z).y < 0.6);
        let unscaled = apply(
            Raise {
                depth_scale: 1.0,
                ..raised
            },
            Mat4::IDENTITY,
            item,
        );
        let muzzle = Vec3::NEG_Z * 0.55;
        let compressed = applied.transform_point3(muzzle);
        let original = unscaled.transform_point3(muzzle);
        assert!(compressed
            .normalize()
            .abs_diff_eq(original.normalize(), 1e-5));
        assert!(
            compressed.z > original.z,
            "the raised muzzle uses less scene depth"
        );
        assert!(pose.transform(1.0).is_none());
        let away = Camera::look_at(Vec3::Y, Vec3::Y + Vec3::Z, 75.0);
        let frozen = pose.update(&away, Source::Local(Some(&world)), 0.0, 0.0).0;
        assert_eq!(frozen, Some(raised));
        for _ in 0..60 {
            pose.update(&away, Source::Local(Some(&world)), 1.0 / 60.0, 0.0);
        }
        assert!(pose.transform(0.0).is_none());
    }

    #[test]
    fn worker_samples_require_a_matching_camera_and_downward_views_do_not_probe() {
        let camera = camera();
        let ray = Ray::from_camera(&camera).unwrap();
        let sample = Sample {
            ray,
            distance: Some(0.5),
            at: Instant::now(),
        };
        let mut pose = Pose::new(true);
        let (raised, outgoing) = pose.update(&camera, Source::Worker(Some(sample)), 0.10, 0.0);
        assert!(raised.is_some() && outgoing.is_some());
        assert!((pose.weight - (1.0 - (-1.0f32).exp())).abs() < 1e-6);

        let turned = Camera::look_at(camera.position, camera.position + Vec3::X, 75.0);
        let moved = Camera::look_at(camera.position + Vec3::X, camera.target + Vec3::X, 75.0);
        assert!(sample
            .distance_for(Ray::from_camera(&turned).unwrap())
            .is_none());
        assert!(sample
            .distance_for(Ray::from_camera(&moved).unwrap())
            .is_none());
        let expired = Sample {
            at: sample.at - Duration::from_secs(1),
            ..sample
        };
        assert!(expired.distance_for(ray).is_none());

        let down = Camera::look_at(camera.position, Vec3::ZERO - 0.2 * Vec3::Z, 75.0);
        assert!(pose
            .update(&down, Source::Worker(None), 0.1, 0.0)
            .1
            .is_none());
        assert!(pose
            .update(&camera, Source::Worker(Some(sample)), 0.1, 1.0)
            .0
            .is_none());
        assert!(pose
            .update(&camera, Source::Worker(Some(sample)), 0.1, 1.0)
            .1
            .is_none());
    }
}
