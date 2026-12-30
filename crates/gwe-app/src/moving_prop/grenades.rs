use super::persistence::{read_error, Motion};
use crate::{weapon_app::WeaponAim, Renderer};
use glam::Vec3;
use gwe_lua_api::SharedActor;
use gwe_physics::{BodyDesc, BodyId, BodyKind, ColliderShape, PhysicsWorld, Vec3 as V, Velocity};
use gwe_save::{Reader, Writer};
use std::collections::VecDeque;

const MAX_ACTIVE: usize = 8;
const FUSE_TICKS: u16 = 150;
const RADIUS: f32 = 0.065;
const BLAST_HISTORY_TICKS: u16 = 30;
const MAX_BLAST_AGE_MS: u64 = 250;
const THROW_ITEMS: &[(&str, f32)] = &[("grenade_rgd5", 4.), ("grenade_f1", 5.)];

#[derive(Clone, Debug, Default)]
pub(super) struct Grenades {
    local_actor: Option<SharedActor>,
    pending: VecDeque<SharedActor>,
    active: Vec<Grenade>,
    blasts: Vec<Blast>,
    effects: Vec<Vec3>,
    audio_effects: Vec<([f32; 3], Option<(f32, bool)>)>,
    received_snapshot: bool,
    recent_blasts: VecDeque<(u16, u64, u64, Vec3)>,
    serial: u64,
    last_blast: u64,
    replicas: Vec<Vec3>,
}

#[derive(Clone, Debug)]
struct Grenade {
    body: BodyId,
    remaining: u16,
    radius: f32,
}

pub(super) struct SavedGrenade {
    remaining: u16,
    radius: f32,
    motion: Motion,
}

#[derive(Clone, Copy, Debug)]
struct Blast {
    center: Vec3,
    radius: f32,
}

impl Grenades {
    pub fn encode(&self, world: &dyn PhysicsWorld, w: &mut Writer) -> Result<(), String> {
        w.u16(self.active.len() as u16);
        for grenade in &self.active {
            w.u16(grenade.remaining);
            w.f32(grenade.radius);
            Motion::capture(world, grenade.body)?.write(w);
        }
        Ok(())
    }

    pub fn decode(r: &mut Reader<'_>) -> Result<Vec<SavedGrenade>, String> {
        let count = usize::from(r.u16().map_err(read_error)?);
        if count > MAX_ACTIVE {
            return Err("too many active grenades".into());
        }
        (0..count)
            .map(|_| {
                let remaining = r.u16().map_err(read_error)?;
                let radius = r.f32().map_err(read_error)?;
                if !(1..=FUSE_TICKS).contains(&remaining)
                    || !THROW_ITEMS.iter().any(|&(_, allowed)| radius == allowed)
                {
                    return Err("invalid grenade fuse or radius".into());
                }
                Ok(SavedGrenade {
                    remaining,
                    radius,
                    motion: Motion::read(r)?,
                })
            })
            .collect()
    }

    pub fn restore(
        world: &mut dyn PhysicsWorld,
        saved: Vec<SavedGrenade>,
        owner: Option<&SharedActor>,
    ) -> Result<Self, String> {
        if !saved.is_empty() && owner.is_none() {
            return Err("saved grenades require a local actor".into());
        }
        let mut grenades = Self { local_actor: owner.cloned(), ..Self::default() };
        for entry in saved {
            let body = match entry.motion.install(world, Self::descriptor()) {
                Ok(body) => body,
                Err(error) => {
                    grenades.clear(world);
                    return Err(error);
                }
            };
            grenades.active.push(Grenade {
                body,
                remaining: entry.remaining,
                radius: entry.radius,
            });
        }
        Ok(grenades)
    }

    fn descriptor() -> BodyDesc {
        BodyDesc::dynamic(ColliderShape::sphere(RADIUS))
            .with_ccd()
            .with_mass(0.35)
            .with_material(0.55, 0.42)
            .with_damping(0.1, 0.4)
    }

    pub fn queue(&mut self, actor: SharedActor) {
        if self.pending.len() + self.active.len() < MAX_ACTIVE {
            self.local_actor = Some(actor.clone());
            self.pending.push_back(actor);
        }
    }

