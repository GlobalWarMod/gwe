use super::{Props, MAX_INTERACTIVE_PROPS};
use gwe_lua_api::SharedActor;
use gwe_physics::{BodyDesc, BodyId, PhysicsWorld, Quat, Transform, Vec3, Velocity};
use gwe_save::{Reader, SaveError, Writer};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct Motion {
    pub pose: Transform,
    pub velocity: Velocity,
}

impl Motion {
    pub fn capture(world: &dyn PhysicsWorld, body: BodyId) -> Result<Self, String> {
        Ok(Self {
            pose: world.body_transform(body).ok_or("missing physics body")?,
            velocity: world.body_velocity(body).ok_or("missing body velocity")?,
        })
    }

    pub fn install(self, world: &mut dyn PhysicsWorld, desc: BodyDesc) -> Result<BodyId, String> {
        let body = world
            .add_body(
                &desc
                    .at(self.pose.position)
                    .with_rotation(self.pose.rotation),
            )
            .map_err(|e| e.to_string())?;
        if let Err(e) = world.set_body_velocity(body, self.velocity) {
            let _ = world.remove_body(body);
            return Err(e.to_string());
        }
        Ok(body)
    }

    pub fn write(self, w: &mut Writer) {
        for value in self
            .pose
            .position
            .to_array()
            .into_iter()
            .chain(self.pose.rotation.to_array())
            .chain(self.velocity.linear.to_array())
            .chain(self.velocity.angular.to_array())
        {
            w.f32(value);
        }
    }

    pub fn read(r: &mut Reader<'_>) -> Result<Self, String> {
        let mut values = [0.; 13];
        for value in &mut values {
            *value = r.f32().map_err(read_error)?;
        }
        let [x, y, z, qx, qy, qz, qw, vx, vy, vz, ax, ay, az] = values;
        let length = qx * qx + qy * qy + qz * qz + qw * qw;
        if values.iter().any(|v| !v.is_finite()) || (length - 1.).abs() > 0.001 {
            return Err("invalid physics transform or velocity".into());
        }
        Ok(Self {
            pose: Transform::new(Vec3::new(x, y, z), Quat::from_array([qx, qy, qz, qw])),
            velocity: Velocity {
                linear: Vec3::new(vx, vy, vz),
                angular: Vec3::new(ax, ay, az),
            },
        })
    }
}

pub(super) fn read_error(error: SaveError) -> String {
    error.to_string()
}

enum PropState {
    Door { opened: bool, tick: u64 },
    Dynamic(Motion),
}

#[derive(Default)]
pub(crate) struct PhysicsState {
    props: BTreeMap<u64, PropState>,
    grenades: Vec<super::grenades::SavedGrenade>,
}

impl PhysicsState {
    pub fn decode(bytes: &[u8], props: &Props, has_actor: bool) -> Result<Self, String> {
        Self::read(bytes, Some(props), has_actor)
    }

    pub fn validate_archive(bytes: &[u8]) -> Result<(), String> {
        Self::read(bytes, None, true).map(drop)
    }

    fn doors_only(&self) -> bool {
        self.grenades.is_empty()
            && self.props.values().all(|state| matches!(state, PropState::Door { .. }))
    }

    /// An empty archive means that the host has never visited this level.
    pub fn encode_travel_doors(archive: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut bytes = b"DOR1".to_vec();
        if let Some(archive) = archive {
            if !Self::read(archive, None, false)?.doors_only() {
                return Err("unsupported non-door travel physics".into());
            }
            bytes.extend_from_slice(archive);
        }
        Ok(bytes)
    }

    pub fn decode_travel_doors(bytes: &[u8], props: &Props) -> Result<Self, String> {
        if !props.travel_doors_only() {
            return Err("destination contains unsupported travel physics".into());
        }
        let bytes = bytes.strip_prefix(b"DOR1").ok_or("invalid travel door version")?;
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let state = Self::decode(bytes, props, false)?;
        if !state.doors_only() {
            return Err("unsupported non-door travel physics".into());
        }
        Ok(state)
    }

