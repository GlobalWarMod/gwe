use super::persistence::{read_error, Motion};
use glam::{Mat4, Quat, Vec3};
use gwe_headless::sim::WorldSim;
use gwe_physics::{
    BodyDesc, BodyId, ColliderShape, PhysicsError, PhysicsWorld, Transform, Vec3 as V, Velocity,
};
use gwe_physics_rapier::{JointDesc, JointKind, RapierPhysicsWorld};
use gwe_save::{Reader, Writer};
use std::collections::BTreeMap;

const MAX_ACTIVE: usize = 8;
const MAX_CORPSES: usize = 64;
const ACTIVE_TICKS: u64 = 180;
const PARTS: usize = 7;

const BONE_NAMES: [&str; PARTS] = [
    "bip01_pelvis",
    "bip01_spine",
    "bip01_head",
    "bip01_l_upperarm",
    "bip01_r_upperarm",
    "bip01_l_thigh",
    "bip01_r_thigh",
];
const OFFSETS: [Vec3; PARTS] = [
    Vec3::new(0.0, 0.90, 0.0),
    Vec3::new(0.0, 1.26, 0.0),
    Vec3::new(0.0, 1.69, 0.0),
    Vec3::new(-0.25, 1.18, 0.0),
    Vec3::new(0.25, 1.18, 0.0),
    Vec3::new(-0.11, 0.49, 0.0),
    Vec3::new(0.11, 0.49, 0.0),
];
const JOINTS: [(usize, usize, Vec3); PARTS - 1] = [
    (0, 1, Vec3::new(0.0, 1.02, 0.0)),
    (1, 2, Vec3::new(0.0, 1.56, 0.0)),
    (1, 3, Vec3::new(-0.18, 1.40, 0.0)),
    (1, 4, Vec3::new(0.18, 1.40, 0.0)),
    (0, 5, Vec3::new(-0.11, 0.84, 0.0)),
    (0, 6, Vec3::new(0.11, 0.84, 0.0)),
];

#[derive(Clone, Debug)]
struct Corpse {
    identity: (u32, u32),
    born: u64,
    feet: Vec3,
    bodies: Option<[BodyId; PARTS]>,
    previous: [Mat4; PARTS],
    current: [Mat4; PARTS],
}

impl Corpse {
    fn spawn(
        world: &mut RapierPhysicsWorld,
        identity: (u32, u32),
        tick: u64,
        feet: Vec3,
        yaw: f32,
        velocity: Vec3,
    ) -> Result<Self, PhysicsError> {
        let rotation = Quat::from_rotation_y(yaw);
        let root = Mat4::from_rotation_translation(rotation, feet);
        let initial = OFFSETS.map(|offset| root * Mat4::from_translation(offset));
        let parts = std::array::from_fn(|i| {
            let lean = rotation * Vec3::Z * (OFFSETS[i].y - OFFSETS[0].y);
            Motion {
                pose: Transform::new(
                    V::from_array(initial[i].w_axis.truncate().to_array()),
                    gwe_physics::Quat::from_array(rotation.to_array()),
                ),
                velocity: Velocity {
                    linear: V::from_array((velocity + lean).to_array()),
                    angular: V::from_array((rotation * Vec3::X).to_array()),
                },
            }
        });
        Ok(Self {
            identity,
            born: tick,
            feet,
            bodies: Some(Self::install_bodies(world, &parts)?),
            previous: initial,
            current: initial,
        })
    }