    pub fn clear(&mut self, world: &mut dyn PhysicsWorld) {
        for grenade in self.active.drain(..) {
            let _ = world.remove_body(grenade.body);
        }
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn tick(
        &mut self,
        world: &mut dyn PhysicsWorld,
        aim: Option<WeaponAim>,
        local_actor: Option<&SharedActor>,
    ) {
        self.tick_at(world, aim, local_actor, 0);
    }

    pub fn tick_at(
        &mut self,
        world: &mut dyn PhysicsWorld,
        aim: Option<WeaponAim>,
        local_actor: Option<&SharedActor>,
        world_ms: u64,
    ) {
        self.blasts.clear();
        let local_actor = local_actor.or(self.local_actor.as_ref());
        for (remaining, _, _, _) in &mut self.recent_blasts {
            *remaining -= 1;
        }
        self.recent_blasts.retain(|(remaining, _, _, _)| *remaining > 0);
        self.active.retain_mut(|grenade| {
            grenade.remaining -= 1;
            if grenade.remaining != 0 {
                return true;
            }
            let pose = world.body_transform(grenade.body);
            if world.remove_body(grenade.body).is_err() {
                return false;
            }
            if let Some(pose) = pose {
                let blast = Blast {
                    center: Vec3::from_array(pose.position.to_array()),
                    radius: grenade.radius,
                };
                blast.push_bodies(world);
                if let (Some(aim), Some(actor)) = (aim, local_actor) {
                    let eye = Vec3::from_array(aim.origin);
                    actor.change_hp(-blast.strength(world, eye, None) * 120.);
                }
                self.blasts.push(blast);
                if self.audio_effects.len() < MAX_ACTIVE {
                    let exposure = aim.map(|aim| blast_exposure(world, blast.center, Vec3::from_array(aim.origin)));
                    self.audio_effects.push((blast.center.to_array(), exposure));
                }
                self.serial += 1;
                if self.recent_blasts.len() == MAX_ACTIVE {
                    self.recent_blasts.pop_front();
                }
                self.recent_blasts.push_back((BLAST_HISTORY_TICKS, self.serial, world_ms, blast.center));
                if self.effects.len() < MAX_ACTIVE {
                    self.effects.push(blast.center);
                }
            }
            false
        });

        if let Some(actor) = self.pending.pop_front() {
            if let Some(aim) = aim {
                if let Some(grenade) = Self::launch(world, actor, aim) {
                    self.active.push(grenade);
                }
            }
        }
    }

    fn launch(world: &mut dyn PhysicsWorld, actor: SharedActor, aim: WeaponAim) -> Option<Grenade> {
        if actor.snapshot().hp <= 0. {
            return None;
        }
        let inventory = actor.inventory();
        let &(section, radius) = THROW_ITEMS
            .iter()
            .find(|(section, _)| inventory.count(section) > 0)?;
        Self::spawn(world, aim, radius, || inventory.remove(section, 1))
    }

    pub fn launch_remote(
        &mut self,
        world: &mut dyn PhysicsWorld,
        aim: WeaponAim,
        host: &mut crate::net_app::NetSession,
        peer: gwe_net::PeerId,
    ) -> bool {
        if self.pending.len() + self.active.len() >= MAX_ACTIVE {
            return false;
        }
        let inventory = host.authority().items().peer_inventory(peer);
        let Some(&(section, radius)) = THROW_ITEMS.iter().find(|(section, _)| {
            inventory.iter().any(|(owned, count)| owned.as_str() == *section && *count > 0)
        }) else {
            return false;
        };
        if let Some(grenade) = Self::spawn(world, aim, radius, || host.consume_prop_item(peer, section)) {
            self.active.push(grenade);
            return true;
        }
        false
    }

    fn spawn(
        world: &mut dyn PhysicsWorld,
        aim: WeaponAim,
        radius: f32,
        consume: impl FnOnce() -> bool,
    ) -> Option<Grenade> {
        let direction = Vec3::from_array(aim.direction).try_normalize()?;
        let eye = Vec3::from_array(aim.origin);
        let release = eye + direction * 0.45;
        if !eye.is_finite()
            || world
                .cast_ray_world(v(eye), v(direction), 0.45 + RADIUS)
                .hit
            || world.capsule_blocked(v(release), RADIUS, RADIUS)
        {
            return None;
        }

        let desc = Self::descriptor().at(v(release));
        let body = world.add_body(&desc).ok()?;
        let velocity = Velocity {
            linear: v(direction * 10. + Vec3::Y * 2.),
            angular: V::new(4., 1., 3.),
        };
        // Roll back the body if either part of the launch fails.
        if world.set_body_velocity(body, velocity).is_err() || !consume() {
            let _ = world.remove_body(body);
            return None;
        }
        Some(Grenade {
            body,
            remaining: FUSE_TICKS,
            radius,
        })
    }

    pub fn apply_blasts(
        &mut self,
        world: &mut gwe_headless::sim::WorldSim,
        mut host: Option<&mut crate::net_app::NetSession>,
    ) {
        for blast in self.blasts.drain(..) {
            if let Some(host) = host.as_deref_mut() {
                host.damage_prop_players(|eye| {
                    blast.strength(&world.physics, Vec3::from_array(eye), None) * 120.
                });
            }
            for index in 0..world.agent_count() {
                if !world.net_agent_alive(index) {
                    continue;
                }
                if let Some(pos) = world.agent_position(index) {
                    let center = Vec3::new(pos.x, pos.y + 0.75, pos.z);
                    let strength = blast.strength(&world.physics, center, None);
                    if strength > 0. {
                        world.apply_physics_damage(index, strength * 120.);
                    }
                }
            }
        }
    }

    pub fn encode_network(&self, world: &dyn PhysicsWorld, w: &mut Writer) -> Result<(), String> {
        w.u8(self.active.len() as u8);
        for grenade in &self.active {
            let pose = world.body_transform(grenade.body).ok_or("missing grenade body")?;
            for value in pose.position.to_array() {
                w.f32(value);
            }
        }
        w.u8(self.recent_blasts.len() as u8);
        for &(_, id, world_ms, center) in &self.recent_blasts {
            w.u64(id);
            w.u64(world_ms);
            for value in center.to_array() {
                w.f32(value);
            }
        }
        Ok(())
    }

    pub fn apply_network(&mut self, snapshot: GrenadeSnapshot, audio_window: Option<(u64, u64)>) {
        self.replicas = snapshot.positions;
        let had_snapshot = std::mem::replace(&mut self.received_snapshot, true);
        for (id, world_ms, center) in snapshot.blasts {
            if id > self.last_blast {
                self.last_blast = id;
                let fresh = audio_window.map_or(had_snapshot, |(start, now)| {
                    world_ms >= start && now.checked_sub(world_ms).is_some_and(|age| age <= MAX_BLAST_AGE_MS)
                });
                if fresh && self.audio_effects.len() < MAX_ACTIVE {
                    self.audio_effects.push((center.to_array(), None));
                }
                if (audio_window.is_none() || fresh) && self.effects.len() < MAX_ACTIVE {
                    self.effects.push(center);
                }
            }
        }
    }

    pub fn drain_audio(&mut self) -> impl Iterator<Item = ([f32; 3], Option<(f32, bool)>)> + '_ {
        self.audio_effects.drain(..)
    }

