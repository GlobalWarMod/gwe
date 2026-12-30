use glam::{Mat4, Quat, Vec3};
use gwe_headless::sim::WorldSim;
use gwe_physics::{
    BodyDesc, BodyId, ColliderShape, PhysicsError, PhysicsWorld, Transform, Vec3 as V, Velocity,
};
use gwe_physics_rapier::{JointDesc, JointKind, RapierPhysicsWorld};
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
    root: Mat4,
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
        let initial = OFFSETS.map(|offset| root * Mat4::from_translation(offset));
        let result = (|| {
            for (i, shape) in shapes.into_iter().enumerate() {
                let body = world.add_cosmetic_body(
                    &BodyDesc::dynamic(shape)
                        .at(V::from_array(initial[i].w_axis.truncate().to_array()))
                        .with_rotation(gwe_physics::Quat::from_array(rotation.to_array()))
                        .with_material(0.9, 0.0)
                        .with_damping(0.7, 1.6)
                        .with_ccd(true),
                )?;
                bodies.push(body);
                let lean = rotation * Vec3::Z * (OFFSETS[i].y - OFFSETS[0].y);
                world.set_body_velocity(
                    body,
                    Velocity {
                        linear: V::from_array((velocity + lean).to_array()),
                        angular: V::from_array((rotation * Vec3::X).to_array()),
                    },
                )?;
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
        Ok(Self {
            identity,
            born: tick,
            root,
            bodies: Some(bodies.try_into().expect("one body per part")),
            previous: initial,
            current: initial,
        })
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
            if !p.is_finite()
                || !q.is_finite()
                || p.distance_squared(self.root.w_axis.truncate()) > 36.0
            {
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

#[derive(Clone, Debug, Default)]
pub(crate) struct Ragdolls {
    corpses: BTreeMap<usize, Corpse>,
    deaths: Option<u64>,
}

impl Ragdolls {
    pub fn clear(&mut self, world: &mut dyn PhysicsWorld) {
        for corpse in self.corpses.values_mut() {
            corpse.release(world);
        }
        *self = Self::default();
    }

    pub fn after_tick(&mut self, world: &mut WorldSim) {
        self.corpses.retain(|&slot, corpse| {
            let valid =
                world.agent_identity(slot) == Some(corpse.identity) && !world.agent_alive(slot);
            if valid && corpse.update(&mut world.physics, world.tick) {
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

    pub fn pose(&self, slot: usize, identity: (u32, u32), tick: u64, alpha: f32) -> Option<Pose> {
        let corpse = self.corpses.get(&slot)?;
        if corpse.identity != identity {
            return None;
        }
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
