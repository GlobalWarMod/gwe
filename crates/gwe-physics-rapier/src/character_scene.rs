//! Nearby blockers for the independent local player. The owner only takes
//! shape references from its committed BVH. Building the query tree, running
//! the controller and dropping the old tree happen on the movement thread.
use super::*;
use rapier3d::parry::bounding_volume::Aabb;
use rapier3d::prelude::SharedShape;

const HALF_EXTENT: f32 = 12.0;

struct Blocker {
    pose: Pose,
    shape: SharedShape,
    platform: Option<(BodyId, BodyKind)>,
    character: Option<CharacterId>,
    sensor: bool,
    liquid: bool,
    materials: Option<Arc<TriangleMaterials>>,
}

/// A single committed neighbourhood, without the player's own collider.
/// Moving obstacles are sampled at the world rate, with no second solver.
pub struct CharacterScene {
    gravity: Vec3,
    desc: CharacterControllerDesc,
    center: Vec3,
    blockers: Vec<Blocker>,
    local_ice_ready: bool,
}

impl RapierPhysicsWorld {
    /// Capture at a world tick boundary, after the query BVH has been updated.
    pub fn character_scene(&self, id: CharacterId) -> Result<CharacterScene, PhysicsError> {
        let _zone = gwe_profiler::zone!("mt6/player/capture");
        let entry = self
            .character(id)
            .ok_or(PhysicsError::InvalidCharacter(id))?;
        let aabb = Aabb::from_half_extents(entry.position, Vector::splat(HALF_EXTENT));
        let queries = self.query_pipeline(QueryFilter::default().exclude_rigid_body(entry.body));
        let blockers = queries
            .intersect_aabb_conservative(aabb)
            .map(|(handle, co)| Blocker {
                pose: *co.position(),
                shape: co.shared_shape().clone(),
                platform: self.collider_body.get(&handle).and_then(|&body| {
                    let kind = self.body_kind(body)?;
                    (kind != BodyKind::Static && !co.is_sensor()).then_some((body, kind))
                }),
                character: self.collider_character.get(&handle).copied(),
                sensor: co.is_sensor(),
                liquid: self.liquid == Some(handle),
                materials: self.triangle_surfaces.get(&handle).cloned(),
            })
            .collect();
        Ok(CharacterScene {
            gravity: self.gravity(),
            desc: entry.desc.clone(),
            center: from_vec(entry.position),
            blockers,
            local_ice_ready: self.local_ice_ready,
        })
    }
}

impl CharacterScene {
    /// Build a small query-only world. Its character ID is local. Keep a
    /// margin for the capsule, step probes and a catch-up batch on a stall.
    pub fn into_queries(
        self,
        state: &CharacterResumeState,
    ) -> Result<(RapierPhysicsWorld, CharacterId, Vec3), PhysicsError> {
        let _zone = gwe_profiler::zone!("mt6/player/build_queries");
        let mut world = RapierPhysicsWorld::with_gravity(self.gravity);
        world.local_ice_ready = self.local_ice_ready;
        let id = world.create_character(&self.desc)?;
        world.set_character_resume_state(id, state)?;
        // Do not insert the moving player in the BVH. Its casts start from
        // the controller pose, and none of them may hit its own capsule.
        for b in self.blockers {
            let co = ColliderBuilder::new(b.shape)
                .position(b.pose)
                .sensor(b.sensor)
                .build();
            let bounds = co.compute_aabb();
            let handle = world.colliders.insert(co);
            world
                .broad_phase
                .set_aabb(&world.integration_parameters, handle, bounds);
            if let Some((body, kind)) = b.platform {
                // A rigid body owns one collider at its origin. Keep its source
                // identity across snapshots even when the local handles change.
                world.collider_body.insert(handle, body);
                world.query_platforms.insert(body, (kind, handle));
                world.next_body_id = world.next_body_id.max(body.0 + 1);
            }
            if b.liquid {
                world.liquid = Some(handle);
            }
            if let Some(materials) = b.materials {
                world.triangle_surfaces.insert(handle, materials);
            }
            if let Some(other) = b.character {
                world.collider_character.insert(handle, other);
            }
        }
        Ok((world, id, self.center))
    }

    /// Stop at the inner boundary if publication has stalled.
    pub fn covers(center: Vec3, position: Vec3) -> bool {
        let d = (center - position).abs();
        d.x.max(d.y).max(d.z) < HALF_EXTENT * 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_queries_keep_floor_and_characters_exclude_self_and_refresh() {
        let mut source = RapierPhysicsWorld::new();
        source
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(40., 1., 40.))
                    .at(Vec3::new(0., -1., 0.)),
            )
            .unwrap();
        let other = source
            .create_character(&CharacterControllerDesc::human(Vec3::new(2., 1., 0.)))
            .unwrap();
        let player = source
            .create_character(&CharacterControllerDesc::human(Vec3::new(0., 1., 0.)))
            .unwrap();
        source.step(1. / 60.);
        let state = source.character_resume_state(player).unwrap();
        let sample = source.character_scene(player).unwrap();
        source.remove_character(other).unwrap();
        source.step(1. / 60.);
        let (local, id, center) = sample.into_queries(&state).unwrap();
        assert_eq!(local.character_resume_state(id), Some(state));
        let ray = |w: &RapierPhysicsWorld| w.cast_ray(center, Vec3::X, 4.);
        assert!(ray(&local).distance > 1.);
        assert_eq!(ray(&local).character, Some(other));
        assert!(local.cast_ray_world(center, -Vec3::Y, 2.).hit);
        assert!(CharacterScene::covers(center, center));
        assert!(!CharacterScene::covers(center, center + Vec3::X * 10.));
        let (next, _, _) = source
            .character_scene(player)
            .unwrap()
            .into_queries(&state)
            .unwrap();
        assert!(!ray(&next).hit);
    }
}
