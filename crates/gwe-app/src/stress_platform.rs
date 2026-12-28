//! Offline fixture for measuring stance drift on a moving support.
//! Uses the standalone level world and the otherwise idle NPC mesh slot.
use crate::{player::PlayerSystem, rerr, Config};
use gwe_physics::{BodyDesc, BodyId, ColliderShape, PhysicsWorld, Quat, Transform, Vec3};
use gwe_render::{Renderer, SkinnedInstance, SkinnedMesh, SkinnedVertex, WorldTexture};

pub(super) fn validate(cfg: &Config) -> Result<(), String> {
    if cfg.stress_platform
        && (!cfg.headless
            || !cfg.play
            || !cfg.body_rig
            || cfg.sim
            || cfg.npcs != 0
            || cfg.net_host
            || cfg.net_connect.is_some()
            || cfg.load.is_some()
            || cfg.save.is_some())
    {
        return Err("--stress-platform requires offline --headless --play --body-rig --npcs 0 without simulation or saves".into());
    }
    Ok(())
}

pub(super) struct Platform {
    body: BodyId,
    center: Vec3,
}

const HALF_HEIGHT: f32 = 0.06;
const HALF_WIDTH: f32 = 1.0;

impl Platform {
    fn insert(world: &mut dyn PhysicsWorld, feet: Vec3) -> Result<Self, String> {
        // Put the top in the spawn clearance, above the static surface.
        let center = feet - Vec3::Y * (HALF_HEIGHT + 0.005);
        let shape = ColliderShape::cuboid(HALF_WIDTH, HALF_HEIGHT, HALF_WIDTH);
        let body = world
            .add_body(&BodyDesc::kinematic(shape).at(center))
            .map_err(|e| format!("platform: {e}"))?;
        Ok(Self { body, center })
    }

    pub(super) fn attach(
        player: &mut PlayerSystem,
        renderer: &mut Renderer,
    ) -> Result<Self, String> {
        let feet = Vec3::from_array(player.controller.player.position.to_array());
        let world = player
            .physics_world_mut(None)
            .ok_or("platform: no local world")?;
        let platform = Self::insert(world, feet)?;
        let vertices = [[0., 0.], [0., 1.], [1., 1.], [1., 0.]].map(|[u, v]| SkinnedVertex {
            position: [
                (u * 2. - 1.) * HALF_WIDTH,
                HALF_HEIGHT,
                (v * 2. - 1.) * HALF_WIDTH,
            ],
            uv: [u, v],
            ..Default::default()
        });
        let mesh = SkinnedMesh {
            vertices: vertices.into(),
            indices: vec![0, 1, 2, 0, 2, 3],
            bone_count: 1,
        };
        // A 10 cm grid makes slip visible next to the boots.
        let mut pixels = Vec::with_capacity(400 * 400 * 4);
        for y in 0..400 {
            for x in 0..400 {
                pixels.extend_from_slice(if x == 200 || y == 200 {
                    &[245, 165, 35, 255]
                } else if x % 20 == 0 || y % 20 == 0 {
                    &[200, 200, 205, 255]
                } else {
                    &[68, 87, 100, 255]
                });
            }
        }
        renderer
            .set_skinned_mesh(&mesh, &WorldTexture::rgba8(400, 400, pixels))
            .map_err(rerr)?;
        Ok(platform)
    }

    fn advance(
        &self,
        world: &mut dyn PhysicsWorld,
        tick: u64,
        dt: f32,
    ) -> Result<Transform, String> {
        let wave = (std::f32::consts::TAU * (tick % 144) as f32 / 144.0).sin();
        let target = Transform::new(
            self.center + Vec3::X * (0.06 * wave),
            Quat::from_rotation_y(0.20 * wave),
        );
        world
            .set_body_next_kinematic_transform(self.body, target)
            .map_err(|e| format!("platform motion: {e}"))?;
        // With no WorldSim there is no scheduled physics step. Publish the
        // collider before the player and both foot probes sample the world.
        world.step(dt);
        world
            .body_transform(self.body)
            .ok_or_else(|| "platform lost".into())
    }

    pub(super) fn frame(
        &self,
        player: &mut PlayerSystem,
        renderer: &mut Renderer,
        tick: u64,
        dt: f32,
    ) -> Result<(), String> {
        let world = player
            .physics_world_mut(None)
            .ok_or("platform: no local world")?;
        let pose = self.advance(world, tick, dt)?;
        let q = pose.rotation;
        let model = glam::Mat4::from_rotation_translation(
            glam::Quat::from_xyzw(q.x, q.y, q.z, q.w),
            glam::Vec3::from_array(pose.position.to_array()),
        );
        renderer
            .set_skinned_instances(&[SkinnedInstance {
                model,
                tint: [1.0; 4],
                skin: &[glam::Mat4::IDENTITY],
            }])
            .map_err(rerr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn support_moves_rotates_and_returns_on_the_real_collider() {
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::with_gravity(Vec3::ZERO);
        let fixture = Platform::insert(&mut world, Vec3::ZERO).unwrap();
        for tick in 0..=144 {
            let pose = fixture.advance(&mut world, tick, 1.0 / 60.0).unwrap();
            let hit = world.cast_ray_world(Vec3::Y * 0.25, -Vec3::Y, 0.3);
            assert_eq!(hit.body, Some(fixture.body));
            assert!((hit.distance - 0.255).abs() < 1e-4);
            if tick % 36 == 0 {
                let sign = [0., 1., 0., -1., 0.][(tick / 36) as usize];
                assert!((pose.position.x - sign * 0.06).abs() < 1e-5);
                assert!((pose.rotation.rotate_vec3(Vec3::Z).x - (sign * 0.2).sin()).abs() < 1e-5);
            }
        }
    }
}