    fn read(bytes: &[u8], props: Option<&Props>, has_actor: bool) -> Result<Self, String> {
        let mut r = Reader::new(bytes);
        let count = usize::from(r.u16().map_err(read_error)?);
        if count > MAX_INTERACTIVE_PROPS || props.is_some_and(|p| count != p.bodies.len()) {
            return Err("interactive physics prop count differs from the level".into());
        }
        let mut states = BTreeMap::new();
        for _ in 0..count {
            let id = r.u64().map_err(read_error)?;
            let door = r.bool().map_err(read_error)?;
            if props.is_some_and(|p| !p.bodies.iter().any(|p| p.spawn == id && p.door == door)) {
                return Err(format!(
                    "interactive physics spawn {id} differs from the level"
                ));
            }
            let state = if door {
                let opened = r.bool().map_err(read_error)?;
                let tick = u64::from(r.u16().map_err(read_error)?);
                if tick > 60 {
                    return Err("invalid interactive door phase".into());
                }
                PropState::Door { opened, tick }
            } else {
                PropState::Dynamic(Motion::read(&mut r)?)
            };
            if states.insert(id, state).is_some() {
                return Err(format!("duplicate interactive physics spawn {id}"));
            }
        }
        let grenades = super::grenades::Grenades::decode(&mut r)?;
        if !grenades.is_empty() && !has_actor {
            return Err("saved grenades require a local actor".into());
        }
        if !r.is_empty() {
            return Err("trailing bytes in interactive physics section".into());
        }
        Ok(Self {
            props: states,
            grenades,
        })
    }
}

impl Props {
    pub fn travel_doors_only(&self) -> bool {
        self.persistent() && self.bodies.iter().all(|body| body.door)
    }

    // Doors keep their archived obstruction while the offline simulation catches up.
    // Dynamic bodies and their timers resume when the destination becomes active.
    pub fn stage_offline_doors(
        &mut self,
        world: &mut gwe_headless::sim::WorldSim,
        state: &PhysicsState,
    ) -> Result<(), String> {
        for door in self.bodies.iter_mut().filter(|p| p.door) {
            if let Some(PropState::Door { opened, tick }) = state.props.get(&door.spawn) {
                door.opened = *opened;
                door.npc_opening_since = None;
                door.tick = *tick;
            }
            let pose = door.hinge_pose(door.tick as f32);
            door.body = Some(
                world
                    .physics
                    .add_body(&door.descriptor().at(pose.position).with_rotation(pose.rotation))
                    .map_err(|e| e.to_string())?,
            );
        }
        self.sync_passages(world);
        Ok(())
    }

    pub fn persistent(&self) -> bool {
        self.grenades.is_some()
    }

    pub fn encode_state(&self, world: &dyn PhysicsWorld) -> Result<Vec<u8>, String> {
        let mut w = Writer::new();
        w.u16(self.bodies.len() as u16);
        for p in &self.bodies {
            w.u64(p.spawn);
            w.bool(p.door);
            if p.door {
                w.bool(p.opened);
                w.u16(p.tick as u16);
            } else {
                let motion = match p.body {
                    Some(body) => Motion::capture(world, body)?,
                    None => Motion {
                        pose: Transform::new(Vec3::from_array(p.center.to_array()), Quat::IDENTITY),
                        velocity: Velocity {
                            linear: Vec3::ZERO,
                            angular: Vec3::ZERO,
                        },
                    },
                };
                motion.write(&mut w);
            }
        }
        self.grenades
            .as_ref()
            .expect("interactive props")
            .encode(world, &mut w)?;
        let bytes = w.into_vec();
        PhysicsState::decode(&bytes, self, true)?;
        Ok(bytes)
    }

    pub fn restore_state(
        &mut self,
        world: &mut dyn PhysicsWorld,
        state: PhysicsState,
        actor: Option<&SharedActor>,
    ) -> Result<(), String> {
        let mut installed = Vec::with_capacity(self.bodies.len());
        let build = (|| {
            for p in &self.bodies {
                let desc = p.descriptor();
                let (body, opened, tick) = match state.props.get(&p.spawn) {
                    Some(PropState::Door { opened, tick }) => {
                        let pose = p.hinge_pose(*tick as f32);
                        let id = world
                            .add_body(&desc.at(pose.position).with_rotation(pose.rotation))
                            .map_err(|e| e.to_string())?;
                        (id, *opened, *tick)
                    }
                    Some(PropState::Dynamic(motion)) => (motion.install(world, desc)?, false, 0),
                    None => (world.add_body(&desc).map_err(|e| e.to_string())?, false, 0),
                };
                installed.push((body, opened, tick));
            }
            super::grenades::Grenades::restore(world, state.grenades, actor)
        })();
        let grenades = match build {
            Ok(grenades) => grenades,
            Err(error) => {
                for (id, _, _) in installed {
                    let _ = world.remove_body(id);
                }
                return Err(error);
            }
        };
        self.held = None;
        self.remote_grabs.clear();
        self.replica_holders.clear();
        self.ragdolls.clear(world);
        self.grenades
            .as_mut()
            .expect("interactive props")
            .clear(world);
        self.grenades = Some(grenades);
        for (p, (body, opened, tick)) in self.bodies.iter_mut().zip(installed) {
            if let Some(old) = p.body.replace(body) {
                let _ = world.remove_body(old);
            }
            p.opened = opened;
            p.npc_opening_since = None;
            p.tick = tick;
            p.passage = None;
            p.passage_pose = None;
            p.previous = None;
        }
        Ok(())
    }
}
