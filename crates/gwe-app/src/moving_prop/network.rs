use super::{grenades::GrenadeSnapshot, persistence::read_error, Prop, Props, MAX_INTERACTIVE_PROPS};
use crate::weapon_app::WeaponAim;
use glam::Quat;
use gwe_net::PeerId;
use gwe_physics::{BodyDesc, BodyId, BodyKind, ColliderShape, PhysicsWorld, Transform, Vec3};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_save::{Reader, Writer};
use std::collections::BTreeMap;

const VERSION: &[u8] = b"PRP4";
const DOOR_OPENED: u8 = 0x80;

#[derive(Clone, Copy)]
enum State {
    Door { opened: bool, tick: u8 },
    Crate(Transform),
}

struct Snapshot {
    states: BTreeMap<u64, State>,
    holders: Vec<PeerId>,
    grenades: GrenadeSnapshot,
}

impl Props {
    /// Complete level-local snapshot. An interactive door needs only its
    /// phase and target because both peers use the same hinge geometry.
    pub fn encode_network_state(&self, world: &dyn PhysicsWorld) -> Result<Vec<u8>, String> {
        if self.bodies.len() > MAX_INTERACTIVE_PROPS {
            return Err("too many network props".into());
        }
        let mut writer = Writer::from_vec(VERSION.to_vec());
        writer.u16(self.bodies.len() as u16);
        for prop in &self.bodies {
            writer.u32(u32::try_from(prop.spawn).map_err(|e| e.to_string())?);
            writer.bool(prop.door);
            if prop.door {
                if prop.tick > 60 {
                    return Err("invalid network door phase".into());
                }
                writer.u8(prop.tick as u8 | if prop.opened { DOOR_OPENED } else { 0 });
            } else {
                let pose = prop.network_pose(world)?;
                for value in pose
                    .position
                    .to_array()
                    .into_iter()
                    .chain(pose.rotation.to_array())
                {
                    writer.f32(value);
                }
            }
        }
        writer.u16(self.remote_grabs.len() as u16);
        for peer in self.remote_grabs.keys() {
            writer.u16(peer.raw());
        }
        if let Some(grenades) = &self.grenades {
            grenades.encode_network(world, &mut writer)?;
        } else {
            writer.u8(0);
            writer.u8(0);
        }
        Ok(writer.into_vec())
    }

    /// The caller orders snapshots and filters them to the active level.
    #[cfg(test)]
    pub fn apply_network_state(
        &mut self,
        world: &mut RapierPhysicsWorld,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.apply_timed_network_state(world, bytes, None)
    }

    pub fn apply_timed_network_state(
        &mut self,
        world: &mut RapierPhysicsWorld,
        bytes: &[u8],
        audio_window: Option<(u64, u64)>,
    ) -> Result<(), String> {
        let Snapshot { states, holders, grenades } = self.decode_network_state(bytes)?;
        if let Some((_, now)) = audio_window {
            grenades.validate_clock(now)?;
        }
        for prop in &mut self.bodies {
            let (pose, opened, tick) = match states[&prop.spawn] {
                State::Door { opened, tick } => {
                    (prop.hinge_pose(f32::from(tick)), opened, u64::from(tick))
                }
                State::Crate(pose) => (pose, false, 0),
            };
            install_replica(world, &mut prop.body, prop.half.to_array(), pose)?;
            prop.opened = opened;
            prop.tick = tick;
        }
        self.held = None;
        self.replica_holders = holders;
        if let Some(state) = &mut self.grenades {
            state.apply_network(grenades, audio_window);
        }
        Ok(())
    }

    fn decode_network_state(&self, bytes: &[u8]) -> Result<Snapshot, String> {
        let bytes = bytes
            .strip_prefix(VERSION)
            .ok_or("invalid network prop version")?;
        let mut reader = Reader::new(bytes);
        let count = usize::from(reader.u16().map_err(read_error)?);
        if count > MAX_INTERACTIVE_PROPS || count != self.bodies.len() {
            return Err("network prop count differs from the level".into());
        }
        let mut states = BTreeMap::new();
        for _ in 0..count {
            let spawn = u64::from(reader.u32().map_err(read_error)?);
            let door = reader.bool().map_err(read_error)?;
            let state = if door {
                let packed = reader.u8().map_err(read_error)?;
                let tick = packed & !DOOR_OPENED;
                if tick > 60 {
                    return Err("invalid network door phase".into());
                }
                State::Door {
                    opened: packed & DOOR_OPENED != 0,
                    tick,
                }
            } else {
                let mut values = [0.; 7];
                for value in &mut values {
                    *value = reader.f32().map_err(read_error)?;
                }
                let [x, y, z, qx, qy, qz, qw] = values;
                let rotation = Quat::from_xyzw(qx, qy, qz, qw);
                if values.iter().any(|v| !v.is_finite())
                    || (rotation.length_squared() - 1.).abs() > 0.001
                {
                    return Err("invalid network prop pose".into());
                }
                State::Crate(Transform::new(
                    Vec3::new(x, y, z),
                    gwe_physics::Quat::from_array([qx, qy, qz, qw]),
                ))
            };
            if states.insert(spawn, state).is_some() {
                return Err("duplicate network prop spawn".into());
            }
        }
        let holder_count = usize::from(reader.u16().map_err(read_error)?);
        if holder_count > states.values().filter(|state| matches!(state, State::Crate(_))).count() {
            return Err("invalid prop holder count".into());
        }
        let mut holders = Vec::with_capacity(holder_count);
        for _ in 0..holder_count {
            let peer = PeerId::new(reader.u16().map_err(read_error)?);
            if !peer.is_client() || holders.last().is_some_and(|last| *last >= peer) {
                return Err("invalid prop holder".into());
            }
            holders.push(peer);
        }
        let grenades = GrenadeSnapshot::decode(&mut reader)?;
        if !reader.is_empty()
            || self.bodies.iter().any(|prop| {
                !states
                    .get(&prop.spawn)
                    .is_some_and(|state| prop.door == matches!(state, State::Door { .. }))
            })
        {
            return Err("network prop snapshot differs from the level".into());
        }
        Ok(Snapshot { states, holders, grenades })
    }