    pub fn render(&mut self, renderer: &mut Renderer) {
        // A temporary in-flight marker until an item mesh is bound to the grenade.
        for center in &self.replicas {
            let mut effect =
                gwe_render::ImpactFx::new(center.to_array(), [0., 1., 0.], [0.65, 0.8, 0.43]);
            effect.size = 0.13;
            effect.life = 0.04;
            renderer.push_bullet_impact(effect);
        }
        for center in self.effects.drain(..) {
            let mut effect =
                gwe_render::ImpactFx::new(center.to_array(), [0., 1., 0.], [1., 0.57, 0.25]);
            effect.kind = gwe_render::ImpactKind::Sparks;
            effect.size = 2.;
            effect.life = 0.5;
            renderer.push_bullet_impact(effect);
        }
    }
}

#[derive(Default)]
pub(super) struct GrenadeSnapshot {
    positions: Vec<Vec3>,
    blasts: Vec<(u64, u64, Vec3)>,
}

impl GrenadeSnapshot {
    pub fn validate_clock(&self, now: u64) -> Result<(), String> {
        if self.blasts.last().is_some_and(|&(_, time, _)| time > now) {
            return Err("network grenade blast is newer than its snapshot".into());
        }
        Ok(())
    }

    pub fn decode(reader: &mut Reader<'_>) -> Result<Self, String> {
        let count = usize::from(reader.u8().map_err(read_error)?);
        if count > MAX_ACTIVE {
            return Err("too many network grenades".into());
        }
        let mut positions = Vec::with_capacity(count);
        for _ in 0..count {
            positions.push(Self::read_position(reader)?);
        }
        let count = usize::from(reader.u8().map_err(read_error)?);
        if count > MAX_ACTIVE {
            return Err("too many network grenade blasts".into());
        }
        let mut blasts = Vec::with_capacity(count);
        let mut previous = 0;
        let mut previous_ms = 0;
        for _ in 0..count {
            let id = reader.u64().map_err(read_error)?;
            let world_ms = reader.u64().map_err(read_error)?;
            if id <= previous || world_ms < previous_ms {
                return Err("invalid network grenade blast sequence".into());
            }
            blasts.push((id, world_ms, Self::read_position(reader)?));
            previous = id;
            previous_ms = world_ms;
        }
        Ok(Self { positions, blasts })
    }

