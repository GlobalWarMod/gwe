//! Terrain-aware stance correction for marked, nearby local locomotion clips.
//! Work on separate skinning matrices so cached poses are never contaminated.
use super::{SimPose, WorldView};
use glam::{Mat4, Vec3};
use gwe_anim::{
    layers::{layer_clip, sample_view_pose_into, LayeredScratch},
    pose::{compute_global_matrices, compute_skin_matrices, LocalPose},
    AnimLibrary, Skeleton,
};

// Preserve the authored sole clearance relative to the actor's support plane.
// Reject walls, other storeys and invalid contacts instead of stretching a leg.
fn support(dy: f32, normal: Vec3) -> Option<(f32, Vec3)> {
    let n = normal.try_normalize()?;
    (dy.abs() <= 0.24 && n.y >= 0.7).then_some((dy, n))
}

#[test]
fn stance_filters_floors_and_slopes() {
    assert!(support(-0.2, Vec3::Y).is_some());
    assert!(support(0.18, Vec3::new(0.3, 1., 0.)).is_some());
    assert!(support(0.26, Vec3::Y).is_none());
    assert!(support(f32::NAN, Vec3::Y).is_none());
    assert!(support(0., Vec3::X).is_none());
    assert!(support(0., Vec3::ZERO).is_none());
}

const LIMIT: usize = 8;
const MAX_DISTANCE: f32 = 12.;
const SLOT_HYSTERESIS: f32 = 0.35;
const SLOT_FADE_SECONDS: f32 = 0.1;

#[derive(Clone, Copy, Default)]
struct Candidate {
    id: usize,
    slot: usize,
    distance: f32,
    previous_weight: f32,
    intervals: [Option<(f32, f32)>; 2],
}

impl Candidate {
    fn priority(self) -> f32 {
        self.distance - SLOT_HYSTERESIS * self.previous_weight
    }
}

#[derive(Default)]
struct Nearest {
    rows: [Candidate; LIMIT],
    len: usize,
    spare_single: Option<Candidate>,
}

