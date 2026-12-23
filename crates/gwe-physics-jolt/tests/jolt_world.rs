//! Integration tests for the Jolt (oxijolt) spike subset of the `gwe-physics` contract.

use gwe_physics::{
    BodyDesc, BodyKind, CharacterControllerDesc, ColliderShape, PhysicsError, PhysicsWorld, Vec3,
    Velocity,
};
use gwe_physics_jolt::JoltPhysicsWorld;

const DT: f32 = 1.0 / 60.0;

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

fn vapprox(a: Vec3, b: Vec3, eps: f32) -> bool {
    (a - b).length() <= eps
}

fn terrain_height(x: f32, z: f32) -> f32 {
    0.8 * (x * 0.15).sin() + 0.5 * (z * 0.13).cos() - 0.5
}

fn terrain_mesh(n: usize, cell: f32) -> ColliderShape {
    let half = n as f32 * cell * 0.5;
    let mut verts = Vec::with_capacity((n + 1) * (n + 1));
    for iz in 0..=n {
        for ix in 0..=n {
            let x = -half + ix as f32 * cell;
            let z = -half + iz as f32 * cell;
            verts.push(Vec3::new(x, terrain_height(x, z), z));
        }
    }
    let mut indices = Vec::with_capacity(n * n * 2);
    let row = (n + 1) as u32;
    for iz in 0..n {
        for ix in 0..n {
            let a = (iz * row as usize + ix) as u32;
            let b = a + 1;
            let c = a + row;
            let d = c + 1;
            indices.push([a, c, b]);
            indices.push([b, c, d]);
        }
    }
    ColliderShape::trimesh(verts, indices)
}

#[test]
fn dynamic_sphere_falls_onto_static_box_and_rests() {
    let mut world = JoltPhysicsWorld::new();
    let floor = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(50.0, 0.5, 50.0))
                .at(Vec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    assert_eq!(world.body_kind(floor), Some(BodyKind::Static));
    let ball = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.5))
                .at(Vec3::new(0.0, 3.0, 0.0))
                .with_material(0.8, 0.0),
        )
        .unwrap();
    assert_eq!(world.body_kind(ball), Some(BodyKind::Dynamic));
    assert_eq!(world.body_count(), 2);

    for _ in 0..300 {
        world.step(DT);
    }
    let t = world.body_transform(ball).unwrap();
    assert!(t.is_finite(), "non-finite transform: {t:?}");
    assert!(approx(t.position.y, 0.5, 0.08), "ball resting y = {}", t.position.y);
    let v = world.body_velocity(ball).unwrap();
    assert!(v.linear.length() < 0.15, "ball still moving: {:?}", v.linear);
    let stats = world.stats();
    assert_eq!(stats.bodies, 2);
    assert_eq!(stats.steps, 300);

    // Removal semantics.
    world.remove_body(ball).unwrap();
    assert_eq!(world.body_transform(ball), None);
    assert_eq!(world.body_kind(ball), None);
    assert!(matches!(world.remove_body(ball), Err(PhysicsError::InvalidBody(_))));
}

#[test]
fn trimesh_terrain_supports_dynamic_bodies_and_rejects_dynamic_mesh() {
    let mut world = JoltPhysicsWorld::new();
    let terrain = world
        .add_body(&BodyDesc::static_body(terrain_mesh(10, 2.0)).with_material(0.9, 0.0))
        .unwrap();
    assert_eq!(world.body_kind(terrain), Some(BodyKind::Static));
    let x = 1.0;
    let z = -1.0;
    let ball = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.35))
                .at(Vec3::new(x, terrain_height(x, z) + 2.0, z))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    for _ in 0..240 {
        world.step(DT);
    }
    let t = world.body_transform(ball).unwrap();
    assert!(t.is_finite(), "non-finite: {t:?}");
    let ground = terrain_height(t.position.x, t.position.z);
    assert!(
        t.position.y > ground - 0.1 && t.position.y < ground + 1.5,
        "ball y={} over terrain {}",
        t.position.y,
        ground
    );
    // Jolt only allows meshes on static bodies; the adapter rejects dynamic meshes by value.
    let err = world
        .add_body(&BodyDesc::dynamic(terrain_mesh(2, 2.0)))
        .unwrap_err();
    assert!(matches!(err, PhysicsError::InvalidArgument(_)), "got {err:?}");
}