    fn read_position(reader: &mut Reader<'_>) -> Result<Vec3, String> {
        let x = reader.f32().map_err(read_error)?;
        let y = reader.f32().map_err(read_error)?;
        let z = reader.f32().map_err(read_error)?;
        let position = Vec3::new(x, y, z);
        if !position.is_finite() {
            return Err("invalid network grenade position".into());
        }
        Ok(position)
    }
}

impl Blast {
    fn strength(self, world: &dyn PhysicsWorld, target: Vec3, body: Option<BodyId>) -> f32 {
        let delta = target - self.center;
        let distance = delta.length();
        if !distance.is_finite() || distance >= self.radius {
            return 0.;
        }
        if distance > 0.001 {
            let hit = world.cast_ray_world(v(self.center), v(delta / distance), distance);
            if hit.hit && (body.is_none() || hit.body != body) {
                return 0.;
            }
        }
        1. - distance / self.radius
    }

    fn push_bodies(self, world: &mut dyn PhysicsWorld) {
        for body in world.overlap_sphere(v(self.center), self.radius) {
            if world.body_kind(body) != Some(BodyKind::Dynamic) {
                continue;
            }
            if let Some(pose) = world.body_transform(body) {
                let target = Vec3::from_array(pose.position.to_array());
                let strength = self.strength(world, target, Some(body));
                if strength > 0. {
                    let direction = (target - self.center).try_normalize().unwrap_or(Vec3::Y);
                    let _ =
                        world.apply_impulse(body, v((direction + Vec3::Y * 0.25) * strength * 6.));
                }
            }
        }
    }
}

pub(super) fn blast_exposure(world: &dyn PhysicsWorld, center: Vec3, eye: Vec3) -> (f32, bool) {
    let distance = center.distance(eye);
    let blocked = distance < 70. && crate::sim_app::acoustic_blocked(world, center, eye);
    let exposure = if blocked { 0. } else { (1. - distance / 5.).clamp(0., 1.) };
    (exposure, blocked)
}