    /// Publish the level's initial or restored poses before the first snapshot.
    pub fn install_network_colliders(
        &mut self,
        world: &mut RapierPhysicsWorld,
    ) -> Result<(), String> {
        for prop in &mut self.bodies {
            let pose = prop.network_pose(world)?;
            install_replica(world, &mut prop.body, prop.half.to_array(), pose)?;
        }
        self.held = None;
        self.remote_grabs.clear();
        self.replica_holders.clear();
        Ok(())
    }

    /// The target world and this Props instance share a level lifetime.
    pub fn sync_server_colliders(
        &mut self,
        source: &dyn PhysicsWorld,
        target: &mut RapierPhysicsWorld,
    ) -> Result<(), String> {
        for prop in &mut self.bodies {
            let pose = prop.network_pose(source)?;
            install_replica(target, &mut prop.server_body, prop.half.to_array(), pose)?;
        }
        Ok(())
    }

    pub fn network_interaction_target(
        &self,
        world: &dyn PhysicsWorld,
        aim: WeaponAim,
    ) -> Option<u32> {
        let (index, _) = self.interaction_target(world, aim)?;
        u32::try_from(self.bodies[index].spawn).ok()
    }

    pub fn replica_is_holding(&self, peer: PeerId) -> bool {
        self.replica_holders.contains(&peer)
    }

    pub fn interact_remote(
        &mut self,
        world: &dyn PhysicsWorld,
        peer: PeerId,
        expected_spawn: u32,
        aim: WeaponAim,
    ) -> bool {
        if self.remote_grabs.contains_key(&peer) {
            return false;
        }
        let Some((index, hit)) = self.interaction_target(world, aim) else {
            return false;
        };
        let prop = &mut self.bodies[index];
        if prop.spawn != u64::from(expected_spawn) {
            return false;
        }
        if prop.door {
            prop.opened = !prop.opened;
            return true;
        }
        if let Some(grab) = self.try_grab(world, hit, index) {
            self.remote_grabs.insert(peer, grab);
            return true;
        }
        false
    }

    pub fn clear_remote_grabs(&mut self) {
        self.remote_grabs.clear();
    }

    pub fn release_remote(&mut self, peer: PeerId) {
        self.remote_grabs.remove(&peer);
    }

    pub fn carry_remote(
        &mut self,
        world: &mut RapierPhysicsWorld,
        mut aim_for_peer: impl FnMut(PeerId) -> Option<WeaponAim>,
    ) -> Result<(), String> {
        let mut error = None;
        self.remote_grabs.retain(|&peer, grab| {
            let Some(aim) = aim_for_peer(peer) else {
                return false;
            };
            match Self::carry_grab(&self.bodies, world, *grab, aim) {
                Ok(held) => held,
                Err(failure) => {
                    error.get_or_insert(failure);
                    false
                }
            }
        });
        error.map_or(Ok(()), Err)
    }
}

impl Prop {
    fn network_pose(&self, world: &dyn PhysicsWorld) -> Result<Transform, String> {
        match self.body {
            Some(body) => world
                .body_transform(body)
                .ok_or_else(|| "missing prop body".into()),
            None if self.door => Ok(self.hinge_pose(self.tick as f32)),
            None => Ok(Transform::new(
                Vec3::from_array(self.center.to_array()),
                gwe_physics::Quat::IDENTITY,
            )),
        }
    }
}

fn install_replica(
    world: &mut RapierPhysicsWorld,
    slot: &mut Option<BodyId>,
    half: [f32; 3],
    pose: Transform,
) -> Result<(), String> {
    let old = slot.filter(|&id| world.body_kind(id).is_some());
    if let Some(id) = old.filter(|&id| world.body_kind(id) == Some(BodyKind::Kinematic)) {
        return world
            .publish_kinematic_pose(id, pose)
            .map_err(|e| e.to_string());
    }
    let body = world
        .add_body(
            &BodyDesc::kinematic(ColliderShape::box_shape(Vec3::from_array(half)))
                .at(pose.position)
                .with_rotation(pose.rotation),
        )
        .map_err(|e| e.to_string())?;
    if let Err(error) = world.publish_kinematic_pose(body, pose) {
        let _ = world.remove_body(body);
        return Err(error.to_string());
    }
    // A client may still have the dynamic body installed by archive restore.
    if let Some(old) = old {
        world.remove_body(old).map_err(|e| e.to_string())?;
    }
    *slot = Some(body);
    Ok(())
}