#[test]
fn raycast_hits_box_misses_and_exclusion() {
    let mut world = JoltPhysicsWorld::new();
    let box_id = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 1.0, 0.5))
                .at(Vec3::new(0.0, 1.0, 0.0)),
        )
        .unwrap();

    let hit = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 1.0), 20.0);
    assert!(hit.hit, "ray should hit the box: {hit:?}");
    assert_eq!(hit.body, Some(box_id));
    assert_eq!(hit.character, None);
    assert!(approx(hit.distance, 4.5, 0.03), "distance {}", hit.distance);
    assert!(vapprox(hit.point, Vec3::new(0.0, 1.0, -0.5), 0.03), "point {:?}", hit.point);
    assert!(vapprox(hit.normal, Vec3::new(0.0, 0.0, -1.0), 0.03), "normal {:?}", hit.normal);

    // Direction need not be normalized.
    let scaled = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 3.0), 20.0);
    assert!(scaled.hit);
    assert!(approx(scaled.distance, hit.distance, 1e-3));

    // Misses: too short, wrong direction, parallel offset, degenerate inputs.
    assert!(!world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::Z, 2.0).hit);
    assert!(!world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::Y, 100.0).hit);
    assert!(!world.cast_ray(Vec3::new(5.0, 1.0, -5.0), Vec3::Z, 100.0).hit);
    assert!(!world.cast_ray(Vec3::ZERO, Vec3::ZERO, 10.0).hit);
    assert!(!world.cast_ray(Vec3::new(f32::NAN, 0.0, 0.0), Vec3::X, 10.0).hit);
    assert!(!world.cast_ray(Vec3::ZERO, Vec3::X, 0.0).hit);

    // Exclusion filter.
    let excluded = world.cast_ray_excluding(
        Vec3::new(0.0, 1.0, -5.0),
        Vec3::new(0.0, 0.0, 1.0),
        20.0,
        Some(box_id),
        None,
    );
    assert!(!excluded.hit, "excluded body should not be hit: {excluded:?}");
}

#[test]
fn transforms_velocities_impulses_and_kind_rules() {
    let mut world = JoltPhysicsWorld::new();
    assert!(vapprox(world.gravity(), Vec3::new(0.0, -9.81, 0.0), 1e-4));
    world.set_gravity(Vec3::new(0.0, -10.0, 0.0)).unwrap();
    assert!(vapprox(world.gravity(), Vec3::new(0.0, -10.0, 0.0), 1e-4));

    let dyn_body = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.5))
                .at(Vec3::new(0.0, 5.0, 0.0))
                .with_mass(1.0)
                .with_gravity_scale(0.0),
        )
        .unwrap();
    let kin = world
        .add_body(
            &BodyDesc::kinematic(ColliderShape::cuboid(0.5, 0.5, 0.5))
                .at(Vec3::new(0.0, 1.0, 0.0)),
        )
        .unwrap();
    let stat = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 1.0))
                .at(Vec3::new(20.0, 0.0, 0.0)),
        )
        .unwrap();

    // Impulse on a 1 kg body changes velocity by impulse (zero gravity factor).
    world.apply_impulse(dyn_body, Vec3::new(3.0, 0.0, -2.0)).unwrap();
    let v = world.body_velocity(dyn_body).unwrap();
    assert!(vapprox(v.linear, Vec3::new(3.0, 0.0, -2.0), 0.1), "linear {v:?}");

    world
        .set_body_velocity(
            dyn_body,
            Velocity {
                linear: Vec3::new(0.0, 2.0, 0.0),
                angular: Vec3::ZERO,
            },
        )
        .unwrap();
    world.step(DT);
    let t = world.body_transform(dyn_body).unwrap();
    assert!(t.position.y > 5.01, "body should move with velocity, y={}", t.position.y);

    // Kinematic body: direct transform update.
    world
        .set_body_next_kinematic_transform(
            kin,
            gwe_physics::Transform::new(Vec3::new(4.0, 1.0, 0.0), Default::default()),
        )
        .unwrap();
    world.step(DT);
    let tk = world.body_transform(kin).unwrap();
    assert!(vapprox(tk.position, Vec3::new(4.0, 1.0, 0.0), 1e-3), "kinematic {:?}", tk.position);

    // Dynamic teleport clears velocities.
    world
        .set_body_transform(
            dyn_body,
            gwe_physics::Transform::new(Vec3::new(1.0, 3.0, 1.0), Default::default()),
        )
        .unwrap();
    let t2 = world.body_transform(dyn_body).unwrap();
    assert!(vapprox(t2.position, Vec3::new(1.0, 3.0, 1.0), 1e-3));
    assert!(world.body_velocity(dyn_body).unwrap().linear.length() < 1e-3);

    // Non-dynamic bodies reject dynamics operations by value.
    assert!(matches!(
        world.set_body_velocity(kin, Velocity { linear: Vec3::X, angular: Vec3::ZERO }),
        Err(PhysicsError::Unsupported(_))
    ));
    assert!(matches!(
        world.apply_impulse(stat, Vec3::Y),
        Err(PhysicsError::Unsupported(_))
    ));
    assert!(matches!(
        world.set_body_transform(dyn_body, gwe_physics::Transform::new(Vec3::new(f32::NAN, 0.0, 0.0), Default::default())),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(world.set_gravity(Vec3::new(f32::INFINITY, 0.0, 0.0)), Err(PhysicsError::InvalidArgument(_))));
}