fn v(p: Vec3) -> V {
    V::from_array(p.to_array())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_lua_api::{ActorState, SharedInventory};
    use gwe_physics_rapier::RapierPhysicsWorld;

    fn actor() -> SharedActor {
        let inventory = SharedInventory::empty();
        inventory.add("grenade_rgd5", 1);
        SharedActor::new(
            ActorState {
                hp: 100.,
                max_hp: 100.,
                stamina: 100.,
                max_stamina: 100.,
                ammo: 0,
                max_ammo: 0,
            },
            inventory,
        )
    }

    fn aim(x: f32) -> WeaponAim {
        WeaponAim {
            origin: [x, 0., 0.],
            direction: [1., 0., 0.],
        }
    }

    #[test]
    fn grenade_charges_once_and_removes_its_body_on_the_fuse_tick() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut grenades = Grenades::default();
        let actor = actor();
        grenades.queue(actor.clone());
        grenades.tick(&mut world, Some(aim(0.)), None);
        assert_eq!(actor.inventory().count("grenade_rgd5"), 0);
        assert_eq!(world.body_count(), 1);
        assert!(
            world
                .body_velocity(grenades.active[0].body)
                .unwrap()
                .linear
                .x
                > 0.
        );
        for _ in 1..FUSE_TICKS {
            grenades.tick(&mut world, Some(aim(-20.)), None);
        }
        assert_eq!(world.body_count(), 1);
        grenades.tick(&mut world, Some(aim(-20.)), None);
        assert_eq!(world.body_count(), 0);
        assert_eq!(grenades.blasts.len(), 1);
        grenades.tick(&mut world, Some(aim(-20.)), None);
        assert!(grenades.blasts.is_empty());
    }

    #[test]
    fn grenade_blast_moves_exposed_body_and_reset_clears_a_live_grenade() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let crate_body = world
            .add_body(
                &BodyDesc::dynamic(ColliderShape::cuboid(0.1, 0.1, 0.1))
                    .with_mass(1.)
                    .at(V::new(0., 0., 1.)),
            )
            .unwrap();
        let mut grenades = Grenades::default();
        let actor = actor();
        actor.inventory().add("grenade_rgd5", 1);
        grenades.queue(actor.clone());
        grenades.tick(&mut world, Some(aim(0.)), None);
        world.step(1. / 60.);
        for _ in 0..FUSE_TICKS {
            grenades.tick(&mut world, Some(aim(-1.)), None);
        }
        assert!(world.body_velocity(crate_body).unwrap().linear.z > 0.);
        assert!(actor.snapshot().hp < 100.);
        assert_eq!(world.body_count(), 1);
        grenades.queue(actor);
        grenades.tick(&mut world, Some(aim(0.)), None);
        assert_eq!(world.body_count(), 2);
        grenades.clear(&mut world);
        assert!(grenades.active.is_empty());
        assert!(grenades.effects.is_empty());
        assert_eq!(world.body_count(), 1);
    }

    #[test]
    fn remote_grenade_damages_the_exposed_local_actor_once() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let actor = actor();
        let mut grenade = Grenades::spawn(&mut world, aim(0.), 4., || true).unwrap();
        grenade.remaining = 1;
        let mut grenades = Grenades::default();
        grenades.active.push(grenade);
        grenades.tick(&mut world, Some(aim(-1.)), Some(&actor));
        let hp = actor.snapshot().hp;
        assert!(hp > 0. && hp < 100.);
        grenades.tick(&mut world, Some(aim(-1.)), Some(&actor));
        assert_eq!(actor.snapshot().hp, hp);
        assert_eq!(actor.inventory().count("grenade_rgd5"), 1);
    }

    #[test]
    fn first_timed_snapshot_plays_only_fresh_blasts_since_join() {
        let old = Vec3::X;
        let before_join = Vec3::Y;
        let fresh = Vec3::Z;
        let snapshot = || GrenadeSnapshot {
            positions: Vec::new(),
            blasts: vec![(1, 200, old), (2, 400, before_join), (3, 500, fresh)],
        };
        assert!(snapshot().validate_clock(499).is_err());
        let mut client = Grenades::default();
        client.apply_network(snapshot(), Some((450, 600)));
        assert_eq!(client.effects, [fresh]);
        assert_eq!(client.drain_audio().collect::<Vec<_>>(), [(fresh.to_array(), None)]);
        client.apply_network(snapshot(), Some((450, 610)));
        assert_eq!(client.drain_audio().count(), 0);

        let mut delayed = Grenades::default();
        delayed.apply_network(snapshot(), Some((0, 800)));
        assert!(delayed.effects.is_empty());
        assert_eq!(delayed.drain_audio().count(), 0);
    }

    #[test]
    fn network_grenade_snapshots_are_visual_only_and_do_not_repeat_blasts() {
        fn sync(host: &Grenades, world: &dyn PhysicsWorld, client: &mut Grenades) {
            let mut writer = Writer::from_vec(Vec::new());
            host.encode_network(world, &mut writer).unwrap();
            let bytes = writer.into_vec();
            let mut reader = Reader::new(&bytes);
            let snapshot = GrenadeSnapshot::decode(&mut reader).unwrap();
            assert!(reader.is_empty());
            client.apply_network(snapshot, None);
        }

        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut host = Grenades::default();
        let mut client = Grenades::default();
        let actor = actor();
        host.queue(actor.clone());
        host.tick(&mut world, Some(aim(0.)), None);
        sync(&host, &world, &mut client);
        assert_eq!(actor.inventory().count("grenade_rgd5"), 0);
        assert_eq!(client.replicas.len(), 1);
        assert!(client.active.is_empty());
        assert!(client.effects.is_empty());

        for _ in 0..FUSE_TICKS {
            host.tick(&mut world, None, None);
        }
        assert_eq!(world.body_count(), 0);
        sync(&host, &world, &mut client);
        assert!(client.replicas.is_empty());
        assert_eq!(client.effects.len(), 1);
        assert!(client.blasts.is_empty());
        client.effects.clear();
        sync(&host, &world, &mut client);
        assert!(client.effects.is_empty());
    }

    #[test]
    fn grenade_network_snapshot_rejects_nonfinite_positions() {
        let mut writer = Writer::from_vec(Vec::new());
        writer.u8(1);
        writer.f32(f32::NAN);
        writer.f32(0.);
        writer.f32(0.);
        writer.u8(0);
        assert!(GrenadeSnapshot::decode(&mut Reader::new(&writer.into_vec())).is_err());
    }

    #[test]
    fn wall_blocks_release_and_shields_blast_targets() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.05, 2., 2.)).at(V::new(0.3, 0., 0.)),
            )
            .unwrap();
        world.step(1. / 60.);
        let actor = actor();
        assert!(Grenades::launch(&mut world, actor.clone(), aim(0.)).is_none());
        assert_eq!(actor.inventory().count("grenade_rgd5"), 1);
        assert_eq!(world.body_count(), 1);
        let blast = Blast {
            center: Vec3::ZERO,
            radius: 4.,
        };
        assert_eq!(blast.strength(&world, Vec3::X, None), 0.);
        assert_eq!(blast.strength(&world, -Vec3::X, None), 0.75);
    }
}
