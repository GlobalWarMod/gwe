//! Keep the liquid sheet visible to queries. Only the selected dynamic body
//! stops receiving normal impulses from it. The bed stays solid throughout.
use super::*;

const LIQUID: Group = Group::GROUP_29;

impl RapierPhysicsWorld {
    /// Bottom centre of the world-space bounding box, downward speed, mass.
    /// Rapier updates the AABB of a rotated shape without allocating a mesh.
    pub fn liquid_load(&self, id: BodyId) -> Option<([f32; 3], f32, f32)> {
        self.liquid?;
        let entry = self.bodies_by_id.get(&id)?;
        if entry.kind != BodyKind::Dynamic {
            return None;
        }
        let rb = self.bodies.get(entry.handle)?;
        let co = self.colliders.get(entry.collider)?;
        let bounds = co.shape().compute_aabb(rb.position());
        let p = bounds.center();
        Some(([p.x, bounds.mins.y, p.z], -rb.linvel().y, rb.mass()))
    }

    /// The liquid is the only solver collider in this group. No changes to
    /// scene-query filters, character movement or sibling bodies.
    pub fn set_prop_liquid_passthrough(&mut self, id: BodyId, pass: bool) {
        let Some(sheet) = self.liquid else { return };
        let Some(entry) = self.bodies_by_id.get(&id) else { return };
        if entry.kind != BodyKind::Dynamic {
            return;
        }
        let obstacle = InteractionGroups::new(LIQUID, Group::ALL, InteractionTestMode::And);
        if pass && self.colliders[sheet].solver_groups() != obstacle {
            self.colliders[sheet].set_solver_groups(obstacle);
        }
        let groups = if pass {
            InteractionGroups::new(Group::ALL, Group::ALL & !LIQUID, InteractionTestMode::And)
        } else {
            InteractionGroups::all()
        };
        if self.colliders[entry.collider].solver_groups() != groups {
            self.colliders[entry.collider].set_solver_groups(groups);
            self.bodies[entry.handle].wake_up(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquid_releases_only_one_sleeping_crate_and_preserves_floor_and_rays() {
        let mut world = RapierPhysicsWorld::new();
        let bed = BodyDesc::static_body(ColliderShape::box_shape(Vec3::new(4., 0.1, 4.)));
        world.add_body(&bed.at(Vec3::new(0., -1.1, 0.))).unwrap();
        let sheet = BodyDesc::static_body(ColliderShape::trimesh(
            vec![Vec3::new(-4., 0., -4.), Vec3::new(-4., 0., 4.),
                 Vec3::new(4., 0., 4.), Vec3::new(4., 0., -4.)],
            vec![[0, 1, 2], [0, 2, 3]],
        ));
        let water = world.add_body(&sheet).unwrap();
        world.mark_liquid_sheet(water).unwrap();
        let mut add = |x| world.add_body(&BodyDesc::dynamic(
            ColliderShape::box_shape(Vec3::new(0.2, 0.2, 0.2)),
        ).at(Vec3::new(x, 0.6, 0.)).with_mass(50.).with_ccd()).unwrap();
        let left = add(-1.);
        let right = add(1.);
        for _ in 0..240 {
            world.step(1. / 60.);
        }
        let (p, _, kg) = world.liquid_load(left).unwrap();
        assert!(p[1].abs() < 0.02 && (kg - 50.).abs() < 0.01, "{p:?} {kg}");
        world.set_prop_liquid_passthrough(left, true);
        for _ in 0..90 {
            world.step(1. / 60.);
        }
        let foot = world.liquid_load(left).unwrap().0[1];
        assert!((foot + 1.).abs() < 0.02, "bottom {foot}");
        assert!(world.liquid_load(right).unwrap().0[1].abs() < 0.02);
        let hit = world.cast_ray_world(Vec3::Y, -Vec3::Y, 2.);
        assert!(hit.hit && (hit.distance - 1.).abs() < 0.01);
        world.set_prop_liquid_passthrough(left, false);
        assert_eq!(world.colliders[world.bodies_by_id[&left].collider].solver_groups(), InteractionGroups::all());
    }
}
