//! Camera-relative weapon raise based on the xray-16 near-wall handling pose.

use glam::{Mat3, Mat4, Quat, Vec3};
use gwe_physics::{PhysicsWorld, Vec3 as PhysicsVec3};
use gwe_render::Camera;
use std::time::{Duration, Instant};

const NEAR_DISTANCE: f32 = 0.5;
const FAR_DISTANCE: f32 = 1.0;
// Keep ADS from cycling when the camera bobs across the raise threshold.
const RELEASE_MARGIN: f32 = 0.05;
// Include long barrels beyond the range where the hip pose starts to rise.
const PROBE_DISTANCE: f32 = 1.5;
const WALL_MARGIN: f32 = 0.01;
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
    barrel: Option<Vec3>,
}

impl Ray {
    fn from_camera(camera: &Camera) -> Option<Self> {
        let direction = (camera.target - camera.position).try_normalize()?;
        // A ray directed steeply down is meant to inspect the floor/body.
        (camera.position.is_finite() && direction.y > -0.6).then_some(Self {
            origin: camera.position,
            direction,
            barrel: None,
        })
    }

    fn distance(self, world: &dyn PhysicsWorld) -> Option<f32> {
        let _zone = gwe_profiler::zone!("viewmodel/near_wall/ray");
        // A long weapon moves onto the sight line in ADS. A narrow obstacle
        // there can miss every offset hip ray, including during aim release.
        let range = self.barrel.map_or(PROBE_DISTANCE, |end| {
            PROBE_DISTANCE.max(end.dot(self.direction) + RELEASE_MARGIN)
        });
        let mut closest = self.cast(world, self.direction, range);
        if let Some(barrel) = self.barrel {
            // Trace the natural hip pose even while raised or aiming. Probing
            // the retracted pose would repeatedly lose and regain contact.
            let right = self.direction.cross(Vec3::Y).normalize_or_zero() * 0.045;
            let down = self.direction.cross(right);
            for offset in [Vec3::ZERO, right, -right, down, -down] {
                let end = barrel + offset;
                let length = end.length();
                let direction = end / length;
                // The ADS release margin is measured along the camera axis.
                // Oblique hip rays need extra travel to cover that depth.
                let forward = direction.dot(self.direction);
                let range = length + RELEASE_MARGIN / forward;
                if let Some(hit) = self.cast(world, direction, range) {
                    let depth = hit * forward;
                    closest = Some(closest.map_or(depth, |d| d.min(depth)));
                }
            }
        }
        closest
    }

    fn cast(self, world: &dyn PhysicsWorld, direction: Vec3, range: f32) -> Option<f32> {
        let hit = world.cast_ray_world(
            PhysicsVec3::new(self.origin.x, self.origin.y, self.origin.z),
            PhysicsVec3::new(direction.x, direction.y, direction.z),
            range,
        );
        (hit.hit && hit.distance.is_finite() && (0.0..range).contains(&hit.distance))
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
        match (self.ray.barrel, ray.barrel) {
            (Some(old), Some(new)) if old.distance_squared(new) <= 0.1 * 0.1 => {}
            (None, None) => {}
            _ => return None,
        }
        // Account for motion toward a close wall since the worker's probe.
        let advance = (ray.origin - self.ray.origin).dot(self.ray.direction);
        self.distance.map(|distance| (distance - advance).max(0.0))
    }
}

pub(crate) enum Source<'a> {
    Local(Option<&'a dyn PhysicsWorld>),
    Worker(Option<Sample>),
}

pub(super) struct Pose {
    weight: f32,
    profiled: bool,
    bounds: Option<[f32; 6]>,
    depth_scale: f32,
    distance: Option<f32>,
    blocks_aim: bool,
    muzzle: Option<Vec3>,
}

impl Pose {
    pub(super) fn new(profiled: bool, bounds: Option<[f32; 6]>) -> Self {
        Self {
            weight: 0.0,
            profiled,
            bounds,
            depth_scale: 1.0,
            distance: None,
            blocks_aim: false,
            muzzle: None,
        }
    }

