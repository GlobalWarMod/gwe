//! Keep the liquid sheet visible to queries. Only the selected dynamic body
//! stops receiving normal impulses from it. The bed stays solid throughout.
use super::*;

const LIQUID: Group = Group::GROUP_29;
const WATER_DENSITY: f32 = 1000.;

impl RapierPhysicsWorld {
    /// Bottom centre of the world-space bounding box, downward speed, mass.
    /// Rapier updates the AABB of a rotated shape without allocating a mesh.
    pub fn liquid_load(&self, id: BodyId) -> Option<([f32; 3], f32, f32)> {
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

    /// Apply buoyancy and drag to an awake dynamic cuboid for one fixed step.
    /// Density scale changes displaced mass while preserving the rigid body's mass.
    pub fn apply_prop_buoyancy(&mut self, id: BodyId, surface: f32, settings: [f32; 3], dt: f32) {
        self.apply_prop_current(id, surface, settings, dt, [0.; 2]);
    }

    /// Drag is relative to the surrounding water in world XZ.
    pub fn apply_prop_current(&mut self, id: BodyId, surface: f32, settings: [f32; 3], dt: f32, flow: [f32; 2]) {
        if !flow.iter().all(|v| v.is_finite()) { return; }
        let [density_scale, linear_drag, angular_drag] = settings;
        if !surface.is_finite()
            || !dt.is_finite()
            || dt <= 0.
            || !settings.iter().all(|v| v.is_finite())
            || density_scale <= 0.
            || linear_drag < 0.
            || angular_drag < 0.
        {
            return;
        }
        let Some(entry) = self.bodies_by_id.get(&id) else {
            return;
        };
        if entry.kind != BodyKind::Dynamic {
            return;
        }
        let rb = &mut self.bodies[entry.handle];
        let moving = flow != [0.; 2] && linear_drag > 0.;
        if (rb.is_sleeping() && !moving) || rb.mass() <= 0. {
            return;
        }
        let Some(cuboid) = self.colliders[entry.collider].shape().as_cuboid() else {
            return;
        };
        let half = cuboid.half_extents;
        let up = rb.rotation().inverse() * Vector::Y;
        let section = WaterSection::new(2. * half * up.abs());
        let level = surface - rb.translation().y;
        let wet = section.fraction(level);
        if wet <= 0. {
            return;
        }

        let displacement_ratio =
            (WATER_DENSITY * 8. * half.x * half.y * half.z) / (density_scale * rb.mass());
        let gravity = (self.gravity.y * rb.gravity_scale()).min(0.);
        // A shallow-floating light body can displace its own mass in a thin layer.
        let drag_share = (wet * displacement_ratio).clamp(wet, 1.);
        let drag = (-linear_drag * drag_share * dt).exp();
        let mut velocity = rb.linvel() * drag;
        if moving {
            velocity.x += flow[0] * (1. - drag);
            velocity.z += flow[1] * (1. - drag);
        }
        let predicted = level - (velocity.y + gravity * dt) * dt;
        let full_lift = -gravity * displacement_ratio * dt;
        velocity.y += section.lift(predicted, full_lift, dt);
        rb.set_linvel(velocity, moving);
        rb.set_angvel(rb.angvel() * (-angular_drag * drag_share * dt).exp(), false);
    }

    /// The liquid is the only solver collider in this group. No changes to
    /// scene-query filters, character movement or sibling bodies.
    pub fn set_prop_liquid_passthrough(&mut self, id: BodyId, pass: bool) {
        let Some(sheet) = self.liquid else { return };
        let Some(entry) = self.bodies_by_id.get(&id) else {
            return;
        };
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

/// Volume below a horizontal plane through an oriented cuboid. A uniformly
/// distributed point in the box projects onto Y as a sum of uniform intervals.
struct WaterSection {
    widths: [f64; 3],
    axes: usize,
    half_height: f32,
    denominator: f64,
}

impl WaterSection {
    fn new(widths: Vector) -> Self {
        let mut section = Self {
            widths: [0.; 3],
            axes: 0,
            half_height: 0.,
            denominator: 1.,
        };
        let tolerance = widths.max_element() * 1e-5;
        for width in widths.to_array().into_iter().filter(|&w| w > tolerance) {
            section.widths[section.axes] = f64::from(width);
            section.axes += 1;
            section.half_height += 0.5 * width;
            section.denominator *= f64::from(width) * section.axes as f64;
        }
        section
    }

    fn lift(&self, predicted: f32, full_lift: f32, dt: f32) -> f32 {
        if predicted - full_lift * dt >= self.half_height {
            return full_lift;
        }
        let upper = full_lift * self.fraction(predicted);
        if upper <= 0. {
            return 0.;
        }
        if self.axes == 1 {
            let depth = predicted + self.half_height;
            return (full_lift * depth / (2. * self.half_height + full_lift * dt)).min(full_lift);
        }
        let mut lower = 0.;
        let mut upper = upper.min((predicted + self.half_height) / dt);
        // Implicit immersion limits the impulse as the cuboid rises during the tick.
        // This keeps a light crate stable even when its draft is submillimetre.
        for _ in 0..16 {
            let lift = (lower + upper) * 0.5;
            if lift < full_lift * self.fraction(predicted - lift * dt) {
                lower = lift;
            } else {
                upper = lift;
            }
        }
        (lower + upper) * 0.5
    }

    fn fraction(&self, level: f32) -> f32 {
        if level <= -self.half_height {
            return 0.;
        }
        if level >= self.half_height {
            return 1.;
        }
        let depth = f64::from(self.half_height - level.abs());
        let mut volume = 0.;
        for subset in 0usize..(1 << self.axes) {
            let mut height = depth;
            for axis in 0..self.axes {
                if subset & (1 << axis) != 0 {
                    height -= self.widths[axis];
                }
            }
            let part = height.max(0.).powi(self.axes as i32);
            volume += if subset.count_ones() % 2 == 0 {
                part
            } else {
                -part
            };
        }
        let fraction = (volume / self.denominator).clamp(0., 0.5) as f32;
        // Reflect around the centre to avoid cancellation near full submersion.
        if level > 0. {
            1. - fraction
        } else {
            fraction
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilted_box_submerges_by_volume_instead_of_aabb_depth() {
        let section = WaterSection::new(Vector::new(2., 2., 0.));
        assert_eq!(section.fraction(-2.), 0.);
        assert_eq!(section.fraction(-1.), 0.125);
        assert_eq!(section.fraction(0.), 0.5);
        assert_eq!(section.fraction(1.), 0.875);
        assert_eq!(section.fraction(2.), 1.);
        let tilted = WaterSection::new(Vector::splat(1.));
        assert!((tilted.fraction(-1.) - 1. / 48.).abs() < 1e-6);
    }

    #[test]
    fn buoyancy_current_carries_only_submerged_bodies_and_stays_bounded() {
        let mut world = RapierPhysicsWorld::new();
        let id = world.add_body(&BodyDesc::dynamic(ColliderShape::cuboid(0.25, 0.25, 0.25))
            .at(Vec3::new(0., 0.1, 0.)).with_mass(50.)).unwrap();
        let dt = 1. / 60.;
        for _ in 0..120 {
            world.apply_prop_current(id, 0., [1., 3., 2.], dt, [1., -0.5]);
            world.step(dt);
        }
        let ([x, _, z], _, _) = world.liquid_load(id).unwrap();
        assert!((1.3..2.).contains(&x) && (z + x * 0.5).abs() < 0.01);
    }

    #[test]
    fn buoyancy_floats_light_crate_and_sinks_dense_crates() {
        let mut world = RapierPhysicsWorld::new();
        let shape = ColliderShape::cuboid(0.25, 0.25, 0.25);
        let mut add = |x, kg| {
            world
                .add_body(
                    &BodyDesc::dynamic(shape.clone())
                        .at(Vec3::new(x, 0.7, 0.))
                        .with_mass(kg)
                        .with_ccd(),
                )
                .unwrap()
        };
        let float = add(-2., 1.);
        let dense = add(0., 1.);
        let heavy = add(2., 250.);
        let dt = 1. / 60.;
        for _ in 0..240 {
            world.apply_prop_buoyancy(float, 0., [1., 3., 2.], dt);
            world.apply_prop_buoyancy(dense, 0., [1000., 3., 2.], dt);
            world.apply_prop_buoyancy(heavy, 0., [1., 3., 2.], dt);
            world.step(dt);
        }
        let (position, speed, mass) = world.liquid_load(float).unwrap();
        assert!((position[1] + 0.004).abs() < 0.002, "{position:?}");
        assert!(speed.abs() < 0.02, "{speed}");
        assert_eq!(mass, 1.);
        for sink in [dense, heavy] {
            let (position, speed, _) = world.liquid_load(sink).unwrap();
            assert!(position[1] < -1. && speed > 0., "{position:?} {speed}");
        }
    }

    #[test]
    fn submerged_drag_slows_motion_without_waking_sleeping_bodies() {
        let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
        let body = BodyDesc::dynamic(ColliderShape::cuboid(0.25, 0.25, 0.25))
            .at(Vec3::new(0., -1., 0.))
            .with_mass(10.);
        let id = world.add_body(&body).unwrap();
        world.step(1. / 60.);
        let handle = world.bodies_by_id[&id].handle;
        let rb = &mut world.bodies[handle];
        rb.set_linvel(Vector::X, true);
        rb.set_angvel(Vector::Y, true);
        world.apply_prop_buoyancy(id, 0., [1., 3., 2.], 0.1);
        let rb = &mut world.bodies[handle];
        assert!((rb.linvel().x - (-0.3f32).exp()).abs() < 1e-6);
        assert!((rb.angvel().y - (-0.2f32).exp()).abs() < 1e-6);
        rb.sleep();
        world.apply_prop_buoyancy(id, 0., [1., 3., 2.], 0.1);
        assert!(world.body_sleeping(id));
    }

    #[test]
    fn liquid_releases_only_one_sleeping_crate_and_preserves_floor_and_rays() {
        let mut world = RapierPhysicsWorld::new();
        let bed = BodyDesc::static_body(ColliderShape::box_shape(Vec3::new(4., 0.1, 4.)));
        world.add_body(&bed.at(Vec3::new(0., -1.1, 0.))).unwrap();
        let sheet = BodyDesc::static_body(ColliderShape::trimesh(
            vec![
                Vec3::new(-4., 0., -4.),
                Vec3::new(-4., 0., 4.),
                Vec3::new(4., 0., 4.),
                Vec3::new(4., 0., -4.),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        ));
        let water = world.add_body(&sheet).unwrap();
        world.mark_liquid_sheet(water).unwrap();
        let mut add = |x| {
            world
                .add_body(
                    &BodyDesc::dynamic(ColliderShape::box_shape(Vec3::new(0.2, 0.2, 0.2)))
                        .at(Vec3::new(x, 0.6, 0.))
                        .with_mass(50.)
                        .with_ccd(),
                )
                .unwrap()
        };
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
        assert_eq!(
            world.colliders[world.bodies_by_id[&left].collider].solver_groups(),
            InteractionGroups::all()
        );
    }
}