impl Nearest {
    fn insert(&mut self, candidate: Candidate) {
        let order = |a: Candidate, b: Candidate| {
            a.priority().total_cmp(&b.priority()).then(a.id.cmp(&b.id))
        };
        let index = self.rows[..self.len].partition_point(|row| order(*row, candidate).is_lt());
        let overflow = if index == LIMIT {
            Some(candidate)
        } else if self.len == LIMIT {
            Some(self.rows[LIMIT - 1])
        } else {
            None
        };
        if let Some(row) = overflow {
            // A pair can leave one ray free after the main shortlist.
            if row.intervals.iter().flatten().count() == 1
                && self.spare_single.is_none_or(|old| order(row, old).is_lt())
            {
                self.spare_single = Some(row);
            }
        }
        if index < LIMIT {
            let end = self.len.min(LIMIT - 1);
            self.rows.copy_within(index..end, index + 1);
            self.rows[index] = candidate;
            self.len = (self.len + 1).min(LIMIT);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Key {
    identity: (u32, u32),
    epoch: u32,
    foot: usize,
    clip: usize,
    start: f32,
}
#[derive(Clone, Copy)]
struct Lock {
    key: Key,
    frame: u64,
    point: Vec3,
    ground_y: Option<f32>,
    normal: Vec3,
    support_weight: f32,
    lod_weight: f32,
}
impl Lock {
    fn continues(self, key: Key, frame: u64, point: Vec3) -> bool {
        self.key == key
            && self.frame.checked_add(1) == Some(frame)
            && self.point.distance_squared(point) < 0.18 * 0.18
    }
}
fn anchor(old: Option<Lock>, key: Key, frame: u64, point: Vec3) -> Lock {
    let keep = old.filter(|x| x.continues(key, frame, point));
    Lock {
        key,
        frame,
        ground_y: keep.and_then(|x| x.ground_y),
        normal: keep.map_or(Vec3::Y, |x| x.normal),
        support_weight: keep.map_or(0., |x| x.support_weight),
        point: keep.map_or(point, |x| x.point),
        lod_weight: 0.,
    }
}
#[derive(Clone, Copy)]
struct Probe {
    key: Key,
    origin: Vec3,
}
impl Probe {
    fn cast(self, scene: &dyn gwe_physics::PhysicsWorld) -> Option<(f32, Vec3)> {
        use gwe_physics::Vec3 as V;
        let p = self.origin;
        let hit = scene.cast_ray_world(V::new(p.x, p.y + 0.27, p.z), V::new(0., -1., 0.), 0.54);
        if !hit.hit {
            return None;
        }
        let n = hit.normal;
        support(hit.point.y - p.y, Vec3::new(n.x, n.y, n.z))
    }
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Requests([Option<Probe>; LIMIT]);
#[derive(Clone, Copy, Default)]
pub(crate) struct Contacts([Option<(Probe, f32, Vec3)>; LIMIT]);
impl Requests {
    pub(crate) fn resolve(self, scene: &dyn gwe_physics::PhysicsWorld) -> Contacts {
        Contacts(self.0.map(|q| {
            let p = q?;
            let (dy, n) = p.cast(scene)?;
            Some((p, dy + p.origin.y, n))
        }))
    }
}
impl Contacts {
    fn lookup(&self, current: Probe) -> Option<(f32, Vec3)> {
        self.0.iter().flatten().find_map(|&(p, y, n)| {
            if current.key != p.key || p.origin.distance_squared(current.origin) > 0.05 * 0.05 {
                return None;
            }
            support(y - current.origin.y, n)
        })
    }
}
#[derive(Default)]
pub(super) struct Batch {
    pub(super) pending: Requests,
    pub(super) contacts: Contacts,
    locks: [Option<Lock>; LIMIT],
    solved_feet: u64,
    failed_feet: u64,
    flat_samples: u64,
    max_axis_error: f32,
    invalid_feet: u64,
    corrected: [Vec<Mat4>; LIMIT],
    corrected_slots: [Option<usize>; LIMIT],
    scratch: LayeredScratch,
    pose: LocalPose,
    globals: Vec<Mat4>,
    feet: Option<[Option<usize>; 2]>,
    hands: Option<[Option<usize>; 2]>,
}
impl Batch {
    pub(super) fn report(&self) -> String {
        format!("sim stance: solved={} failed={} flat={} max_flat_axis_delta={:.6} invalid={}",
            self.solved_feet, self.failed_feet, self.flat_samples, self.max_axis_error.sqrt(), self.invalid_feet)
    }

    pub(super) fn skin<'a>(&'a self, slot: usize, base: &'a [Mat4]) -> &'a [Mat4] {
        self.corrected_slots
            .iter()
            .position(|&entry| entry == Some(slot))
            .map_or(base, |i| self.corrected[i].as_slice())
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply(
        &mut self,
        weapons: Option<&super::weapons::Weapons>,
        world: Option<&WorldView>,
        ground: Option<&dyn gwe_physics::PhysicsWorld>,
        frame: u64,
        dt: f32,
        eye: Vec3,
        is_visible: impl Fn(Vec3) -> bool,
        ids: &[usize],
        models: &[Mat4],
        poses: &[SimPose],
        skins: &[Vec<Mat4>],
        skeleton: &Skeleton,
        lib: &AnimLibrary,
        mask: &[f32],
    ) {
        self.pending = Requests::default();
        let previous = std::mem::take(&mut self.locks);
        self.corrected_slots.fill(None);
        let Some(world) = world else { return };
        let feet = *self.feet.get_or_insert_with(|| {
            ["l_foot", "r_foot"]
                .map(|tag| skeleton.bones().iter().position(|b| b.name.contains(tag)))
        });
        let mut nearest = Nearest::default();
        let mut swimmers = Nearest::default();
        let mut previous_rows = [None; LIMIT];
        let mut previous_len = 0;
        for (i, &id) in ids.iter().enumerate() {
            let feet_position = models[i].w_axis.truncate();
            let distance_squared = eye.distance_squared(feet_position);
            let eligible =
                distance_squared < MAX_DISTANCE * MAX_DISTANCE && is_visible(feet_position);
            let Some(actor) = world.agent(id) else {
                continue;
            };
            if actor.swimming {
                if eligible && actor.alive {
                    swimmers.insert(Candidate {
                        id,
                        slot: i,
                        distance: distance_squared.sqrt(),
                        ..Default::default()
                    });
                }
                continue;
            }
            let previous_weight = previous
                .iter()
                .flatten()
                .filter(|lock| {
                    lock.key.identity == actor.identity
                        && lock.key.epoch == actor.pair.epoch
                        && lock.frame.checked_add(1) == Some(frame)
                })
                .map(|lock| lock.lod_weight)
                .fold(0., f32::max);
            if !eligible && previous_weight == 0. {
                continue;
            }
            let view = &poses[i];
            if !actor.grounded
                || !actor.alive
                || actor.history_reset
                || view.base.fade_clip.is_some()
            {
                continue;
            }
            let clip = layer_clip(lib, &view.base);
            let time = view.base.time;
            let mut intervals = [None; 2];
            if view.base.clip == gwe_anim::AnimState::Idle {
                intervals = [Some((-1., f32::INFINITY)); 2];
            } else {
                for event in &clip.events {
                    let side = if event.name.eq_ignore_ascii_case("left foot") {
                        0
                    } else if event.name.eq_ignore_ascii_case("right foot") {
                        1
                    } else {
                        continue;
                    };
                    if let Some(&span) = event
                        .intervals
                        .iter()
                        .find(|&&(a, b)| a <= time && time < b)
                    {
                        intervals[side] = Some(span);
                    }
                }
            }
            for (interval, foot) in intervals.iter_mut().zip(feet) {
                if foot
                    .and_then(|i| skeleton.bones()[i].parent)
                    .and_then(|i| skeleton.bones()[i].parent)
                    .is_none()
                {
                    *interval = None;
                }
            }
            if intervals.iter().all(Option::is_none) {
                continue;
            }
            let row = Candidate {
                slot: i,
                id,
                distance: distance_squared.sqrt(),
                previous_weight,
                intervals,
            };
            if previous_weight > 0. {
                previous_rows[previous_len] = Some(row);
                previous_len += 1;
            }
            if eligible {
                nearest.insert(row);
            }
        }

        let mut ranked = [None; LIMIT];
        let mut reserved = 0;
        let mut ranked_len = 0;
        for row in nearest.rows[..nearest.len]
            .iter()
            .copied()
            .chain(nearest.spare_single)
        {
            let count = row.intervals.iter().flatten().count();
            if reserved + count <= LIMIT {
                ranked[ranked_len] = Some(row);
                ranked_len += 1;
                reserved += count;
            }
        }

        // Retiring feet keep their correction slots until their last contact
        // has faded out. They use no rays. Retained actors keep priority over
        // newcomers while the shared correction slots are being released.
        let retiring = previous_rows
            .into_iter()
            .flatten()
            .filter(|row| !ranked.iter().flatten().any(|entry| entry.id == row.id));
        let continuing = ranked
            .into_iter()
            .flatten()
            .filter(|row| row.previous_weight > 0.);
        let entering = ranked
            .into_iter()
            .flatten()
            .filter(|row| row.previous_weight == 0.);
        let mut used = 0;
        let mut probes = 0;
        let mut corrected = 0;
        let blend = 1. - (-35. * dt.clamp(0., 0.1)).exp();
        let fade_step = dt.max(0.) / SLOT_FADE_SECONDS;
        for (candidate, active) in retiring
            .map(|row| (row, false))
            .chain(continuing.chain(entering).map(|row| (row, true)))
        {
            // Reserve both probes together when both feet are in stance.
            if active && used + candidate.intervals.iter().flatten().count() > LIMIT {
                continue;
            }
            let i = candidate.slot;
            let actor = world.agent(candidate.id).expect("eligible stance actor");
            let model = models[i];
            let view = &poses[i];
            let clip = layer_clip(lib, &view.base);
            let time = view.base.time;
            let lod_weight = if active {
                (candidate.previous_weight + fade_step).min(1.)
            } else {
                (candidate.previous_weight - fade_step).max(0.)
            };
            if lod_weight == 0. {
                continue;
            }
            let mut legs = [None; 2];
            let mut pelvis_y = 0.;
            let mut total = 0.;
            for side in 0..2 {
                let Some((foot, (start, end))) = feet[side].zip(candidate.intervals[side]) else {
                    continue;
                };
                let Some(knee) = skeleton.bones()[foot].parent else {
                    continue;
                };
                let Some(hip) = skeleton.bones()[knee].parent else {
                    continue;
                };
                let key = Key {
                    identity: actor.identity,
                    epoch: actor.pair.epoch,
                    foot,
                    clip: clip as *const _ as usize,
                    start,
                };
                let local = (skins[i][foot] * skeleton.bind_global(foot))
                    .w_axis
                    .truncate();
                let point = model.transform_point3(local);
                let old = previous.iter().flatten().find(|x| x.key == key).copied();
                let base_y = model.w_axis.y;
                let mut lock = if active {
                    let mut lock = anchor(old, key, frame, point);
                    let probe = Probe {
                        key,
                        origin: Vec3::new(lock.point.x, base_y, lock.point.z),
                    };
                    self.pending.0[probes] = Some(probe);
                    probes += 1;
                    let contact = match ground {
                        Some(scene) => probe.cast(scene),
                        None => self.contacts.lookup(probe),
                    };
                    if let Some((rise, normal)) = contact {
                        // Filter the planted world height so the sole does not
                        // trail changes in the actor's height.
                        let y = lock.ground_y.unwrap_or(base_y);
                        lock.ground_y = Some(y + (base_y + rise - y) * blend);
                        lock.normal = lock.normal.lerp(normal, blend).normalize();
                        lock.support_weight = 1.;
                    } else {
                        // A stance mark alone cannot plant a boot beyond a
                        // ledge. Fade a previous hit using its last plane.
                        lock.support_weight = (lock.support_weight - fade_step).max(0.);
                        if lock.support_weight == 0. {
                            lock.ground_y = None;
                            lock.normal = Vec3::Y;
                        }
                    }
                    lock
                } else {
                    let Some(old) = old.filter(|x| x.continues(key, frame, point)) else {
                        continue;
                    };
                    Lock { frame, ..old }
                };
                lock.lod_weight = lod_weight;
                self.locks[used] = Some(lock);
                used += 1;
                let rise = (lock.ground_y.unwrap_or(base_y) - base_y).clamp(-0.24, 0.24);
                let delta = Vec3::Y * rise + (lock.point - point) * Vec3::new(1., 0., 1.);
                let weight = ((end - time).min(time - start) * 20.).clamp(0., 1.)
                    * ((MAX_DISTANCE - candidate.distance) / 4.).clamp(0., 1.)
                    * lod_weight.min(lock.support_weight);
                pelvis_y += rise * weight;
                total += weight;
                legs[side] = Some((hip, knee, foot, local, delta, lock.normal, weight));
            }
            if !legs.iter().flatten().any(|&(_, _, _, _, delta, n, w)| {
                w > 0. && (delta.length_squared() >= 1e-6 || n.y < 0.9999)
            }) {
                continue;
            }
            const PELVIS_LIMIT: f32 = 0.06;
            let mut pelvis_height =
                (0.35 * pelvis_y / total.max(1.)).clamp(-PELVIS_LIMIT, PELVIS_LIMIT);
            let inv = model.inverse();
            self.globals.resize(skeleton.bone_count(), Mat4::IDENTITY);
            let lib = weapons.map_or(lib, |w| w.for_agent(world, candidate.id, lib));
            sample_view_pose_into(lib, skeleton, view, mask, &mut self.scratch, &mut self.pose);
            compute_global_matrices(skeleton, &self.pose, &mut self.globals);
            // Lower the pelvis when a planted boot downhill would otherwise
            // hit the leg's extension limit after the average height shift.
            for (hip, knee, foot, local, delta, normal, weight) in legs.into_iter().flatten() {
                if weight <= 0. || normal.y >= 0.9999 {
                    continue;
                }
                let a = self.pose.bones[knee].translation.length();
                let b = self.pose.bones[foot].translation.length();
                let reach = a + b - a.min(b) * 1e-4;
                let to_ankle = local + inv.transform_vector3(delta * weight)
                    - self.globals[hip].w_axis.truncate();
                let vertical = (reach * reach - to_ankle.with_y(0.).length_squared())
                    .max(0.)
                    .sqrt();
                let max_height = to_ankle.y + vertical;
                // On steep ground the downhill foot can be more than 6 cm
                // below the capsule. Fade the additional reach with contact
                // strength and incline, preserving the flat-ground limit.
                let incline = ((1. - normal.y) / 0.075).clamp(0., 1.);
                let drop_limit = PELVIS_LIMIT + 0.105 * incline * weight;
                pelvis_height = pelvis_height.min(max_height.max(-drop_limit));
            }
            let pelvis = Vec3::Y * pelvis_height;
            let mut solved = false;
            for (hip, knee, foot, local, delta, normal, weight) in legs.into_iter().flatten() {
                if weight <= 0. {
                    continue;
                }
                // Fade the ankle target in world space. Blending hip and knee
                // independently can swing the ankle far outside this segment.
                let target = local + inv.transform_vector3(delta * weight - pelvis);
                // Keep the authored bend plane even when the planted ankle
                // moves sideways past the projection of a nearly straight knee.
                let origin = self.globals[hip].w_axis.truncate();
                let axis = (local - origin).normalize_or_zero();
                let thigh = self.globals[knee].w_axis.truncate() - origin;
                let bend = thigh - axis * thigh.dot(axis);
                let pole = origin + bend;
                let authored = glam::Quat::from_mat4(&self.globals[foot]).normalize();
                if gwe_anim::solve_two_bone_ik_with(
                    skeleton,
                    &mut self.pose,
                    hip,
                    knee,
                    foot,
                    target,
                    pole,
                    1.,
                    &mut self.globals,
                ) {
                    // IK rotates the shin. Cancel that rotation at the ankle
                    // before tilting the authored foot onto the support plane.
                    let root = skeleton.bones()[hip].parent.map_or(glam::Quat::IDENTITY, |i| {
                        glam::Quat::from_mat4(&self.globals[i]).normalize()
                    });
                    let parent = root * self.pose.bones[hip].rotation * self.pose.bones[knee].rotation;
                    let tilt = if normal.y < 0.9999 {
                        let slope = glam::Quat::from_rotation_arc(
                            Vec3::Y,
                            inv.transform_vector3(normal).normalize(),
                        );
                        glam::Quat::IDENTITY.slerp(slope, weight)
                    } else {
                        glam::Quat::IDENTITY
                    };
                    self.pose.bones[foot].rotation = (parent.inverse() * tilt * authored).normalize();
                    self.solved_feet += 1;
                    solved = true;
                } else {
                    self.failed_feet += 1;
                }
            }
            if solved {
                self.corrected_slots[corrected] = Some(i);
                let skin = &mut self.corrected[corrected];
                corrected += 1;
                skin.resize(skeleton.bone_count(), Mat4::IDENTITY);
                compute_skin_matrices(skeleton, &self.pose, skin);
                // Compare actual skinning bases, including the cached source pose.
                for (_, _, foot, _, _, normal, weight) in legs.into_iter().flatten() {
                    if weight <= 0. {
                        continue;
                    }
                    if !skin[foot].is_finite() {
                        self.invalid_feet += 1;
                    } else if normal.y >= 0.9999 {
                        let delta = skin[foot] - skins[i][foot];
                        self.flat_samples += 1;
                        self.max_axis_error = self.max_axis_error.max(delta.x_axis.length_squared())
                            .max(delta.y_axis.length_squared()).max(delta.z_axis.length_squared());
                    }
                }
                if pelvis.y != 0. {
                    for bone in skin {
                        bone.w_axis += pelvis.extend(0.);
                    }
                }
            }
        }
        // Use the remaining close-up correction slots for treading water. No
        // terrain rays or extra poses on dry land. Keep the shared cache intact.
        for row in &swimmers.rows[..swimmers.len.min(LIMIT - corrected)] {
            let i = row.slot;
            let hands = *self.hands.get_or_insert_with(|| {
                ["bip01_l_hand", "bip01_r_hand"].map(|name| skeleton.find_bone(name))
            });
            let header = world.header();
            let tick_dt = if header.dt > 0. { header.dt } else { 1. / 60. };
            let time = ((header.tick as f64 + f64::from(header.alpha))
                * f64::from(tick_dt) * 4.8 + row.id as f64 * 2.4)
                .rem_euclid(std::f64::consts::TAU) as f32;
            let (sweep, reach) = time.sin_cos();
            // The generic airborne animation folds the torso into a jump.
            // Start the stroke from a level, unarmed body instead.
            let mut afloat = SimPose::default();
            afloat.base.clip = gwe_anim::AnimState::Idle;
            sample_view_pose_into(lib, skeleton, &afloat, mask, &mut self.scratch, &mut self.pose);
            self.globals.resize(skeleton.bone_count(), Mat4::IDENTITY);
            compute_global_matrices(skeleton, &self.pose, &mut self.globals);
            let mut solved = false;
            for hand in hands.into_iter().flatten() {
                let Some(elbow) = skeleton.parent(hand) else { continue };
                let Some(arm) = skeleton.parent(elbow) else { continue };
                let shoulder = self.globals[arm].w_axis.truncate();
                let side = skeleton.bind_global(arm).w_axis.x.signum();
                // Sweep out, press down, recover close to the chest. The pole
                // keeps the elbow on the same side throughout the stroke.
                let wrist = shoulder + Vec3::new(
                    side * (0.13 + 0.22 * sweep),
                    -0.14 - 0.10 * sweep,
                    0.32 + 0.16 * reach,
                );
                let pole = shoulder + Vec3::new(side * 0.45, -0.24, -0.1);
                solved |= gwe_anim::solve_two_bone_ik_with(
                    skeleton, &mut self.pose, arm, elbow, hand, wrist, pole, 1., &mut self.globals,
                );
            }
            if solved {
                let skin = &mut self.corrected[corrected];
                skin.resize(skeleton.bone_count(), Mat4::IDENTITY);
                compute_skin_matrices(skeleton, &self.pose, skin);
                let lean = Mat4::from_translation(Vec3::Y * (1.42 + 0.018 * reach))
                    * Mat4::from_rotation_x(0.28 + 0.04 * sweep)
                    * Mat4::from_translation(Vec3::NEG_Y * 1.42);
                for bone in skin {
                    *bone = lean * *bone;
                }
                self.corrected_slots[corrected] = Some(i);
                corrected += 1;
            }
        }
    }
}
#[test]
#[ignore = "requires installed NPC skeleton"]
fn real_swim_stroke_moves_hands_without_mutating_the_walk_cache() {
    use crate::world_view::{AgentView, WorldViewStore};
    let v = super::SimNpcView::load(&std::env::var("GWE_TEST_ROOT").unwrap(), 1).unwrap();
    let sk = &v.model.skeleton;
    let lib = &v.model.library;
    let mask = v.layer_mask.weights();
    let pose = SimPose::default();
    let mut skins = [Vec::new()];
    LayeredScratch::default().sample_view_skinning(lib, sk, &pose, mask, &mut skins[0]);
    let mut batch = Batch::default();
    let mut world = WorldViewStore::new(1);
    let mut wrists = Vec::new();
    for frame in [1, 21, 41] {
        let w = world.publish(frame, 0., 1, |_| Some(AgentView {
            alive: true,
            swimming: frame < 41,
            ..Default::default()
        }));
        batch.apply(None,
            Some(w), None, frame, 1. / 60., Vec3::ZERO, |_| true, &[0], &[Mat4::IDENTITY],
            &[pose], &skins, sk, lib, mask,
        );
        let skin = batch.skin(0, &skins[0]);
        assert!(skin.iter().all(|m| m.is_finite()));
        assert!(batch.pending.0.iter().all(Option::is_none));
        if frame == 41 {
            assert_eq!(skin, &skins[0]);
        } else {
            assert_ne!(skin, &skins[0]);
            wrists.push(["bip01_l_hand", "bip01_r_hand"].map(|name| {
                let i = sk.find_bone(name).unwrap();
                (skin[i] * sk.bind_global(i)).w_axis.truncate()
            }));
        }
    }
    for hand in 0..2 {
        assert!(wrists[0][hand].distance(wrists[1][hand]) > 0.08);
    }
}
#[test]
fn stance_releases_after_gap_teleport_or_identity_change() {
    let key = Key {
        identity: (1, 1),
        epoch: 2,
        foot: 3,
        clip: 4,
        start: 0.,
    };
    let old = Some(anchor(None, key, 1, Vec3::ZERO));
    let step = Vec3::X * 0.05;
    assert_eq!(anchor(old, key, 2, step).point, Vec3::ZERO);
    assert_eq!(anchor(old, key, 3, step).point, step);
    assert_eq!(anchor(old, key, 2, Vec3::X).point, Vec3::X);
    assert_eq!(
        anchor(
            old,
            Key {
                identity: (1, 2),
                ..key
            },
            2,
            step
        )
        .point,
        step
    );
}

#[test]
fn stance_slots_keep_near_ties_and_admit_closer_challengers() {
    let rows = |distance: f32, reverse: bool| {
        let mut nearest = Nearest::default();
        for i in 0..=LIMIT {
            let id = if reverse { LIMIT - i } else { i };
            nearest.insert(Candidate {
                id,
                slot: i,
                distance: if id == LIMIT { distance } else { 5. },
                previous_weight: if id == LIMIT { 0. } else { 1. },
                intervals: [Some((0., 1.)), None],
            });
        }
        nearest.rows.map(|row| row.id)
    };

    let original = std::array::from_fn(|i| i);
    assert_eq!(rows(4.8, false), original);
    assert_eq!(rows(4.8, true), original);
    assert_eq!(rows(4.5, true), [LIMIT, 0, 1, 2, 3, 4, 5, 6]);
}

#[test]
fn stance_shortlist_keeps_a_farther_single_for_the_last_ray() {
    let mut nearest = Nearest::default();
    for id in (0..=LIMIT + 1).rev() {
        let single = id == 0 || id >= LIMIT;
        nearest.insert(Candidate {
            id,
            distance: id as f32,
            intervals: [Some((0., 1.)), (!single).then_some((0., 1.))],
            ..Default::default()
        });
    }
    assert_eq!(nearest.rows.map(|row| row.id), std::array::from_fn(|i| i));
    assert_eq!(nearest.spare_single.unwrap().id, LIMIT);
}

#[test]
#[ignore = "requires installed NPC skeleton and marked walk clip"]
fn real_stance_reduces_horizontal_slip() {
    use crate::world_view::{AgentView, WorldViewStore};
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as V};
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let v = super::SimNpcView::load(&root, 1).unwrap();
    let sk = &v.model.skeleton;
    let lib = &v.model.library;
    let mask = v.layer_mask.weights();
    let mut view = SimPose::default();
    view.base.clip = gwe_anim::AnimState::Walk;
    let clip = layer_clip(lib, &view.base);
    let mark = clip
        .events
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("left foot"))
        .expect("left stance");
    let (a, b) = mark.intervals[0];
    view.base.time = (a + b) * 0.5;
    let mut skins = [Vec::new()];
    LayeredScratch::default().sample_view_skinning(lib, sk, &view, mask, &mut skins[0]);
    let foot = sk.find_bone("bip01_l_foot").unwrap();
    let ankle = |skin: &[Mat4]| (skin[foot] * sk.bind_global(foot)).w_axis.truncate();
    let base = ankle(&skins[0]);
    let mut floor = gwe_physics_rapier::RapierPhysicsWorld::new();
    floor
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(2., 0.05, 2.)).at(V::new(0., -0.05, 0.)),
        )
        .unwrap();
    floor.step(1. / 60.);
    let mut batch = Batch::default();
    let mut ledge = Batch::default();
    let mut world = WorldViewStore::new(1);
    let mut error = 0.;
    for i in 1..=4 {
        let w = world.publish(i, 0., 1, |_| {
            Some(AgentView {
                alive: true,
                grounded: true,
                ..Default::default()
            })
        });
        let shift = if i == 4 { Vec3::X * 0.04 } else { Vec3::ZERO };
        batch.contacts = batch.pending.resolve(&floor);
        for sample in [&mut batch, &mut ledge] {
            sample.apply(None,
                Some(w),
                None,
                i,
                1. / 60.,
                Vec3::ZERO,
                |_| true,
                &[0],
                &[Mat4::from_translation(shift)],
                &[view],
                &skins,
                sk,
                lib,
                mask,
            );
        }
        assert_eq!(ankle(ledge.skin(0, &skins[0])), base);
        error = (ankle(batch.skin(0, &skins[0])) + shift - base).length();
    }
    eprintln!("stance drift: 40 -> {:.2} mm", error * 1000.);
    assert!(error < 0.04);
    assert!(batch.solved_feet > 0 && batch.flat_samples > 0);
    assert_eq!((batch.failed_feet, batch.invalid_feet), (0, 0));
    assert!(batch.max_axis_error.sqrt() < 0.0001);
    let corrected = batch.skin(0, &skins[0])[foot];
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        assert!(corrected.transform_vector3(axis)
            .abs_diff_eq(skins[0][foot].transform_vector3(axis), 0.0001));
    }
    let mut scene = gwe_physics_rapier::RapierPhysicsWorld::new();
    scene
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(2., 0.05, 2.)).at(V::new(0., 0.05, 0.)),
        )
        .unwrap();
    scene.step(1. / 60.);
    let w = world.publish(5, 0., 1, |_| {
        Some(AgentView {
            alive: true,
            grounded: true,
            ..Default::default()
        })
    });
    let before = std::time::Instant::now();
    for frame in 5..1005 {
        batch.apply(None,
            Some(w),
            Some(&scene),
            frame,
            1. / 60.,
            Vec3::ZERO,
            |_| true,
            &[0],
            &[Mat4::IDENTITY],
            &[view],
            &skins,
            sk,
            lib,
            mask,
        );
        std::hint::black_box(batch.skin(0, &skins[0]));
    }
    let lift = ankle(batch.skin(0, &skins[0])).y - base.y;
    eprintln!(
        "stance step: {:.2} mm, {:.3} us/actor",
        lift * 1000.,
        before.elapsed().as_secs_f64() * 1000.
    );
    assert!((lift - 0.1).abs() < 0.015);
    batch.contacts = batch.pending.resolve(&scene);
    let probe = batch.pending.0[0].unwrap();
    assert!(batch
        .contacts
        .lookup(Probe {
            origin: probe.origin + Vec3::X,
            ..probe
        })
        .is_none());
    batch.apply(None,
        Some(w),
        None,
        1005,
        1. / 60.,
        Vec3::ZERO,
        |_| true,
        &[0],
        &[Mat4::IDENTITY],
        &[view],
        &skins,
        sk,
        lib,
        mask,
    );
    assert!((ankle(batch.skin(0, &skins[0])).y - base.y - lift).abs() < 0.001);
    assert_eq!(ankle(&skins[0]), base);
    view.base.clip = gwe_anim::AnimState::Idle;
    view.base.time = 0.;
    LayeredScratch::default().sample_view_skinning(lib, sk, &view, mask, &mut skins[0]);
    let before = std::time::Instant::now();
    for frame in 1006..2006 {
        batch.apply(None,
            Some(w),
            Some(&scene),
            frame,
            1. / 60.,
            Vec3::ZERO,
            |_| true,
            &[0],
            &[Mat4::IDENTITY],
            &[view],
            &skins,
            sk,
            lib,
            mask,
        );
        if frame == 1006 {
            assert!((0.0..0.09).contains(&(ankle(batch.skin(0, &skins[0])).y - ankle(&skins[0]).y)));
        }
    }
    assert_eq!(batch.pending.0.iter().flatten().count(), 2);
    eprintln!(
        "dual stance {:.3} us/actor",
        before.elapsed().as_secs_f64() * 1000.
    );
    for bone in ["bip01_l_foot", "bip01_r_foot"] {
        let f = sk.find_bone(bone).unwrap();
        let height = |skin: &[Mat4]| (skin[f] * sk.bind_global(f)).w_axis.y;
        let lift = height(batch.skin(0, &skins[0])) - height(&skins[0]);
        eprintln!("{bone} lift {:.2} mm", 1000. * lift);
        assert!((lift - 0.1).abs() < 0.015);
    }

    // Only the left ankle moves onto a higher tread. The right must not
    // inherit the full pelvis offset, even with delayed owner probes.
    let at = ankle(&skins[0]);
    scene
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.035, 0.04, 0.035))
                .at(V::new(at.x, 0.14, at.z)),
        )
        .unwrap();
    scene.step(1. / 60.);
    for frame in 2006..2036 {
        batch.contacts = batch.pending.resolve(&scene);
        batch.apply(None,
            Some(w),
            None,
            frame,
            1. / 60.,
            Vec3::ZERO,
            |_| true,
            &[0],
            &[Mat4::IDENTITY],
            &[view],
            &skins,
            sk,
            lib,
            mask,
        );
    }
    for (bone, expected) in [("bip01_l_foot", 0.18), ("bip01_r_foot", 0.1)] {
        let f = sk.find_bone(bone).unwrap();
        let height = |skin: &[Mat4]| (skin[f] * sk.bind_global(f)).w_axis.y;
        let lift = height(batch.skin(0, &skins[0])) - height(&skins[0]);
        eprintln!("split {bone} lift {:.2} mm", 1000. * lift);
        assert!((lift - expected).abs() < 0.015);
    }

    let agents = |i: usize| {
        Some(AgentView {
            index: i as u32,
            identity: (i as u32, 1),
            alive: true,
            grounded: true,
            ..Default::default()
        })
    };
    world.publish(6, 0., LIMIT, agents);
    let crowd = world.publish(7, 0., LIMIT, agents);
    let forward: [usize; LIMIT] = std::array::from_fn(|i| i);
    let reverse: [usize; LIMIT] = std::array::from_fn(|i| LIMIT - 1 - i);
    let idle = vec![skins[0].clone(); LIMIT];
    let mut group = Batch::default();
    let before = std::time::Instant::now();
    for frame in 1..=1000 {
        group.apply(None,
            Some(crowd),
            None,
            frame,
            1. / 60.,
            Vec3::ZERO,
            |_| true,
            if frame % 2 == 0 { &reverse } else { &forward },
            &[Mat4::IDENTITY; LIMIT],
            &[view; LIMIT],
            &idle,
            sk,
            lib,
            mask,
        );
        group.contacts = group.pending.resolve(&scene);
    }
    eprintln!(
        "stance budget {:.3} us/frame",
        before.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(group.pending.0.iter().flatten().count(), LIMIT);
    for (i, base) in idle.iter().enumerate() {
        assert_eq!(
            !std::ptr::eq(group.skin(i, base), base.as_slice()),
            reverse[i] < LIMIT / 2
        );
    }

    // A genuinely closer NPC displaces the fourth pair at full ray budget.
    // The displaced actor remains rendered while its correction fades.
    let retiring = 3;
    let entering = LIMIT - 1;
    let mut models = [Mat4::IDENTITY; LIMIT];
    models[entering] = Mat4::from_translation(Vec3::X);
    let mut last_lift =
        ankle(group.skin(reverse[retiring], &idle[retiring])).y - ankle(&idle[retiring]).y;
    assert!(last_lift > 0.1);
    for frame in 1001..=1014 {
        group.apply(None,
            Some(crowd),
            Some(&scene),
            frame,
            1. / 60.,
            Vec3::X * 4.,
            |_| true,
            &forward,
            &models,
            &[view; LIMIT],
            &idle,
            sk,
            lib,
            mask,
        );
        let lift = ankle(group.skin(retiring, &idle[retiring])).y - ankle(&idle[retiring]).y;
        assert!(lift <= last_lift + 0.001);
        assert!(last_lift - lift < 0.06, "stance snapped at frame {frame}");
        last_lift = lift;
        let probes = group.pending.0.iter().flatten();
        assert!(probes.clone().count() <= LIMIT);
        assert!(probes
            .clone()
            .all(|probe| probe.key.identity.0 != retiring as u32));
        if frame <= 1004 {
            assert!(lift > 0.);
            assert!(probes
                .clone()
                .all(|probe| probe.key.identity.0 != entering as u32));
        }
    }
    assert!(last_lift.abs() < 0.001);
    assert_eq!(group.pending.0.iter().flatten().count(), LIMIT);
    assert!(ankle(group.skin(entering, &idle[entering])).y - ankle(&idle[entering]).y > 0.08);
}