    pub(super) fn set_barrel(&mut self, rig: Mat4, muzzle: Option<Vec3>) {
        let tip = muzzle.map(|point| rig.transform_point3(point));
        let depth = self.bounds.map(|b| farthest_depth(b, Mat4::IDENTITY, rig));
        let mut end = tip.unwrap_or(rig.w_axis.truncate());
        // Include geometry extending past the muzzle bone (e.g. suppressor).
        end.z = end.z.min(-depth.unwrap_or(0.0));
        self.muzzle = (end.is_finite() && end.z < -0.2 && end.length() <= 2.5).then_some(end);
    }

    pub(super) fn reset(&mut self) {
        self.weight = 0.0;
        self.depth_scale = 1.0;
        self.distance = None;
        self.blocks_aim = false;
    }

    pub(super) fn raised(&self) -> bool {
        self.blocks_aim || self.weight > 0.001
    }

    pub(super) fn blocks_aim(&self) -> bool {
        self.blocks_aim
    }

    pub(super) fn apply(
        &mut self,
        camera: &Camera,
        dt: f32,
        aim_weight: f32,
        camera_world: Mat4,
        model: Mat4,
    ) -> Mat4 {
        // Ease the tilt in as the weapon leaves the sight line.
        // Test the final pose so the hip raise and the depth limit do not
        // both retract an already clear barrel.
        let mut raised = self.transform(aim_weight).map_or(model, |pose| {
            let view = Mat3::from_mat4(camera_world);
            let pivot = model.w_axis + (view * pose.w_axis.truncate()).extend(0.0);
            let rotation = view * Mat3::from_mat4(pose) * view.transpose();
            let mut raised = Mat4::from_mat3(rotation) * model;
            raised.w_axis = pivot;
            raised
        });
        let base = 1.0 - self.weight * (1.0 - aim_weight) * (1.0 - RAISED_DEPTH_SCALE);
        if dt.is_finite() && dt > 0.0 {
            let target = match (self.distance, self.bounds) {
                (Some(distance), Some(bounds)) => {
                    let depth = farthest_depth(bounds, camera_world, raised);
                    if depth > camera.near {
                        ((distance - WALL_MARGIN).max(camera.near) / depth).min(1.0)
                    } else {
                        1.0
                    }
                }
                _ => 1.0,
            };
            // Pull in immediately, ease out on retreat or a missed probe.
            if target < self.depth_scale + 0.001 {
                self.depth_scale = target;
            } else {
                self.depth_scale += (target - self.depth_scale) * (-(-dt / TIME_CONSTANT).exp_m1());
            }
        }
        // Uniform scaling about the eye preserves the screen positions
        // of the sight, hands and their shared attachment.
        let scale = self.depth_scale.min(base);
        if scale < 1.0 {
            let eye = camera_world.w_axis;
            raised.x_axis *= scale;
            raised.y_axis *= scale;
            raised.z_axis *= scale;
            raised.w_axis = eye + (raised.w_axis - eye) * scale;
        }
        raised
    }

    // Sample once before the optics choose the camera FOV. Keep the same
    // distance for the final model depth limit later in this frame.
    pub(super) fn probe(&mut self, camera: &Camera, source: Source<'_>, dt: f32) -> Option<Ray> {
        if !dt.is_finite() || dt <= 0.0 {
            return None;
        }
        let mut ray = Ray::from_camera(camera);
        if let Some(ray) = &mut ray {
            ray.barrel = self
                .muzzle
                .map(|end| super::camera_world(camera).transform_vector3(end));
        }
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
        self.distance = distance;
        let reach = self
            .muzzle
            .map_or(FAR_DISTANCE, |end| FAR_DISTANCE.max(-end.z));
        let threshold = if self.blocks_aim {
            reach + RELEASE_MARGIN
        } else {
            reach
        };
        self.blocks_aim = distance.is_some_and(|d| d < threshold);
        let previous = self.weight;
        let target = distance.map_or(0.0, |distance| {
            ((reach - distance) / (FAR_DISTANCE - NEAR_DISTANCE)).clamp(0.0, 1.0)
        });
        self.weight += (target - self.weight) * (-(-dt / TIME_CONSTANT).exp_m1());
        if (self.weight - target).abs() < 0.001 {
            self.weight = target;
        }
        if (previous > 0.01) != (self.weight > 0.01) {
            log::debug!(
                "near-wall stance: weight {:.3}, distance {:?}",
                self.weight,
                distance
            );
        }
        outgoing
    }