#[test]
fn character_controller_and_overlap_are_explicitly_unimplemented() {
    let mut world = JoltPhysicsWorld::new();
    let bogus = gwe_physics::CharacterId(7);
    // The Jolt spike does not wire CharacterVirtual yet: explicit Unsupported, never a panic.
    assert!(matches!(
        world.create_character(&CharacterControllerDesc::default()),
        Err(PhysicsError::Unsupported(_))
    ));
    assert!(matches!(
        world.move_character(bogus, Vec3::X, DT),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    assert_eq!(world.character_position(bogus), None);
    assert!(matches!(world.jump_character(bogus), Err(PhysicsError::InvalidCharacter(_))));
    // Overlap query is not wired: empty list.
    assert!(world.overlap_sphere(Vec3::ZERO, 1.0).is_empty());
}

#[test]
fn invalid_descriptors_rejected_without_side_effects() {
    let mut world = JoltPhysicsWorld::new();
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.0))),
        Err(PhysicsError::InvalidShape(_))
    ));
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(1.0)).with_material(-1.0, 0.0)),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(1.0)).with_locked_rotations()),
        Err(PhysicsError::Unsupported(_))
    ));
    assert_eq!(world.body_count(), 0);
    // A static sensor is allowed.
    let trig = world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(2.0, 2.0, 2.0)).with_sensor())
        .unwrap();
    assert_eq!(world.body_kind(trig), Some(BodyKind::Static));
}

#[test]
fn contract_object_safe_and_capabilities() {
    let mut world: Box<dyn PhysicsWorld> = Box::new(JoltPhysicsWorld::new());
    let caps = world.capabilities();
    assert!(caps.backend.contains("Jolt"));
    assert!(caps.parallel);
    assert!(caps.trimesh);
    assert!(!caps.character_controller);
    assert!(!caps.joints);
    assert!(caps.max_bodies >= 65536);

    let floor = world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(10.0, 0.5, 10.0)).at(Vec3::new(0.0, -0.5, 0.0)))
        .unwrap();
    let ball = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.25)).at(Vec3::new(0.0, 2.0, 0.0)))
        .unwrap();
    for _ in 0..120 {
        world.step(DT);
    }
    assert!(world.cast_ray(Vec3::new(0.0, 10.0, 0.0), Vec3::new(0.0, -1.0, 0.0), 100.0).hit);
    assert!(world.body_transform(ball).unwrap().is_finite());
    let s = world.stats();
    assert_eq!(s.bodies, 2);
    assert_eq!(s.steps, 120);
    world.remove_body(ball).unwrap();
    world.remove_body(floor).unwrap();
    assert_eq!(world.body_count(), 0);
}
