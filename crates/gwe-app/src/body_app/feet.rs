//! Visual-only support queries and leg IK. Physics ownership stays on the
//! movement thread in MT6. The renderer receives only the two support samples.

use glam::{Quat, Vec3};
use gwe_anim::{compute_global_matrices, LocalPose};
use gwe_physics::{BodyId, BodyKind, PhysicsWorld, Vec3 as V};

use super::{gait::body_model_matrix, mask::dominant_bone, BodyInput, BodyModel, Gait};

const MAX_DROP: f32 = 0.145;
const MAX_STEP: f32 = 0.24;
const PROBE_HEIGHT: f32 = MAX_STEP + 0.04;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Surface {
    height: f32,
    normal: Vec3,
    platform: Option<Platform>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Platform {
    id: Option<BodyId>,
    position: Vec3,
    rotation: Quat,
    point: Vec3,
    plane_normal: Vec3,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FootProbes {
    ankles: [Vec3; 2],
    reach: f32,
    pub(super) sole_probes: bool,
}

impl FootProbes {
    fn positions(self, phase: f32) -> [Vec3; 2] {
        let travel = Vec3::Z * (self.reach * phase.cos());
        [self.ankles[0] + travel, self.ankles[1] - travel]
    }
}

#[derive(Default)]
pub(crate) struct ProbeCache {
    last: Option<([Vec3; 2], [Option<Surface>; 2], bool)>,
    age: f32,
}

impl ProbeCache {
    pub(crate) fn sample(
        &mut self,
        world: &dyn PhysicsWorld,
        probes: FootProbes,
        input: &mut BodyInput,
        dt: f32,
    ) {
        input.support = [None; 2];
        if !input.grounded || !dt.is_finite() || dt <= 0.0 {
            self.last = None;
            return;
        }
        let model = body_model_matrix(input.feet, input.yaw);
        let phase = input.gait_cycles.fract() as f32 * std::f32::consts::TAU;
        let points = probes
            .positions(phase)
            .map(|p| model.transform_point3(Vec3::new(p.x, PROBE_HEIGHT, p.z)));
        self.age += dt;
        if let Some((prev, planes, sole_probes)) = self.last {
            // Periodic refresh still detects support changes under an idle actor.
            if sole_probes == probes.sole_probes
                && self.age < 0.1
                && (0..2).all(|i| prev[i].distance_squared(points[i]) < 1e-6)
            {
                input.support = planes;
                return;
            }
        }
        let _zone = gwe_profiler::zone!("body/probe");
        let cast = |p: Vec3| {
            let hit = world.cast_ray_world(V::new(p.x, p.y, p.z), -V::Y, PROBE_HEIGHT + MAX_STEP);
            let height = PROBE_HEIGHT - hit.distance;
            if !hit.hit || hit.character.is_some() || !height.is_finite() || height.abs() > MAX_STEP
            {
                return None;
            }
            let n = Vec3::from_array(hit.normal.to_array()).try_normalize()?;
            if n.y < 0.70 {
                return None;
            }
            // Transform by the transpose of the yaw rotation. Limit sole
            // tilt to ~25 degrees even at the edge of a walkable slope.
            let local = Vec3::new(
                model.x_axis.truncate().dot(n),
                n.y,
                model.z_axis.truncate().dot(n),
            );
            let normal = Vec3::new(
                local.x,
                local.y.max(2.15 * local.with_y(0.0).length()),
                local.z,
            )
            .normalize();
            let platform = match hit.body {
                Some(id)
                    if matches!(
                        world.body_kind(id),
                        Some(BodyKind::Kinematic | BodyKind::Dynamic)
                    ) =>
                {
                    let pose = world.body_transform(id)?;
                    let position = Vec3::from_array(pose.position.to_array());
                    let rotation = Quat::from_array(pose.rotation.to_array());
                    let point = Vec3::from_array(hit.point.to_array());
                    if !position.is_finite() || !rotation.is_normalized() || !point.is_finite() {
                        return None;
                    }
                    Some(Platform {
                        id: Some(id),
                        position,
                        rotation,
                        point,
                        plane_normal: n,
                    })
                }
                // Inclined terrain has a fixed world frame, including mesh
                // hits without a body handle. Ignore flat-ground normal noise.
                _ if probes.sole_probes || n.y < 0.999 => {
                    let point = Vec3::from_array(hit.point.to_array());
                    point.is_finite().then_some(Platform {
                        id: None,
                        position: Vec3::ZERO,
                        rotation: Quat::IDENTITY,
                        point,
                        plane_normal: n,
                    })
                }
                _ => None,
            };
            Some(Surface {
                height,
                normal,
                platform,
            })
        };
        let longitudinal = model.z_axis.truncate() * 0.09;
        input.support = points.map(|p| {
            let center = cast(p);
            if !probes.sole_probes {
                return center;
            }
            select_sole_support(center, cast(p - longitudinal), cast(p + longitudinal), p)
        });
        self.age = 0.0;
        // An idle player's probes can stand still while the deck moves.
        self.last = (!input
            .support
            .iter()
            .flatten()
            .any(|s| s.platform.and_then(|p| p.id).is_some()))
        .then_some((points, input.support, probes.sole_probes));
    }
}

/// Bridge a small seam only when both ends saw the same support plane.
fn select_sole_support(
    center: Option<Surface>,
    heel: Option<Surface>,
    toe: Option<Surface>,
    probe: Vec3,
) -> Option<Surface> {
    let Some((mut heel, toe)) = heel.zip(toe) else {
        return center;
    };
    let Some((a, b)) = heel.platform.zip(toe.platform) else {
        return center;
    };
    if a.id != b.id
        || a.plane_normal.dot(b.plane_normal) < 0.97
        || a.plane_normal.dot(b.point - a.point).abs() > 0.025
    {
        return center;
    }
    if let Some(center) = center {
        let Some(c) = center.platform else {
            return Some(center);
        };
        if c.id != a.id
            || c.plane_normal.dot(a.plane_normal) < 0.97
            || a.plane_normal.dot(c.point - a.point).abs() > 0.025
        {
            return Some(center);
        }
    }
    heel.height = (heel.height + toe.height) * 0.5;
    heel.normal = (heel.normal + toe.normal).normalize();
    heel.platform = Some(Platform {
        point: probe.with_y((a.point.y + b.point.y) * 0.5),
        plane_normal: (a.plane_normal + b.plane_normal).normalize(),
        ..a
    });
    Some(heel)
}

pub(super) fn raise_for_snow(
    support: &mut [Option<Surface>; 2],
    snow: &gwe_render::snow_tracks::SnowTracks,
) {
    for s in support.iter_mut().flatten() {
        let Some(p) = s.platform.as_mut().filter(|p| p.id.is_none()) else {
            continue;
        };
        let depth = snow.footing(p.point.to_array()).depth_cm;
        // A boot compresses the accumulation. Limit lift relative to physics
        // so deep snow cannot push the knee outside the IK correction range.
        let lift = (depth * 0.004).clamp(0.0, 0.06);
        s.height += lift;
        p.point.y += lift;
    }
}

// The point and orientation are captured once, in the support's frame.
// Resolve them in the interpolated player's frame each render, even when
// several presents share a single MT6 world snapshot.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Lock {
    id: Option<BodyId>,
    local_contact: Vec3,
    local_ankle: Vec3,
    local_rotation: Quat,
    ankle: Vec3,
    rotation: Quat,
}

impl Lock {
    fn track(
        previous: Option<Self>,
        platform: Platform,
        input: &BodyInput,
        normal: Vec3,
        sole_height: f32,
    ) -> (Self, f32, bool) {
        let model = Quat::from_rotation_y(input.yaw + std::f32::consts::PI);
        let to_model = model.inverse() * platform.rotation;
        let reference = platform.point + Vec3::Y * (sole_height / normal.y);
        let flat = Quat::from_rotation_arc(Vec3::Y, normal);
        if let Some(mut lock) = previous.filter(|l| l.id == platform.id) {
            let world = platform.position + platform.rotation * lock.local_ankle;
            let correction = world.distance(reference);
            let rotation = (to_model * lock.local_rotation).normalize();
            // Adjacent ledges can share a body (or the static world). Test
            // the planted point against the raw plane before limiting boot tilt.
            let planted = platform.position + platform.rotation * lock.local_contact;
            let gap = (planted - platform.point).dot(platform.plane_normal).abs();
            // Replant instead of stretching the leg across a teleport,
            // twisting the boot >45 degrees or exceeding the sole tilt limit.
            if gap <= 0.025
                && correction <= 0.18
                && rotation.dot(flat).abs() >= 0.924
                && (rotation * Vec3::Y).y >= 0.906
            {
                lock.ankle = model.inverse() * (world - input.feet);
                lock.rotation = rotation;
                return (lock, correction, false);
            }
        }
        let lock = Self {
            id: platform.id,
            local_contact: platform.rotation.inverse() * (platform.point - platform.position),
            local_ankle: platform.rotation.inverse() * (reference - platform.position),
            local_rotation: to_model.inverse() * flat,
            ankle: model.inverse() * (reference - input.feet),
            rotation: flat,
        };
        (lock, 0.0, true)
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Contact {
    surface: Option<Surface>,
    weight: f32,
    lock: Option<Lock>,
}

impl Contact {
    fn update(&mut self, hit: Option<Surface>, dt: f32) {
        let k = 1.0 - (-32.0 * dt).exp();
        let target = if hit.is_some() { 1.0 } else { 0.0 };
        self.weight += (target - self.weight) * k;
        if (self.weight - target).abs() < 0.001 {
            self.weight = target;
        }
        if let (Some(s), Some(hit)) = (&mut self.surface, hit) {
            let d = hit.height - s.height;
            if d.abs() > 0.0005 {
                s.height += if d.abs() < 0.001 { d } else { d * k };
            }
            if s.normal.distance_squared(hit.normal) > 1e-6 {
                s.normal = s.normal.lerp(hit.normal, k).normalize();
            }
        } else if hit.is_some() || self.weight == 0.0 {
            self.surface = hit;
        }
    }
}

struct Leg {
    joints: [usize; 3],
    ankle: Vec3,
    lengths: [f32; 2],
    bind_rotations: [Quat; 3],
    bind_directions: [Vec3; 2],
}

impl Leg {
    fn new(model: &BodyModel, joints: [usize; 3], toe: &str) -> Option<Self> {
        let sk = &model.skeleton;
        let [hip, knee, foot] = joints;
        if sk.parent(foot) != Some(knee) || sk.parent(knee) != Some(hip) {
            return None;
        }
        let lengths = [knee, foot].map(|i| sk.bind_local_translation(i).length());
        if !lengths.iter().all(|l| (0.10..=0.85).contains(l)) {
            return None;
        }
        // Calibrate the sole once for the actual outfit, including its toes.
        let toe = sk.find_bone(toe);
        let sole = model
            .mesh
            .vertices
            .iter()
            .filter(|v| {
                let bone = dominant_bone(v);
                bone == foot || Some(bone) == toe
            })
            .map(|v| v.position[1])
            .reduce(f32::min)?;
        let mut ankle = sk.bind_global(foot).w_axis.truncate();
        ankle.y -= sole;
        let bind = joints.map(|i| sk.bind_global(i));
        let [hip0, knee0, ankle0] = bind.map(|m| m.w_axis.truncate());
        (ankle.is_finite() && (0.01..=0.30).contains(&ankle.y)).then_some(Self {
            joints,
            ankle,
            lengths,
            bind_rotations: bind.map(|m| Quat::from_mat4(&m).normalize()),
            bind_directions: [
                (knee0 - hip0).try_normalize()?,
                (ankle0 - knee0).try_normalize()?,
            ],
        })
    }

    fn max_length(&self) -> f32 {
        // Keep a small bend, including on the trailing leg.
        (self.lengths[0] + self.lengths[1]) * 0.998
    }

    fn drop_needed(&self, to_foot: Vec3) -> f32 {
        let horizontal_sq = to_foot.with_y(0.0).length_squared();
        let vertical = (self.max_length().powi(2) - horizontal_sq).max(0.0).sqrt();
        (-to_foot.y - vertical).clamp(0.0, MAX_DROP)
    }

    fn solve(
        &self,
        model: &BodyModel,
        pose: &mut LocalPose,
        to_foot: Vec3,
        rotation: Quat,
        weight: f32,
    ) {
        let upper = self.joints[0];
        let [a, b] = self.lengths;
        let Some(dir) = to_foot.try_normalize() else {
            return;
        };
        // Clamp knee flexion at 120 degrees. A positive forward pole keeps
        // nearly straight knees from flipping when crossing a step edge.
        let min_length = (a * a + b * b - a * b).sqrt();
        let length = to_foot.length().clamp(min_length, self.max_length());
        let Some(pole) = (Vec3::Z - dir * dir.z).try_normalize() else {
            return;
        };
        let along = (a * a + length * length - b * b) / (2.0 * length);
        let knee = dir * along + pole * (a * a - along * along).max(0.0).sqrt();
        let shin = dir * length - knee;
        // Rotate the bind directions in model space, preserving the OGF
        // bones' axial twist. Only rotations change, never bone lengths.
        let sk = &model.skeleton;
        let [up0, low0, foot0] = self.bind_rotations;
        let up = Quat::from_rotation_arc(self.bind_directions[0], knee.normalize()) * up0;
        let low = Quat::from_rotation_arc(self.bind_directions[1], shin.normalize()) * low0;
        let end = rotation * foot0;
        let parent = sk.parent(upper).map_or(Quat::IDENTITY, |i| {
            Quat::from_mat4(&model.globals[i]).normalize()
        });
        let solved = [
            parent.inverse() * up,
            up.inverse() * low,
            low.inverse() * end,
        ];
        for (i, q) in self.joints.into_iter().zip(solved) {
            let bone = &mut pose.bones[i];
            bone.rotation = bone.rotation.slerp(q.normalize(), weight).normalize();
        }
    }
}

#[derive(Default)]
pub(super) struct Feet {
    legs: Option<[Leg; 2]>,
    contacts: [Contact; 2],
    previous: Option<Vec3>,
    dirty: bool,
    supported: [u64; 2],
    airborne: u64,
    uneven: u64,
    max_drop: f32,
    locked: [u64; 2],
    relocks: u64,
    max_lock: f32,
    max_slip: f32,
    slip_samples: u64,
}

impl Feet {
    pub(super) fn new(model: &BodyModel) -> Self {
        let r = &model.rig;
        let legs = || {
            Some([
                Leg::new(
                    model,
                    [r.l_thigh?.index, r.l_calf?.index, r.l_foot?.index],
                    "bip01_l_toe0",
                )?,
                Leg::new(
                    model,
                    [r.r_thigh?.index, r.r_calf?.index, r.r_foot?.index],
                    "bip01_r_toe0",
                )?,
            ])
        };
        Self {
            legs: legs(),
            ..Default::default()
        }
    }

    pub(super) fn probes(&self, gait: &Gait) -> Option<FootProbes> {
        let legs = self.legs.as_ref()?;
        Some(FootProbes {
            ankles: [legs[0].ankle, legs[1].ankle],
            reach: gait.amplitude() * (0.27 - 0.09 * gait.crouch_weight()),
            sole_probes: false,
        })
    }

    pub(super) fn reset(&mut self) {
        self.dirty |= self.contacts.iter().any(|c| c.weight > 0.0);
        self.contacts = [Contact::default(); 2];
        self.previous = None;
    }

    pub(super) fn pause(&mut self) {
        for c in &mut self.contacts {
            self.dirty |= c.lock.take().is_some();
        }
    }

    pub(super) fn update(&mut self, input: &BodyInput, dt: f32) -> bool {
        let old = self.contacts;
        if dt > 0.25
            || self
                .previous
                .is_some_and(|p| p.distance_squared(input.feet) > 1.0)
        {
            self.reset();
        }
        let Some(legs) = &self.legs else { return false };
        self.previous = Some(input.feet);
        if !input.grounded {
            self.airborne += 1;
        }
        for (i, c) in self.contacts.iter_mut().enumerate() {
            let mut hit = if input.grounded {
                input.support[i]
            } else {
                None
            };
            self.supported[i] += u64::from(hit.is_some());
            let old_lock = c.lock.take();
            if let Some(s) = &mut hit {
                if let Some(p) = s.platform.take().filter(|_| {
                    // Both boots plant on a stopped phase, even during the
                    // stride's visual fade. Only the advancing foot lifts.
                    !input.advancing || (input.gait_cycles.fract() < 0.5) == (i == 0)
                }) {
                    let (lock, correction, acquired) =
                        Lock::track(old_lock, p, input, s.normal, legs[i].ankle.y);
                    self.relocks += u64::from(acquired && self.locked[i] > 0);
                    self.locked[i] += 1;
                    self.max_lock = self.max_lock.max(correction);
                    c.lock = Some(lock);
                }
            }
            c.update(hit, dt.min(0.1));
        }
        if let [Some(a), Some(b)] = input.support {
            self.uneven += u64::from((a.height - b.height).abs() > 0.01);
        }
        std::mem::take(&mut self.dirty) || self.contacts != old
    }

    pub(super) fn apply(&mut self, gait: &Gait, model: &mut BodyModel, pose: &mut LocalPose) {
        if self.contacts.iter().all(|c| c.weight == 0.0) {
            return;
        }
        let Some(probes) = self.probes(gait) else {
            return;
        };
        let Some(legs) = &self.legs else { return };
        compute_global_matrices(&model.skeleton, pose, &mut model.globals);
        let mut targets = [None; 2];
        let mut drop = 0.0f32;
        let sin = gait.phase().sin();
        for (i, mut target) in probes.positions(gait.phase()).into_iter().enumerate() {
            let Some(s) = self.contacts[i].surface else {
                continue;
            };
            // Left foot lands at cycle 0, right at 0.5. Lift only the
            // advancing boot, with zero vertical speed at takeoff and contact.
            let swing = [-sin, sin][i].max(0.0).powi(2) * gait.amplitude();
            let normal = s.normal.lerp(Vec3::Y, swing).normalize();
            target.y = s.height + target.y / normal.y + 0.17 * swing;
            let hip = model.globals[legs[i].joints[0]].w_axis.truncate();
            let (ankle, rotation) = match self.contacts[i].lock {
                Some(lock) => (lock.ankle, lock.rotation),
                None => (target, Quat::from_rotation_arc(Vec3::Y, normal)),
            };
            let offset = ankle - hip;
            drop = drop.max(legs[i].drop_needed(offset) * self.contacts[i].weight);
            targets[i] = Some((offset, rotation));
        }
        if let Some(pelvis) = model.rig.pelvis {
            pose.bones[pelvis.index].translation -= pelvis.y * drop;
            self.max_drop = self.max_drop.max(drop);
        } else {
            drop = 0.0;
        }
        for (i, target) in targets.into_iter().enumerate() {
            if let Some((offset, rotation)) = target {
                legs[i].solve(
                    model,
                    pose,
                    offset + Vec3::Y * drop,
                    rotation,
                    self.contacts[i].weight,
                );
            }
        }
    }

    pub(super) fn measure_slip(&mut self, model: &BodyModel) {
        let Some(legs) = &self.legs else { return };
        for (leg, c) in legs.iter().zip(&self.contacts) {
            if let Some(lock) = c.lock.filter(|_| c.weight == 1.0) {
                let foot = leg.joints[2];
                let ankle = (model.palette[foot] * model.skeleton.bind_global(foot))
                    .w_axis
                    .truncate();
                self.max_slip = self.max_slip.max(ankle.distance(lock.ankle));
                self.slip_samples += 1;
            }
        }
    }

    pub(super) fn report(&self) {
        println!(
            "body feet: rig={} supported_l={} supported_r={} uneven={} air={} max_drop_mm={:.1} locked_l={} locked_r={} relocks={} max_lock_mm={:.2} max_slip_mm={:.3} slip_samples={}",
            self.legs.is_some(),
            self.supported[0],
            self.supported[1],
            self.uneven,
            self.airborne,
            self.max_drop * 1000.0,
            self.locked[0],
            self.locked[1],
            self.relocks,
            self.max_lock * 1000.0,
            self.max_slip * 1000.0,
            self.slip_samples
        );
    }
}

#[cfg(test)]
mod sole_probe_tests {
    use super::*;

    fn support(point: Vec3, normal: Vec3) -> Surface {
        Surface {
            height: point.y,
            normal,
            platform: Some(Platform {
                id: None,
                position: Vec3::ZERO,
                rotation: Quat::IDENTITY,
                point,
                plane_normal: normal,
            }),
        }
    }

    #[test]
    fn sole_bridges_seam_on_slope_but_rejects_split_step() {
        let normal = Vec3::new(0.0, 1.0, -0.3).normalize();
        let heel = support(Vec3::new(0.0, -0.027, -0.09), normal);
        let toe = support(Vec3::new(0.0, 0.027, 0.09), normal);
        let probe = Vec3::Y * PROBE_HEIGHT;
        let seam = select_sole_support(None, Some(heel), Some(toe), probe).unwrap();
        assert_eq!(seam.height, 0.0);
        assert!(seam.normal.distance(normal) < 1e-6);
        assert_eq!(seam.platform.unwrap().point, Vec3::ZERO);

        let heel = support(Vec3::new(0.0, 0.0, -0.09), Vec3::Y);
        let toe = support(Vec3::new(0.0, 0.16, 0.09), Vec3::Y);
        assert_eq!(select_sole_support(None, Some(heel), Some(toe), probe), None);
        assert_eq!(
            select_sole_support(Some(heel), Some(heel), Some(toe), probe),
            Some(heel)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body_app::{
        tests::{idle_input, real_root},
        BodyApp, MaskPreset,
    };
    use gwe_physics::{BodyDesc, CharacterControllerDesc, ColliderShape, Quat as Q, Transform};
    use gwe_physics_rapier::RapierPhysicsWorld;

    const DT: f32 = 1.0 / 60.0;

    fn sample(world: &RapierPhysicsWorld, input: &mut BodyInput) {
        let probes = FootProbes {
            ankles: [Vec3::new(-0.15, 0.12, 0.0), Vec3::new(0.15, 0.12, 0.0)],
            reach: 0.25,
            sole_probes: false,
        };
        ProbeCache::default().sample(world, probes, input, DT);
    }

    #[test]
    fn rapier_step_under_leading_boot_swaps_at_half_cycle_and_releases_in_air() {
        let mut world = RapierPhysicsWorld::with_gravity(-V::Y * 9.81);
        for (z, h) in [(-0.5, 0.16), (0.5, 0.0)] {
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(1.0, 0.5, 0.5)).at(V::new(
                        0.,
                        h - 0.5,
                        z,
                    )),
                )
                .unwrap();
        }
        world.step(DT);
        let mut input = BodyInput {
            feet: Vec3::ZERO,
            yaw: 0.,
            ..idle_input()
        };
        for (phase, front) in [(0.0, 0), (0.5, 1)] {
            input.gait_cycles = phase;
            sample(&world, &mut input);
            assert!((input.support[front].unwrap().height - 0.16).abs() < 1e-4);
            assert!(input.support[1 - front].unwrap().height.abs() < 1e-4);
        }
        input.grounded = false;
        sample(&world, &mut input);
        assert_eq!(input.support, [None; 2]);
        input.grounded = true;
        input.feet.y = 0.50;
        sample(&world, &mut input);
        assert_eq!(input.support, [None; 2]);
    }

    #[test]
    fn rapier_cross_slope_is_in_model_space_and_tilt_is_limited() {
        let mut world = RapierPhysicsWorld::with_gravity(-V::Y * 9.81);
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(2., 0.1, 2.))
                    .at(V::new(0., -0.1, 0.))
                    .with_rotation(gwe_physics::Quat::from_rotation_z(0.60)),
            )
            .unwrap();
        world.step(DT);
        let mut input = BodyInput {
            feet: Vec3::ZERO,
            yaw: 0.,
            ..idle_input()
        };
        sample(&world, &mut input);
        let [l, r] = input.support.map(Option::unwrap);
        assert!(l.height - r.height > 0.18);
        assert!((0.40..0.43).contains(&l.normal.x));
        assert!(l.normal.y > 0.90);
        input.yaw = std::f32::consts::PI;
        sample(&world, &mut input);
        assert!(input.support[0].unwrap().normal.x < -0.40);
    }

    #[test]
    fn stance_ankle_stays_in_world_space_while_walking_uphill() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(2., 0.1, 2.))
                    .at(V::new(0., -0.1, 0.))
                    .with_rotation(Q::from_rotation_x(0.25)),
            )
            .unwrap();
        world.step(DT);
        let mut input = BodyInput {
            feet: Vec3::ZERO,
            yaw: 0.,
            gait_cycles: 0.,
            advancing: true,
            ..idle_input()
        };
        let mut previous = None;
        for tick in 0..=4 {
            input.gait_cycles = tick as f64 * 0.02;
            input.feet = Vec3::new(0., 0.25_f32.tan(), -1.) * (tick as f32 * 0.03);
            sample(&world, &mut input);
            let surface = input.support[0].unwrap();
            let frame = surface.platform.unwrap();
            assert!(frame.id.is_none());
            let (lock, _, acquired) = Lock::track(previous, frame, &input, surface.normal, 0.12);
            assert_eq!(acquired, tick == 0);
            let world_ankle = body_model_matrix(input.feet, input.yaw).transform_point3(lock.ankle);
            assert!(world_ankle.distance(lock.local_ankle) < 1e-5);
            previous = Some(lock);
        }
    }

    #[test]
    fn stance_replants_across_a_ledge_but_tracks_a_continuous_steep_plane() {
        let input = idle_input();
        let mut frame = Platform {
            id: None,
            position: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            point: input.feet,
            plane_normal: Vec3::new(0.6, 0.8, 0.0),
        };
        let normal = Vec3::new(1.0, 2.15, 0.0).normalize();
        let (first, _, _) = Lock::track(None, frame, &input, normal, 0.12);
        frame.point += Vec3::new(0.12, -0.09, 0.0);
        let (held, _, acquired) = Lock::track(Some(first), frame, &input, normal, 0.12);
        assert!(!acquired);
        frame.point.y += 0.08;
        let (_, _, acquired) = Lock::track(Some(held), frame, &input, normal, 0.12);
        assert!(acquired);
    }

    fn deck() -> BodyDesc {
        BodyDesc::kinematic(ColliderShape::cuboid(1.0, 0.1, 1.0)).at(V::new(0.0, -0.1, 0.0))
    }

    #[test]
    fn rapier_platform_lock_survives_mt6_snapshot_replacement_and_follows_the_deck() {
        for kind in [BodyKind::Kinematic, BodyKind::Dynamic] {
            let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
            let player = world
                .create_character(&CharacterControllerDesc::human(V::Y))
                .unwrap();
            let id = world.add_body(&BodyDesc { kind, ..deck() }).unwrap();
            world.step(DT);
            let state = world.character_resume_state(player).unwrap();
            let mut input = BodyInput {
                feet: Vec3::ZERO,
                yaw: 0.0,
                ..idle_input()
            };
            let probes = FootProbes {
                ankles: [Vec3::new(-0.15, 0.12, 0.0), Vec3::new(0.15, 0.12, 0.0)],
                reach: 0.0,
                sole_probes: false,
            };
            let mut cache = ProbeCache::default();
            let mut previous = None;
            let model = body_model_matrix(input.feet, input.yaw);
            for tick in 0..=30 {
                let t = tick as f32 / 30.0;
                let pose = Transform::new(
                    V::new(0.06 * t, -0.1 + 0.02 * t, 0.0),
                    Q::from_rotation_y(0.2 * t),
                );
                if kind == BodyKind::Kinematic {
                    world.set_body_next_kinematic_transform(id, pose).unwrap();
                } else {
                    world.set_body_transform(id, pose).unwrap();
                }
                world.step(DT);
                // Alternate authoritative and snapshot rays on an idle actor.
                if tick % 2 == 0 {
                    cache.sample(&world, probes, &mut input, DT);
                } else {
                    let (local, _, _) = world
                        .character_scene(player)
                        .unwrap()
                        .into_queries(&state)
                        .unwrap();
                    cache.sample(&local, probes, &mut input, DT);
                }
                let s = input.support[0].unwrap();
                let p = s.platform.unwrap();
                assert_eq!(p.id, Some(id));
                let (lock, _, acquired) =
                    Lock::track(previous, p, &input, s.normal, probes.ankles[0].y);
                assert_eq!(acquired, tick == 0);
                let rotation = Quat::from_rotation_y(0.2 * t);
                let expected = Vec3::from_array(pose.position.to_array())
                    + rotation * Vec3::new(0.15, 0.22, 0.0);
                assert!(model.transform_point3(lock.ankle).distance(expected) < 1e-5);
                assert!(lock.rotation.dot(rotation).abs() > 0.99999);
                previous = Some(lock);
            }
            world.remove_body(id).unwrap();
            world.step(DT);
            cache.sample(&world, probes, &mut input, DT);
            assert_eq!(input.support, [None; 2]);
        }
    }

    #[test]
    fn real_ogf_ankles_and_boot_axes_stay_in_the_platform_frame() {
        let Some(root) = real_root() else { return };
        let mut app = BodyApp::load(root, None, MaskPreset::Lower, false).unwrap();
        let mut input = BodyInput {
            feet: Vec3::ZERO,
            ..idle_input()
        };
        let mut world = RapierPhysicsWorld::with_gravity(-V::Y * 9.81);
        let id = world.add_body(&deck()).unwrap();
        world.step(DT);
        for _ in 0..30 {
            app.step_gait(input, DT, Some(&world));
        }
        let legs = app.feet.legs.as_ref().unwrap();
        let initial = body_model_matrix(input.feet, input.yaw);
        let anchors = legs
            .each_ref()
            .map(|l| initial.transform_point3(l.ankle) + Vec3::Y * 0.1);
        for tick in 1..=90 {
            let t = (tick as f32 * 0.05).sin();
            let pose = Transform::new(
                V::new(0.06 * t, -0.1 + 0.02 * t, 0.0),
                Q::from_rotation_y(0.2 * t),
            );
            world.set_body_next_kinematic_transform(id, pose).unwrap();
            world.step(DT);
            input.feet.x = -0.01 * t;
            // Measured horizontal speed includes the platform, even through
            // a direction change. The confirmed gait phase stays still.
            input.speed = (0.16 * (tick as f32 * 0.05).cos()).abs();
            input.yaw = 0.4 + 0.1 * t;
            app.step_gait(input, DT, Some(&world));
            let model = body_model_matrix(input.feet, input.yaw);
            let rotation = Quat::from_rotation_y(0.2 * t);
            for (leg, anchor) in app.feet.legs.as_ref().unwrap().iter().zip(anchors) {
                let foot = leg.joints[2];
                let boot = model * app.model.palette[foot];
                let ankle = (boot * app.model.skeleton.bind_global(foot))
                    .w_axis
                    .truncate();
                let expected = Vec3::from_array(pose.position.to_array()) + rotation * anchor;
                assert!(
                    ankle.distance(expected) < 0.003,
                    "{ankle:?} != {expected:?}"
                );
                let forward = rotation * initial.transform_vector3(Vec3::Z);
                assert!(boot.transform_vector3(Vec3::Z).distance(forward) < 0.001);
            }
        }
        assert_eq!(app.feet.locked, [120, 120]);
        assert_eq!(app.gait.amplitude(), 0.0);
        assert_eq!(app.feet.relocks, 0);
        assert!(app.feet.max_lock > 0.03);
        assert!(app.feet.slip_samples >= 180 && app.feet.max_slip < 0.003);

        // A replaced deck, large deck jump, swing, pause and loss of ground
        // must never transport an old anchor into the next stance.
        world.remove_body(id).unwrap();
        let next = world.add_body(&deck()).unwrap();
        world.step(DT);
        app.step_gait(input, DT, Some(&world));
        assert_eq!(app.feet.relocks, 2);
        assert!(app
            .feet
            .contacts
            .iter()
            .all(|c| c.lock.unwrap().id == Some(next)));
        world
            .set_body_transform(next, Transform::new(V::new(0.5, -0.1, 0.0), Q::IDENTITY))
            .unwrap();
        world.step(DT);
        app.step_gait(input, DT, Some(&world));
        assert_eq!(app.feet.relocks, 4);
        input.speed = 1.5;
        input.advancing = true;
        for (phase, stance) in [(0.25, 0), (0.75, 1)] {
            input.gait_cycles = phase;
            app.step_gait(input, DT, Some(&world));
            assert!(app.feet.contacts[stance].lock.is_some());
            assert!(app.feet.contacts[1 - stance].lock.is_none());
        }
        // Braking: velocity and smoothed amplitude persist after progress
        // stops. The free boot must plant immediately and remain planted.
        input.advancing = false;
        for i in 0..30 {
            input.speed = 1.5 * (1.0 - i as f32 / 30.0);
            app.step_gait(input, DT, Some(&world));
            assert!(app.feet.contacts.iter().all(|c| c.lock.is_some()));
        }
        // Even a very slow confirmed stride should lift the correct boot.
        input.advancing = true;
        input.gait_cycles = 0.80;
        input.speed = 0.01;
        for _ in 0..3 {
            app.step_gait(input, DT, Some(&world));
            assert!(app.feet.contacts[0].lock.is_none());
            assert!(app.feet.contacts[1].lock.is_some());
        }
        assert!(!app.step_gait(input, 0.0, Some(&world)));
        assert!(app.feet.contacts.iter().all(|c| c.lock.is_none()));
        app.step_gait(input, DT, Some(&world));
        assert!(app.feet.contacts[1].lock.is_some());
        input.grounded = false;
        app.step_gait(input, DT, Some(&world));
        assert!(app.feet.contacts.iter().all(|c| c.lock.is_none()));
        input.grounded = true;
        app.step_gait(input, DT, Some(&world));
        assert!(app.feet.contacts[1].lock.is_some());
        assert!(!app.step_gait(input, f32::NAN, Some(&world)));
        assert!(app.feet.contacts.iter().all(|c| c.lock.is_none()));
        app.step_gait(input, DT, Some(&world));
        assert!(app.feet.contacts[1].lock.is_some());
        app.set_visible(false);
        assert!(app.foot_probes().is_none());
        assert!(app.feet.contacts.iter().all(|c| c.lock.is_none()));
    }

    #[test]
    fn static_floor_keeps_the_idle_pose_and_probe_cache() {
        let Some(root) = real_root() else { return };
        let mut app = BodyApp::load(root, None, MaskPreset::Lower, false).unwrap();
        let mut world = RapierPhysicsWorld::with_gravity(-V::Y * 9.81);
        world
            .add_body(&BodyDesc {
                kind: BodyKind::Static,
                ..deck()
            })
            .unwrap();
        world.step(DT);
        let input = BodyInput {
            feet: Vec3::ZERO,
            ..idle_input()
        };
        for _ in 0..30 {
            app.step_gait(input, DT, Some(&world));
        }
        assert!(app.probes.last.is_some());
        assert_eq!(app.feet.locked, [0, 0]);
        assert_eq!(app.feet.slip_samples, 0);
        // A refresh may be due on one frame, never two successive frames.
        for _ in 0..2 {
            assert!(!app.step_gait(input, DT, Some(&world)));
            if app.probes.age > 0.0 {
                return;
            }
        }
        panic!("static probes were refreshed every frame");
    }

    #[test]
    fn support_loss_fades_and_settles_at_different_frame_rates() {
        let mut weights = vec![];
        for hz in [30, 60, 120] {
            let mut c = Contact::default();
            let surface = Some(Surface {
                height: 0.1,
                platform: None,
                normal: Vec3::Y,
            });
            let dt = 1.0 / hz as f32;
            for _ in 0..hz {
                c.update(surface, dt);
            }
            assert_eq!(c.weight, 1.0);
            for _ in 0..hz / 30 {
                c.update(None, dt);
            }
            assert!(c.weight > 0.0 && c.weight < 1.0);
            weights.push(c.weight);
            for _ in 0..hz {
                c.update(None, dt);
            }
            assert_eq!(c.weight, 0.0);
            assert_eq!(c.surface, None);
        }
        assert!(weights.iter().all(|w| (w - weights[0]).abs() < 1e-5));
    }

    #[test]
    fn real_ogf_soles_follow_steps_and_keep_limb_lengths() {
        let Some(root) = real_root() else { return };
        let mut app = BodyApp::load(root, None, MaskPreset::Lower, false).unwrap();
        let normal = Vec3::new(0.15, 1.0, 0.0).normalize();
        let mut input = BodyInput {
            support: [
                Some(Surface {
                    height: 0.10,
                    platform: None,
                    normal,
                }),
                Some(Surface {
                    height: -0.07,
                    platform: None,
                    normal: Vec3::Y,
                }),
            ],
            ..idle_input()
        };
        for _ in 0..60 {
            app.step_gait(input, DT, None);
        }
        assert!(!app.step_gait(input, DT, None), "idle rig should be cached");
        let legs = app.feet.legs.as_ref().expect("two valid OGF legs");
        for (leg, s) in legs.iter().zip(input.support.map(Option::unwrap)) {
            let foot = leg.joints[2];
            let matrix = app.model.palette[foot];
            let ankle = (matrix * app.model.skeleton.bind_global(foot))
                .w_axis
                .truncate();
            let boot_normal = matrix.transform_vector3(Vec3::Y);
            assert!(boot_normal.distance(s.normal) < 0.001);
            let error = ankle.y - leg.ankle.y / s.normal.y - s.height;
            assert!(
                error.abs() < 0.003,
                "sole error {error}, ankle {ankle:?}, rest {:?}",
                leg.ankle
            );
        }
        input.speed = 4.4;
        input.advancing = true;
        for i in 0..120 {
            input.gait_cycles = i as f64 / 60.0;
            app.step_gait(input, DT, None);
            for leg in app.feet.legs.as_ref().unwrap() {
                let [hip, knee, ankle] = leg.joints.map(|j| {
                    (app.model.palette[j] * app.model.skeleton.bind_global(j))
                        .w_axis
                        .truncate()
                });
                assert!((hip.distance(knee) - leg.lengths[0]).abs() < 1e-4);
                assert!((knee.distance(ankle) - leg.lengths[1]).abs() < 1e-4);
                assert!((knee - hip).normalize().dot((ankle - knee).normalize()) >= -0.501);
            }
        }
        assert!(app.feet.max_drop <= MAX_DROP);
        input.grounded = false;
        for _ in 0..60 {
            app.step_gait(input, DT, None);
        }
        assert!(app.feet.contacts.iter().all(|c| c.weight == 0.0));
    }
}
