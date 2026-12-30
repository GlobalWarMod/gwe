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
const THROW_ITEMS: &[(&str, f32)] = &[("grenade_rgd5", 4.), ("grenade_f1", 5.)];

#[derive(Clone, Debug, Default)]
pub(super) struct Grenades {
    pending: VecDeque<SharedActor>,
    active: Vec<Grenade>,
    blasts: Vec<Blast>,
    effects: Vec<Vec3>,
}

#[derive(Clone, Debug)]
struct Grenade {
    body: BodyId,
    remaining: u16,
    owner: SharedActor,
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
        let mut grenades = Self::default();
        for entry in saved {
            let owner = owner.ok_or("saved grenades require a local actor")?.clone();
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
                owner,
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
            self.pending.push_back(actor);
        }
    }

    pub fn clear(&mut self, world: &mut dyn PhysicsWorld) {
        for grenade in self.active.drain(..) {
            let _ = world.remove_body(grenade.body);
        }
        *self = Self::default();
    }

    pub fn tick(&mut self, world: &mut dyn PhysicsWorld, aim: Option<WeaponAim>) {
        self.blasts.clear();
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
                if let Some(aim) = aim {
                    let eye = Vec3::from_array(aim.origin);
                    grenade
                        .owner
                        .change_hp(-blast.strength(world, eye, None) * 120.);
                }
                self.blasts.push(blast);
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
        if world.set_body_velocity(body, velocity).is_err() || !inventory.remove(section, 1) {
            let _ = world.remove_body(body);
            return None;
        }
        Some(Grenade {
            body,
            remaining: FUSE_TICKS,
            owner: actor,
            radius,
        })
    }

    pub fn apply_blasts(&mut self, world: &mut gwe_headless::sim::WorldSim) {
        for blast in self.blasts.drain(..) {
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

    pub fn render(&mut self, renderer: &mut Renderer) {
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
        grenades.tick(&mut world, Some(aim(0.)));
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
            grenades.tick(&mut world, Some(aim(-20.)));
        }
        assert_eq!(world.body_count(), 1);
        grenades.tick(&mut world, Some(aim(-20.)));
        assert_eq!(world.body_count(), 0);
        assert_eq!(grenades.blasts.len(), 1);
        grenades.tick(&mut world, Some(aim(-20.)));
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
        grenades.tick(&mut world, Some(aim(0.)));
        world.step(1. / 60.);
        for _ in 0..FUSE_TICKS {
            grenades.tick(&mut world, Some(aim(-1.)));
        }
        assert!(world.body_velocity(crate_body).unwrap().linear.z > 0.);
        assert!(actor.snapshot().hp < 100.);
        assert_eq!(world.body_count(), 1);
        grenades.queue(actor);
        grenades.tick(&mut world, Some(aim(0.)));
        assert_eq!(world.body_count(), 2);
        grenades.clear(&mut world);
        assert!(grenades.active.is_empty());
        assert!(grenades.effects.is_empty());
        assert_eq!(world.body_count(), 1);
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