#[test]
#[ignore = "requires installed NPC OGF and OMF in GWE_TEST_ROOT"]
fn real_stance_tracks_ramps_through_walk_cycles_and_turns() {
    use crate::world_view::{AgentView, WorldViewStore};
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Quat as Q, Vec3 as V};

    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let npc = super::SimNpcView::load(&root, 1).unwrap();
    let sk = &npc.model.skeleton;
    let lib = &npc.model.library;
    let mask = npc.layer_mask.weights();
    let mut store = WorldViewStore::new(1);
    let actor = |_| {
        Some(AgentView {
            alive: true,
            grounded: true,
            ..Default::default()
        })
    };
    store.publish(1, 0., 1, actor);
    let world = store.publish(2, 0., 1, actor);
    let feet = ["bip01_l_foot", "bip01_r_foot"].map(|name| sk.find_bone(name).unwrap());
    let mut scratch = LayeredScratch::default();
    let mut skins = [Vec::new()];
    let dt = 1. / 60.;

    for angle in [-0.40_f32, 0.40] {
        let mut scene = gwe_physics_rapier::RapierPhysicsWorld::new();
        let normal = glam::Quat::from_rotation_x(angle) * Vec3::Y;
        let slope = |z: f32| -z * angle.tan();
        scene
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(4., 0.05, 4.))
                    .at(V::from_array((-0.05 * normal).to_array()))
                    .with_rotation(Q::from_rotation_x(angle)),
            )
            .unwrap();
        scene.step(dt);
        let mut batch = Batch::default();
        let mut view = SimPose::default();
        scratch.sample_view_skinning(lib, sk, &view, mask, &mut skins[0]);

        let mut idle_errors = Vec::new();
        let mut walk_errors = Vec::new();
        let ankle_y = |palette: &[Mat4], foot| {
            (palette[foot] * sk.bind_global(foot)).w_axis.y
        };
        // The feet remain planted while the actor's support height changes.
        // Owner-side rays arrive one frame after a render request.
        for frame in 1_u64..=42 {
            let progress = frame.saturating_sub(30) as f32;
            let z = 0.008 * progress;
            let model = Mat4::from_translation(Vec3::new(0., slope(z), z))
                * Mat4::from_rotation_y(0.015 * progress);
            batch.contacts = batch.pending.resolve(&scene);
            batch.apply(None,
                Some(world),
                None,
                frame,
                dt,
                Vec3::ZERO,
                |_| true,
                &[0],
                &[model],
                &[view],
                &skins,
                sk,
                lib,
                mask,
            );
            if frame >= 30 {
                for foot in feet {
                    let lock = batch
                        .locks
                        .iter()
                        .flatten()
                        .find(|lock| lock.key.foot == foot)
                        .unwrap();
                    // Check the terrain target before the leg's reach clamp.
                    let planted_y = slope(lock.point.z);
                    let filtered_y = lock.ground_y.unwrap();
                    assert!(
                        (filtered_y - planted_y).abs() < 0.001,
                        "ramp {angle} frame {frame} bone {foot}: {filtered_y} != {planted_y}"
                    );
                    let expected_y = planted_y + ankle_y(&skins[0], foot);
                    let actual_y = model.w_axis.y + ankle_y(batch.skin(0, &skins[0]), foot);
                    idle_errors.push((actual_y - expected_y).abs());
                }
            }
        }

        view.base.clip = gwe_anim::AnimState::Walk;
        let duration = layer_clip(lib, &view.base).duration;
        let mut tilted = [0; 2];
        for tick in 0..=(duration * 120.).ceil() as u64 {
            let frame = 43 + tick;
            let elapsed = tick as f32 * dt;
            view.base.time = elapsed.rem_euclid(duration);
            let z = 0.6 * elapsed;
            let model = Mat4::from_translation(Vec3::new(0., slope(z), z))
                * Mat4::from_rotation_y(elapsed * 1.6);
            scratch.sample_view_skinning(lib, sk, &view, mask, &mut skins[0]);
            batch.apply(None,
                Some(world),
                Some(&scene),
                frame,
                dt,
                Vec3::ZERO,
                |_| true,
                &[0],
                &[model],
                &[view],
                &skins,
                sk,
                lib,
                mask,
            );
            let skin = batch.skin(0, &skins[0]);
            assert!(skin.iter().all(|m| m.is_finite()));
            for (side, foot) in feet.into_iter().enumerate() {
                let up = model.transform_vector3(skins[0][foot].y_axis.truncate());
                let corrected_up = model.transform_vector3(skin[foot].y_axis.truncate());
                let Some(lock) = batch
                    .locks
                    .iter()
                    .flatten()
                    .find(|lock| lock.key.foot == foot)
                else {
                    assert!(corrected_up.distance(up) < 0.0001);
                    continue;
                };
                let clip = layer_clip(lib, &view.base);
                let end = clip
                    .events
                    .iter()
                    .filter(|event| {
                        event
                            .name
                            .eq_ignore_ascii_case(["left foot", "right foot"][side])
                    })
                    .flat_map(|event| &event.intervals)
                    .find_map(|&(start, end)| (start == lock.key.start).then_some(end))
                    .unwrap();
                let weight = ((end - view.base.time).min(view.base.time - lock.key.start) * 20.)
                    .clamp(0., 1.)
                    * lock.lod_weight.min(lock.support_weight);
                let tilt = glam::Quat::IDENTITY
                    .slerp(glam::Quat::from_rotation_arc(Vec3::Y, lock.normal), weight);
                for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
                    let source_axis =
                        model.transform_vector3(skins[0][foot].transform_vector3(axis));
                    let corrected_axis =
                        model.transform_vector3(skin[foot].transform_vector3(axis));
                    assert!(corrected_axis.distance(tilt * source_axis) < 0.0002);
                }
                if weight > 0. && lock.normal.y < 0.9999 {
                    let ground_y = lock.ground_y.unwrap_or(model.w_axis.y);
                    let rise = (ground_y - model.w_axis.y).clamp(-0.24, 0.24);
                    let expected_y = ankle_y(&skins[0], foot) + rise * weight;
                    walk_errors.push((ankle_y(skin, foot) - expected_y).abs());
                }
                tilted[side] += usize::from(weight > 0.5 && lock.normal.y < 0.99);
            }
        }
        for (pose, errors) in [("idle", &mut idle_errors), ("walk", &mut walk_errors)] {
            errors.sort_by(f32::total_cmp);
            let p95 = errors[(errors.len() * 95).div_ceil(100) - 1];
            let max = errors.last().unwrap();
            eprintln!(
                "stance ramp {angle:+.2} {pose}: ankle vertical error p95 {:.2} mm, max {:.2} mm",
                p95 * 1000., max * 1000.
            );
            assert!(*max < 0.001);
        }
        assert!(tilted.into_iter().all(|count| count > 4), "{tilted:?}");
        assert_eq!((batch.failed_feet, batch.invalid_feet), (0, 0));
    }
}