    fn install_bodies(
        world: &mut RapierPhysicsWorld,
        parts: &[Motion; PARTS],
    ) -> Result<[BodyId; PARTS], PhysicsError> {
        let shapes = [
            ColliderShape::cuboid(0.14, 0.11, 0.10),
            ColliderShape::capsule(0.17, 0.13),
            ColliderShape::sphere(0.11),
            ColliderShape::capsule(0.16, 0.055),
            ColliderShape::capsule(0.16, 0.055),
            ColliderShape::capsule(0.30, 0.075),
            ColliderShape::capsule(0.30, 0.075),
        ];
        let mut bodies = Vec::with_capacity(PARTS);
        let result = (|| {
            for (shape, motion) in shapes.into_iter().zip(parts) {
                let body = world.add_cosmetic_body(
                    &BodyDesc::dynamic(shape)
                        .at(motion.pose.position)
                        .with_rotation(motion.pose.rotation)
                        .with_material(0.9, 0.0)
                        .with_damping(0.7, 1.6)
                        .with_ccd(),
                )?;
                bodies.push(body);
                world.set_body_velocity(body, motion.velocity)?;
            }
            for (a, b, anchor) in JOINTS {
                world.add_joint(&JointDesc {
                    body1: bodies[a],
                    body2: bodies[b],
                    kind: JointKind::Spherical {
                        anchor1: V::from_array((anchor - OFFSETS[a]).to_array()),
                        anchor2: V::from_array((anchor - OFFSETS[b]).to_array()),
                    },
                })?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            for id in bodies {
                let _ = world.remove_body(id);
            }
            return Err(error);
        }
        Ok(bodies.try_into().expect("one body per part"))
    }

    fn release(&mut self, world: &mut dyn PhysicsWorld) {
        if let Some(bodies) = self.bodies.take() {
            for body in bodies {
                let _ = world.remove_body(body);
            }
        }
        self.previous = self.current;
    }

    fn update(&mut self, world: &mut RapierPhysicsWorld, tick: u64) -> bool {
        let Some(bodies) = self.bodies else {
            return true;
        };
        let mut next = self.current;
        for (pose, body) in next.iter_mut().zip(bodies) {
            let Some(Transform { position, rotation }) = world.body_transform(body) else {
                return false;
            };
            let p = Vec3::from_array(position.to_array());
            let q = Quat::from_array(rotation.to_array());
            if !p.is_finite() || !q.is_finite() || p.distance_squared(self.feet) > 36.0 {
                return false;
            }
            *pose = Mat4::from_rotation_translation(q, p);
        }
        self.previous = self.current;
        self.current = next;
        if tick.saturating_sub(self.born) >= ACTIVE_TICKS
            || bodies.iter().all(|&id| world.body_sleeping(id))
        {
            self.release(world);
        }
        true
    }
}

struct SavedCorpse {
    identity: (u32, u32),
    born: u64,
    feet: Vec3,
    active: bool,
    parts: [Motion; PARTS],
}

#[derive(Default)]
pub(crate) struct RagdollState(BTreeMap<usize, SavedCorpse>);

impl RagdollState {
    /// Rigid bodies do not step while their level is archived.
    pub fn rebase(&mut self, archived_tick: u64, current_tick: u64) {
        self.0.retain(|_, corpse| {
            let Some(age) = archived_tick.checked_sub(corpse.born) else {
                return false;
            };
            corpse.born = current_tick.saturating_sub(age);
            true
        });
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut r = Reader::new(bytes);
        let count = usize::from(r.u16().map_err(read_error)?);
        if count > MAX_CORPSES {
            return Err("too many saved ragdolls".into());
        }
        let mut corpses = BTreeMap::new();
        let mut active_count = 0;
        for _ in 0..count {
            let slot = r.u32().map_err(read_error)? as usize;
            let identity = (r.u32().map_err(read_error)?, r.u32().map_err(read_error)?);
            let born = r.u64().map_err(read_error)?;
            let feet = Vec3::new(
                r.f32().map_err(read_error)?,
                r.f32().map_err(read_error)?,
                r.f32().map_err(read_error)?,
            );
            let active = r.bool().map_err(read_error)?;
            active_count += usize::from(active);
            if !feet.is_finite() || active_count > MAX_ACTIVE {
                return Err("invalid saved ragdoll anchor or active count".into());
            }
            let mut parts = Vec::with_capacity(PARTS);
            for _ in 0..PARTS {
                let part = Motion::read(&mut r)?;
                let pos = Vec3::from_array(part.pose.position.to_array());
                if pos.distance_squared(feet) > 36.0 {
                    return Err("saved ragdoll lies outside its anchor range".into());
                }
                parts.push(part);
            }
            let corpse = SavedCorpse {
                identity,
                born,
                feet,
                active,
                parts: parts.try_into().ok().expect("one motion per part"),
            };
            if corpses.insert(slot, corpse).is_some() {
                return Err(format!("duplicate saved ragdoll slot {slot}"));
            }
        }
        if !r.is_empty() {
            return Err("trailing bytes in ragdoll section".into());
        }
        Ok(Self(corpses))
    }
}

fn matches_corpse(world: &WorldSim, slot: usize, identity: (u32, u32)) -> bool {
    world.agent_identity(slot) == Some(identity)
        && !world.agent_alive(slot)
        && !world.agent_is_dog(slot)
        && !world.agent_removed(slot)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Ragdolls {
    corpses: BTreeMap<usize, Corpse>,
    deaths: Option<u64>,
    replica: Option<(u64, std::time::Instant)>,
    epoch: Option<u64>,

}

impl Ragdolls {
    pub fn publish(&self, host: &mut crate::net_app::NetSession, tick: u64) {
        if host.joined_count() == 0 || host.travel_target().is_some() || tick % 6 != 0 {
            return;
        }
        let poses = self.corpses.iter().map(|(&slot, c)| gwe_net::RagdollPose {
            identity: (slot as u32, c.identity.1),
            born: c.born,
            parts: c.current.map(|m| {
                let (_, rotation, position) = m.to_scale_rotation_translation();
                gwe_net::RagdollPart {
                    position: position.to_array(),
                    rotation: rotation.normalize().to_array(),
                }
            }),
        }).collect();
        let snapshot = gwe_net::RagdollSnapshot { tick, poses };
        if let Err(e) = host.send_ragdolls(&snapshot) {
            log::warn!("ragdoll publish: {e}");
        } else if !snapshot.poses.is_empty() {
            log::debug!("ragdoll host tick={tick} count={}", snapshot.poses.len());
        }
    }

    pub fn receive(&mut self, session: Option<&mut crate::net_app::NetSession>) {
        let Some(net) = session.filter(|n| n.role() == crate::net_app::NetRole::Client) else { return };
        let epoch = net.remote_npc_epoch();
        if self.epoch != Some(epoch) || !net.is_connected() || net.travel_target().is_some() {
            self.corpses.clear();
            self.replica = None;
            self.epoch = Some(epoch);
        }
        if net.is_connected() && net.travel_target().is_none() {
            if let Some(snapshot) = net.take_ragdolls() {
                self.install(snapshot);
            }
        }
    }

    fn install(&mut self, snapshot: gwe_net::RagdollSnapshot) {
        if self.replica.is_some_and(|(tick, _)| tick >= snapshot.tick) { return; }
        let mut old = std::mem::take(&mut self.corpses);
        for pose in snapshot.poses {
            let slot = pose.identity.0 as usize;
            let current = pose.parts.map(|part| Mat4::from_rotation_translation(
                Quat::from_array(part.rotation).normalize(), Vec3::from_array(part.position)));
            let previous = old.remove(&slot)
                .filter(|c| c.identity == pose.identity && c.born == pose.born)
                .map_or(current, |c| c.current);
            self.corpses.insert(slot, Corpse {
                identity: pose.identity, born: pose.born, feet: Vec3::ZERO,
                bodies: None, previous, current,
            });
        }
        log::debug!("ragdoll client tick={} count={}", snapshot.tick, self.corpses.len());
        self.replica = Some((snapshot.tick, std::time::Instant::now()));
    }

    pub fn clear(&mut self, world: &mut dyn PhysicsWorld) {
        for corpse in self.corpses.values_mut() {
            corpse.release(world);
        }
        *self = Self::default();
    }

    pub fn after_tick(&mut self, world: &mut WorldSim) {
        self.corpses.retain(|&slot, corpse| {
            if matches_corpse(world, slot, corpse.identity)
                && corpse.update(&mut world.physics, world.tick)
            {
                return true;
            }
            corpse.release(&mut world.physics);
            false
        });
        if self.deaths.replace(world.counters.deaths) == Some(world.counters.deaths) {
            return;
        }

        let mut active = self.corpses.values().filter(|c| c.bodies.is_some()).count();
        for slot in 0..world.agent_count() {
            if active >= MAX_ACTIVE {
                break;
            }
            // In-tick and pre-tick damage are visible here once the world commits.
            if world.agent_alive(slot)
                || world.agent_removed(slot)
                || world.agent_is_dog(slot)
                || world.agent_death_age(slot) > 1
                || self.corpses.contains_key(&slot)
            {
                continue;
            }
            let Some(identity) = world.agent_identity(slot) else {
                continue;
            };
            let Some(pair) = world.agent_snapshot_pair(slot) else {
                continue;
            };
            let feet = Vec3::from_array(pair.curr.position.to_array())
                - Vec3::Y * crate::player::CAPSULE_CENTER;
            let yaw = pair.curr.yaw;
            let mut velocity = Vec3::from_array(pair.curr.position.to_array())
                - Vec3::from_array(pair.prev.position.to_array());
            velocity = (velocity * 60.0).clamp_length_max(3.0);
            if !feet.is_finite() || !yaw.is_finite() || !velocity.is_finite() {
                continue;
            }
            match Corpse::spawn(
                &mut world.physics,
                identity,
                world.tick,
                feet,
                yaw,
                velocity,
            ) {
                Ok(corpse) => {
                    if self.corpses.len() == MAX_CORPSES {
                        if let Some(oldest) = self
                            .corpses
                            .iter()
                            .filter(|(_, c)| c.bodies.is_none())
                            .min_by_key(|(_, c)| c.born)
                            .map(|(&slot, _)| slot)
                        {
                            self.corpses.remove(&oldest);
                        }
                    }
                    self.corpses.insert(slot, corpse);
                    active += 1;
                }
                Err(error) => log::warn!("NPC ragdoll creation failed: {error}"),
            }
        }
    }

    pub fn encode_state(&self, world: &WorldSim) -> Result<Option<Vec<u8>>, String> {
        let corpses: Vec<_> = self
            .corpses
            .iter()
            .filter(|&(&slot, corpse)| matches_corpse(world, slot, corpse.identity))
            .collect();
        if corpses.is_empty() {
            return Ok(None);
        }
        let mut w = Writer::new();
        w.u16(corpses.len() as u16);
        for (&slot, corpse) in corpses {
            w.u32(u32::try_from(slot).map_err(|_| "ragdoll slot out of range")?);
            w.u32(corpse.identity.0);
            w.u32(corpse.identity.1);
            w.u64(corpse.born);
            for value in corpse.feet.to_array() {
                w.f32(value);
            }
            w.bool(corpse.bodies.is_some());
            for (i, pose) in corpse.current.iter().enumerate() {
                let motion = match corpse.bodies {
                    Some(bodies) => Motion::capture(&world.physics, bodies[i])?,
                    None => {
                        let (_, rotation, position) = pose.to_scale_rotation_translation();
                        Motion {
                            pose: Transform::new(
                                V::from_array(position.to_array()),
                                gwe_physics::Quat::from_array(rotation.to_array()),
                            ),
                            velocity: Velocity {
                                linear: V::ZERO,
                                angular: V::ZERO,
                            },
                        }
                    }
                };
                motion.write(&mut w);
            }
        }
        let bytes = w.into_vec();
        RagdollState::decode(&bytes)?;
        Ok(Some(bytes))
    }

    pub fn restore_state(&mut self, world: &mut WorldSim, state: RagdollState) {
        self.clear(&mut world.physics);
        // Loading does not make old deaths eligible to start a new fall.
        self.deaths = Some(world.counters.deaths);
        for (slot, saved) in state.0 {
            if saved.born > world.tick || !matches_corpse(world, slot, saved.identity) {
                continue;
            }
            let bodies = if saved.active && world.tick - saved.born < ACTIVE_TICKS {
                match Corpse::install_bodies(&mut world.physics, &saved.parts) {
                    Ok(bodies) => Some(bodies),
                    Err(error) => {
                        log::warn!("NPC ragdoll motion restore failed: {error}");
                        None
                    }
                }
            } else {
                None
            };
            let current = saved.parts.map(|part| {
                Mat4::from_rotation_translation(
                    Quat::from_array(part.pose.rotation.to_array()),
                    Vec3::from_array(part.pose.position.to_array()),
                )
            });
            self.corpses.insert(
                slot,
                Corpse {
                    identity: saved.identity,
                    born: saved.born,
                    feet: saved.feet,
                    bodies,
                    previous: current,
                    current,
                },
            );
        }
    }

    pub fn pose(&self, slot: usize, identity: (u32, u32), tick: u64, alpha: f32) -> Option<Pose> {
        let corpse = self.corpses.get(&slot)?;
        if corpse.identity != identity {
            return None;
        }
        let alpha = self.replica.map_or(alpha, |(_, received)| {
            (received.elapsed().as_secs_f32() * 10.).min(1.)
        });
        let parts = std::array::from_fn(|i| {
            let current = rigid_lerp(corpse.previous[i], corpse.current[i], alpha);
            current * Mat4::from_translation(-OFFSETS[i])
        });
        let blend = ((tick.saturating_sub(corpse.born) as f32 + alpha) / 8.0).clamp(0.0, 1.0);
        Some(Pose { parts, blend })
    }
}

/// Each output matrix maps model-space bind geometry into the current world
/// pose. Child bones inherit the nearest simulated ancestor.
pub(crate) struct Pose {
    parts: [Mat4; PARTS],
    blend: f32,
}

impl Pose {
    pub fn translate_model(&self, model: Mat4) -> Mat4 {
        let mut displayed = model;
        displayed.w_axis = model.w_axis.lerp(self.parts[0].w_axis, self.blend);
        displayed
    }

    pub fn skin(
        &self,
        model: Mat4,
        displayed: Mat4,
        rig: &Rig,
        base: &[Mat4],
        out: &mut Vec<Mat4>,
    ) {
        let inv_model = displayed.inverse();
        out.clear();
        out.extend(rig.part_for_bone.iter().zip(base).map(|(&part, animated)| {
            inv_model * rigid_lerp(model * *animated, self.parts[part], self.blend)
        }));
    }
}

pub(crate) struct Rig {
    part_for_bone: Vec<usize>,
}

impl Rig {
    pub fn new(skeleton: &gwe_anim::Skeleton) -> Option<Self> {
        let bones = BONE_NAMES.map(|name| skeleton.find_bone(name));
        if bones.iter().any(Option::is_none) {
            return None;
        }
        let mut part_for_bone = vec![0; skeleton.bone_count()];
        for &bone in skeleton.topo_order() {
            part_for_bone[bone] =
                bones
                    .iter()
                    .position(|&b| b == Some(bone))
                    .unwrap_or_else(|| {
                        skeleton.bones()[bone]
                            .parent
                            .map_or(0, |parent| part_for_bone[parent])
                    });
        }
        Some(Self { part_for_bone })
    }
}

fn rigid_lerp(a: Mat4, b: Mat4, alpha: f32) -> Mat4 {
    let (_, a_rot, a_pos) = a.to_scale_rotation_translation();
    let (_, b_rot, b_pos) = b.to_scale_rotation_translation();
    Mat4::from_rotation_translation(a_rot.slerp(b_rot, alpha), a_pos.lerp(b_pos, alpha))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_rejects_stale_frames_and_never_blends_reused_slots() {
        let mut replica = Ragdolls::default();
        let packet = |tick, generation, x| gwe_net::RagdollSnapshot {
            tick,
            poses: vec![gwe_net::RagdollPose {
                identity: (0, generation),
                born: tick - 1,
                parts: std::array::from_fn(|_| gwe_net::RagdollPart {
                    position: [x, 1., 0.],
                    rotation: Quat::IDENTITY.to_array(),
                }),
            }],
        };
        replica.install(packet(10, 2, 1.));
        replica.install(packet(16, 3, 5.));
        replica.install(packet(11, 2, 2.));
        assert!(replica.pose(0, (0, 2), 16, 1.).is_none());
        let corpse = &replica.corpses[&0];
        assert_eq!(corpse.previous, corpse.current);
        assert_eq!(corpse.current[0].w_axis.x, 5.);
        assert!(corpse.bodies.is_none());
        replica.install(gwe_net::RagdollSnapshot { tick: 22, poses: Vec::new() });
        assert!(replica.pose(0, (0, 3), 22, 1.).is_none());
    }

    #[test]
    fn ragdoll_contacts_terrain_and_releases_all_constraints() {
        let mut world = RapierPhysicsWorld::with_gravity(V::new(0.0, -9.81, 0.0));
        let floor = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(10.0, 0.5, 10.0))
                    .at(V::new(0.0, -0.5, 0.0)),
            )
            .unwrap();
        world.step(1.0 / 60.0);

        let mut corpse = Corpse::spawn(&mut world, (3, 0), 0, Vec3::ZERO, 0.0, Vec3::ZERO).unwrap();
        assert_eq!(world.body_count(), 1 + PARTS);
        assert_eq!(world.joint_count(), PARTS - 1);
        world.step(1.0 / 60.0);
        let hit = world.cast_ray(V::new(0.0, 3.0, 0.0), -V::Y, 8.0);
        assert_eq!(hit.body, Some(floor));
        assert!(world.overlap_sphere(V::new(0.0, 1.0, 0.0), 0.7).is_empty());

        for tick in 1..=ACTIVE_TICKS {
            assert!(corpse.update(&mut world, tick));
            world.step(1.0 / 60.0);
        }
        assert!(corpse.bodies.is_none());
        assert_eq!(world.body_count(), 1);
        assert_eq!(world.joint_count(), 0);
        let pelvis = corpse.current[0].w_axis.truncate();
        assert!((0.03..0.65).contains(&pelvis.y), "pelvis {pelvis:?}");
        assert_eq!(corpse.current, corpse.previous);
    }

    #[test]
    fn ragdoll_skin_preserves_an_animated_pose_at_zero_blend() {
        let root = Mat4::from_translation(Vec3::new(32.0, 5.0, 3.0));
        let motion = Mat4::from_translation(Vec3::Y);
        let base = [motion];
        let rig = Rig {
            part_for_bone: vec![0],
        };
        let mut out = Vec::new();
        let pose = Pose {
            parts: [Mat4::from_translation(Vec3::new(40.0, 0.0, 0.0)); PARTS],
            blend: 0.0,
        };
        let displayed = pose.translate_model(root);
        pose.skin(root, displayed, &rig, &base, &mut out);
        assert_eq!(displayed, root);
        assert_eq!(out, base);

        let pose = Pose { blend: 1.0, ..pose };
        let displayed = pose.translate_model(root);
        pose.skin(root, displayed, &rig, &base, &mut out);
        assert_eq!(displayed, pose.parts[0]);
        assert_eq!(out, [Mat4::IDENTITY]);
    }

    #[test]
    fn ragdoll_save_rejects_malformed_payload() {
        assert!(RagdollState::decode(&(MAX_CORPSES as u16 + 1).to_le_bytes()).is_err());
        assert!(RagdollState::decode(&[0, 0, 1]).is_err());
        let mut w = Writer::new();
        w.u16(1);
        w.u32(0);
        w.u32(0);
        w.u32(1);
        w.u64(0);
        for value in [0.0; 3] {
            w.f32(value);
        }
        w.bool(true);
        assert!(RagdollState::decode(&w.into_vec()).is_err());
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_save_slot_restores_active_and_settled_ragdolls() {
        use crate::moving_prop::{grenades::Grenades, Props};
        use crate::save_app::{
            load_slot, save_to_slot, tests::TempSaves, LoadTargets, SaveInputs, SaveStore,
        };
        use crate::sim_app::SimRuntime;

        let root = std::env::var("GWE_ROOT").unwrap();
        let level = "factory";
        let mut rt = SimRuntime::new(&root, level, 3).unwrap();
        let mut props = Props {
            bodies: vec![],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            grenades: Some(Grenades::default()),
            ragdolls: Ragdolls::default(),
        };
        let saves = TempSaves::new("ragdolls");
        let mut store = saves.store(&root, Some(level));
        let cvars = crate::cvars_app::new_registry();
        let save = |store: &mut SaveStore, slot: &str, props: &Props, rt: &SimRuntime| {
            save_to_slot(
                store,
                slot,
                &SaveInputs {
                    renderer: None,
                    props: Some(props),
                    sim: Some(rt),
                    player: None,
                    items: None,
                    ui_lua: None,
                    cvars: &cvars,
                },
            )
            .unwrap()
        };
        let load = |store: &mut SaveStore, slot: &str, props: &mut Props, rt: &mut SimRuntime| {
            load_slot(
                store,
                slot,
                &mut LoadTargets {
                    props: Some(props),
                    sim: Some(rt),
                    player: None,
                    items: None,
                    ui_lua: None,
                    cull: None,
                    cvars: &cvars,
                },
            )
            .unwrap()
        };
        let baseline = rt.sim.physics.body_count();
        save(&mut store, "no-ragdolls", &props, &rt);
        for slot in 0..2 {
            assert!(rt.sim.apply_net_damage(slot, 100.0).unwrap().killed);
        }
        props.after_tick(&mut rt.sim);
        for _ in 0..10 {
            rt.tick_once();
            props.after_tick(&mut rt.sim);
        }
        let settled = props.ragdolls.corpses.get_mut(&1).unwrap();
        settled.release(&mut rt.sim.physics);
        let settled_pose = settled.current;
        let active = &props.ragdolls.corpses[&0];
        let active_pose = active.current;
        let active_velocity = active
            .bodies
            .unwrap()
            .map(|id| rt.sim.physics.body_velocity(id).unwrap());
        let identity = active.identity;
        let snapshot = props.ragdolls.encode_state(&rt.sim).unwrap().unwrap();
        save(&mut store, "ragdolls", &props, &rt);

        for _ in 0..2 {
            rt.tick_once();
            props.after_tick(&mut rt.sim);
            load(&mut store, "ragdolls", &mut props, &mut rt);
            let active = &props.ragdolls.corpses[&0];
            let settled = &props.ragdolls.corpses[&1];
            assert!(settled.bodies.is_none());
            for (actual, expected) in active.current.iter().zip(active_pose) {
                assert!(actual.abs_diff_eq(expected, 1e-5));
            }
            for (actual, expected) in settled.current.iter().zip(settled_pose) {
                assert!(actual.abs_diff_eq(expected, 1e-5));
            }
            for (id, expected) in active.bodies.unwrap().into_iter().zip(active_velocity) {
                let velocity = rt.sim.physics.body_velocity(id).unwrap();
                assert_eq!(velocity.linear, expected.linear);
                assert_eq!(velocity.angular, expected.angular);
            }
            props.after_tick(&mut rt.sim);
            assert_eq!(rt.sim.physics.body_count(), baseline + PARTS);
            assert_eq!(rt.sim.physics.joint_count(), PARTS - 1);
        }

        assert!(rt.sim.remove_agent(0));
        assert!(rt.sim.respawn_agent(0, None));
        assert!(rt.sim.apply_net_damage(0, 100.0).unwrap().killed);
        props
            .ragdolls
            .restore_state(&mut rt.sim, RagdollState::decode(&snapshot).unwrap());
        props.after_tick(&mut rt.sim);
        assert!(props.ragdolls.pose(0, identity, rt.sim.tick, 1.0).is_none());
        assert!(!props.ragdolls.corpses.contains_key(&0));

        load(&mut store, "no-ragdolls", &mut props, &mut rt);
        props.after_tick(&mut rt.sim);
        assert!(props.ragdolls.corpses.is_empty());
        assert_eq!(rt.sim.physics.body_count(), baseline);
        assert_eq!(rt.sim.physics.joint_count(), 0);
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_ragdolls_are_bounded_and_evicted_on_npc_slot_reuse() {
        let mut world = WorldSim::new(&gwe_headless::sim::SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: 16,
            ..Default::default()
        })
        .unwrap();
        let mut ragdolls = Ragdolls::default();
        let baseline = world.physics.body_count();
        for slot in 0..MAX_ACTIVE + 2 {
            assert!(world.apply_net_damage(slot, 100.0).unwrap().killed);
        }
        ragdolls.after_tick(&mut world);
        assert_eq!(ragdolls.corpses.len(), MAX_ACTIVE);
        assert_eq!(world.physics.body_count(), baseline + MAX_ACTIVE * PARTS);
        ragdolls.after_tick(&mut world);
        assert_eq!(world.physics.body_count(), baseline + MAX_ACTIVE * PARTS);

        let old_identity = world.agent_identity(0).unwrap();
        assert!(world.remove_agent(0));
        assert!(world.respawn_agent(0, None));
        ragdolls.after_tick(&mut world);
        assert!(ragdolls.pose(0, old_identity, world.tick, 1.0).is_none());
        assert_eq!(world.physics.joint_count(), (MAX_ACTIVE - 1) * (PARTS - 1));

        ragdolls.clear(&mut world.physics);
        assert_eq!(world.physics.body_count(), baseline);
        assert_eq!(world.physics.joint_count(), 0);
    }
}