    fn transform(&self, aim_weight: f32) -> Option<Mat4> {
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
        Some(Mat4::from_rotation_translation(
            rotation,
            OFFSET * (weight * strength),
        ))
    }
}

// Support of the bind-pose box along the camera axis. The mesh is scanned
// once at equip time, independent of the number of frames and bone updates.
fn farthest_depth(bounds: [f32; 6], camera_world: Mat4, model: Mat4) -> f32 {
    let [x0, y0, z0, x1, y1, z1] = bounds;
    let forward = -camera_world.z_axis.truncate();
    let axis = Mat3::from_mat4(model).transpose() * forward;
    let origin = (model.w_axis - camera_world.w_axis).truncate();
    forward.dot(origin)
        + (axis * Vec3::new(x0, y0, z0))
            .max(axis * Vec3::new(x1, y1, z1))
            .element_sum()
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
    fn wall_raises_the_barrel_and_open_space_restores_the_normal_pose() {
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
        let mut pose = Pose::new(true, None);
        for _ in 0..60 {
            pose.probe(&camera(), Source::Local(Some(&world)), 1.0 / 60.0);
        }
        assert!((pose.weight - 0.9).abs() < 0.001);
        let raised = pose.transform(0.0).unwrap();
        assert!(raised.transform_vector3(Vec3::NEG_Z).y > 0.6);
        assert!(raised.transform_point3(Vec3::ZERO).y < 0.0);
        let eye = camera().position;
        let cam_world = Mat4::from_translation(eye);
        let item = Mat4::from_translation(eye + Vec3::new(0.12, -0.16, -0.42));
        let applied = pose.apply(&camera(), 0.0, 0.0, cam_world, item);
        assert!(applied.w_axis.z > item.w_axis.z, "the grip retracts");
        assert!(applied.transform_vector3(Vec3::NEG_Z).normalize().y > 0.6);
        let fallback = Pose {
            weight: pose.weight,
            ..Pose::new(false, None)
        }
        .transform(0.0)
        .unwrap();
        assert!(fallback.transform_vector3(Vec3::NEG_Z).y < 0.6);
        let muzzle = Vec3::NEG_Z * 0.55;
        let compressed = applied.transform_point3(muzzle) - eye;
        let original = item.w_axis.truncate() - eye + raised.transform_point3(muzzle);
        assert!(compressed
            .normalize()
            .abs_diff_eq(original.normalize(), 1e-5));
        assert!(
            compressed.z > original.z,
            "the raised muzzle uses less scene depth"
        );
        assert!(pose.transform(1.0).is_none());
        let away = Camera::look_at(Vec3::Y, Vec3::Y + Vec3::Z, 75.0);
        pose.probe(&away, Source::Local(Some(&world)), 0.0);
        assert_eq!(pose.transform(0.0), Some(raised));
        for _ in 0..60 {
            pose.probe(&away, Source::Local(Some(&world)), 1.0 / 60.0);
        }
        assert!(pose.transform(0.0).is_none());
    }

    #[test]
    fn long_barrel_catches_a_jamb_and_low_cover_outside_the_sight_line() {
        let cam = camera();
        let dt = 1.0 / 60.0;
        for center in [Vec3::new(0.14, 0.9, -1.1), Vec3::new(0.1, 0.86, -1.1)] {
            let mut world = RapierPhysicsWorld::new();
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(0.018, 0.018, 0.02))
                        .at(PhysicsVec3::from_array(center.to_array())),
                )
                .unwrap();
            world.step(dt);
            let mut pose = Pose::new(true, None);
            pose.set_barrel(Mat4::IDENTITY, Some(Vec3::new(0.12, -0.12, -0.5)));
            pose.probe(&cam, Source::Local(Some(&world)), dt);
            assert!(pose.distance.is_none());
            pose.set_barrel(Mat4::IDENTITY, Some(Vec3::new(0.12, -0.12, -1.3)));
            let request = pose.probe(&cam, Source::Worker(None), dt).unwrap();
            let sample = request.sample(&world);
            pose.probe(&cam, Source::Worker(Some(sample)), dt);
            assert!(pose.blocks_aim() && pose.weight > 0.0);
            let depth = pose.distance.unwrap();
            assert!((depth - 1.08).abs() < 0.001);
            pose.probe(&cam, Source::Local(Some(&world)), dt);
            assert_eq!(pose.distance, Some(depth));
        }
    }

    #[test]
    fn oblique_barrel_keeps_the_full_ads_release_margin_at_a_jamb() {
        let mut world = RapierPhysicsWorld::new();
        let dt = 1.0 / 60.0;
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.1, 0.5, 0.02))
                    .at(PhysicsVec3::new(0.4, 1.0, -1.01)),
            )
            .unwrap();
        world.step(dt);
        let mut pose = Pose::new(true, None);
        pose.set_barrel(Mat4::IDENTITY, Some(Vec3::new(0.4, -0.1, -1.0)));
        for (retreat, blocked) in [(0.0, true), (0.059, true), (0.061, false)] {
            let eye = Vec3::Y + Vec3::Z * retreat;
            let cam = Camera::look_at(eye, eye - Vec3::Z, 75.0);
            pose.probe(&cam, Source::Local(Some(&world)), dt);
            assert_eq!(pose.blocks_aim(), blocked);
        }
    }

    #[test]
    fn long_barrel_blocks_ads_on_a_narrow_post_beyond_the_default_probe() {
        let mut world = RapierPhysicsWorld::new();
        let dt = 1.0 / 60.0;
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.02, 0.5, 0.02))
                    .at(PhysicsVec3::new(0.0, 1.0, -1.72)),
            )
            .unwrap();
        world.step(dt);
        let mut pose = Pose::new(true, None);
        pose.set_barrel(Mat4::IDENTITY, Some(Vec3::new(0.15, -0.1, -1.8)));
        for (retreat, blocked) in [(0.0, true), (0.12, true), (0.16, false)] {
            let eye = Vec3::Y + Vec3::Z * retreat;
            let cam = Camera::look_at(eye, eye - Vec3::Z, 75.0);
            pose.probe(&cam, Source::Local(Some(&world)), dt);
            assert_eq!(pose.blocks_aim(), blocked);
        }
    }

    #[test]
    fn projected_depth_tracks_a_rolled_weapon_and_pitched_camera() {
        let camera = Camera::look_at(Vec3::new(17.0, 3.0, -6.0), Vec3::new(18.0, 4.0, -6.4), 68.0);
        let cam_world = super::super::camera_world(&camera);
        let forward = (camera.target - camera.position).normalize();
        let item = cam_world
            * Mat4::from_rotation_translation(
                Quat::from_rotation_x(0.7) * Quat::from_rotation_z(-0.3),
                Vec3::NEG_Z * 0.5,
            );
        let bounds = [-0.05, -0.15, -0.8, 0.02, 0.12, 0.12];
        let mut depth = 0.0_f32;
        for x in [bounds[0], bounds[3]] {
            for y in [bounds[1], bounds[4]] {
                for z in [bounds[2], bounds[5]] {
                    let corner = item.transform_point3(Vec3::new(x, y, z));
                    depth = depth.max((corner - camera.position).dot(forward));
                }
            }
        }
        assert!((farthest_depth(bounds, cam_world, item) - depth).abs() < 1e-5);
    }

    #[test]
    fn depth_limit_fits_a_level_barrel_during_aim_release_and_eases_back() {
        let camera = camera();
        let cam_world = super::super::camera_world(&camera);
        let mut world = RapierPhysicsWorld::new();
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 0.1))
                    .at(PhysicsVec3::new(0.0, 1.0, -0.35)),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        let bounds = [-0.04, -0.15, -0.10, 0.04, 0.02, 0.68];
        let mut pose = Pose::new(true, Some(bounds));
        let sight = Vec3::ZERO;
        let grip = Vec3::new(0.025, -0.1, 0.05);
        let muzzle = Vec3::new(0.0, -0.06, 0.68);
        let item = cam_world
            * Mat4::from_rotation_translation(
                Quat::from_rotation_y(std::f32::consts::PI),
                Vec3::NEG_Z * 0.5,
            );
        let dt = 1.0 / 60.0;
        let update = |pose: &mut Pose, source, dt| {
            let ray = pose.probe(&camera, source, dt);
            (pose.apply(&camera, dt, 1.0, cam_world, item), ray)
        };
        assert_eq!(update(&mut pose, Source::Local(None), dt).0, item);
        let (fitted, _) = update(&mut pose, Source::Local(Some(&world)), dt);
        let depth = -fitted.transform_point3(muzzle).z;
        assert!((depth - (0.25 - WALL_MARGIN)).abs() < 1e-5);
        let view = camera.view_proj(16.0 / 9.0);
        for point in [sight, grip, muzzle] {
            let before = view.project_point3(item.transform_point3(point));
            let after = view.project_point3(fitted.transform_point3(point));
            assert!((0.0..1.0).contains(&after.z));
            assert!(before.truncate().abs_diff_eq(after.truncate(), 1e-5));
        }
        assert_eq!(update(&mut pose, Source::Worker(None), 0.0).0, fitted);
        let mut worker = Pose::new(true, Some(bounds));
        let request = update(&mut worker, Source::Worker(None), dt).1.unwrap();
        let answer = request.sample(&world);
        let from_worker = update(&mut worker, Source::Worker(Some(answer)), dt).0;
        assert_eq!(from_worker, fitted);
        let retreat = update(&mut pose, Source::Local(None), dt).0;
        assert!(item.w_axis.z < retreat.w_axis.z && retreat.w_axis.z < fitted.w_axis.z);
        for _ in 0..60 {
            update(&mut pose, Source::Local(None), dt);
        }
        assert_eq!(update(&mut pose, Source::Local(None), dt).0, item);
        worker.reset();
        assert_eq!(update(&mut worker, Source::Worker(None), dt).0, item);
    }

    #[test]
    fn wall_blocks_aim_on_contact_and_holds_it_through_bob_and_pause() {
        let camera = camera();
        let ray = Ray::from_camera(&camera).unwrap();
        let mut pose = Pose::new(true, None);
        let sample = |d| {
            Source::Worker(Some(Sample {
                ray,
                distance: Some(d),
                at: Instant::now(),
            }))
        };
        let dt = 1.0 / 144.0;
        pose.probe(&camera, sample(1.02), dt);
        assert!(!pose.blocks_aim());
        pose.probe(&camera, sample(0.99), dt);
        assert!(pose.blocks_aim());
        pose.probe(&camera, sample(1.02), dt);
        assert!(pose.blocks_aim());
        pose.probe(&camera, Source::Worker(None), 0.0);
        assert!(pose.blocks_aim());
        pose.probe(&camera, sample(1.06), dt);
        assert!(!pose.blocks_aim());
        pose.probe(&camera, sample(0.4), dt);
        assert!(pose.blocks_aim());
        pose.reset();
        assert!(!pose.blocks_aim());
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
        let mut pose = Pose::new(true, None);
        let outgoing = pose.probe(&camera, Source::Worker(Some(sample)), 0.10);
        assert_eq!(pose.distance, Some(0.5));
        assert!(outgoing.is_some());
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
        assert!(pose.probe(&down, Source::Worker(None), 0.1).is_none());
        let closer = Ray {
            origin: ray.origin + 0.1 * ray.direction,
            ..ray
        };
        assert!((sample.distance_for(closer).unwrap() - 0.4).abs() < 1e-5);
    }
}
