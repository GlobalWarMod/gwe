//! Plan 55/C1: the additive `RapierPhysicsWorld::capsule_sweep` query the player
//! step assist validates its added segments with. It must see the same
//! colliders the `ControllerMode::Full` controller collides with (static and
//! dynamic bodies, other character capsules), skip the own capsule and
//! sensors, report an overlap at the start pose and report the earliest touch
//! along a swept motion.

use gwe_physics::{
    BodyDesc, ColliderShape, CharacterControllerDesc, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;

const DT: f32 = 1.0 / 60.0;
/// Human capsule of the player (`gwe-net-session` `CAPSULE_HALF_HEIGHT`/`RADIUS`).
const HALF: f32 = 0.55;
const RADIUS: f32 = 0.35;

/// Flat quad trimesh on the y = 0 plane covering [-50, 50]^2.
fn flat_ground() -> ColliderShape {
    let v = vec![
        Vec3::new(-50.0, 0.0, -50.0),
        Vec3::new(50.0, 0.0, -50.0),
        Vec3::new(-50.0, 0.0, 50.0),
        Vec3::new(50.0, 0.0, 50.0),
    ];
    ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]])
}

/// World with the floor and one static wall box (`min..max`).
fn world_with_box(min: Vec3, max: Vec3) -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .expect("ground");
    let center = (min + max) * 0.5;
    let half = (max - min) * 0.5;
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                .at(center)
                .with_material(0.9, 0.0),
        )
        .expect("box");
    world.step(DT);
    world
}

/// Capsule centre for feet at `feet_y` (the resting pose the controller keeps
/// `offset` above the floor is `feet_y + HALF + RADIUS`).
fn center_at(x: f32, feet_y: f32, z: f32) -> Vec3 {
    Vec3::new(x, feet_y + HALF + RADIUS, z)
}

#[test]
fn free_sweep_is_clear_and_a_wall_reports_the_earliest_touch() {
    // Wall face at x = 2.0 (box from x = 2.0 to 2.5), full height.
    let world = world_with_box(Vec3::new(2.0, 0.0, -2.0), Vec3::new(2.5, 3.0, 2.0));
    let start = center_at(0.0, 0.02, 0.0);
    // 1 m of free space: the capsule (radius 0.35) only touches the wall face
    // after 2.0 - 0.35 - 0.0 = 1.65 m.
    assert!(world
        .capsule_sweep(start, Vec3::new(1.0, 0.0, 0.0), HALF, RADIUS, None)
        .is_none());
    // 2 m forward: touch at 1.65 m of the 2 m sweep.
    let hit = world
        .capsule_sweep(start, Vec3::new(2.0, 0.0, 0.0), HALF, RADIUS, None)
        .expect("wall must be reported");
    assert!(
        (hit.toi - 1.65 / 2.0).abs() < 0.01,
        "toi {:.4}, expected {:.4}",
        hit.toi,
        1.65 / 2.0
    );
    assert!(hit.character.is_none(), "static geometry has no character");
    assert!(hit.body.is_some(), "static geometry reports its body");
    // A pure vertical rise from the resting pose is clear (the floor is below).
    assert!(world
        .capsule_sweep(start, Vec3::new(0.0, 0.06, 0.0), HALF, RADIUS, None)
        .is_none());
    // A descent that would sink the capsule into the floor is reported.
    let down = world
        .capsule_sweep(start, Vec3::new(0.0, -0.05, 0.0), HALF, RADIUS, None)
        .expect("floor must be reported");
    // Resting gap is 0.02 m, so the touch happens at 0.02 / 0.05 of the sweep.
    assert!(
        (down.toi - 0.02 / 0.05).abs() < 0.02,
        "down toi {:.4}",
        down.toi
    );
}

#[test]
fn zero_motion_is_an_overlap_test() {
    let world = world_with_box(Vec3::new(2.0, 0.0, -2.0), Vec3::new(2.5, 3.0, 2.0));
    let clear = center_at(0.0, 0.02, 0.0);
    assert!(world.capsule_sweep(clear, Vec3::ZERO, HALF, RADIUS, None).is_none());
    // Capsule centre 0.10 m inside the wall: overlapping.
    let inside = center_at(2.1, 0.02, 0.0);
    let hit = world
        .capsule_sweep(inside, Vec3::ZERO, HALF, RADIUS, None)
        .expect("overlap must be reported");
    assert_eq!(hit.toi, 0.0);
    // A pose that is inside the wall also blocks a sweep from the clear side
    // that would end inside it.
    let hit = world
        .capsule_sweep(clear, Vec3::new(2.1, 0.0, 0.0), HALF, RADIUS, None)
        .expect("sweep into the wall must be reported");
    assert!(hit.toi > 0.0 && hit.toi < 1.0, "toi {:.4}", hit.toi);
}

#[test]
fn own_character_capsule_is_excluded_and_another_character_blocks() {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .expect("ground");
    let me = world
        .create_character(&CharacterControllerDesc::human(center_at(0.0, 0.02, 0.0)))
        .expect("own character");
    // Second capsule 0.80 m ahead: its surface is 0.10 m from the own surface.
    let other = world
        .create_character(&CharacterControllerDesc::human(center_at(0.8, 0.02, 0.0)))
        .expect("other character");
    world.step(DT);
    let start = center_at(0.0, 0.02, 0.0);
    // Own capsule never blocks its own sweep.
    assert!(world
        .capsule_sweep(start, Vec3::new(0.05, 0.0, 0.0), HALF, RADIUS, Some(me))
        .is_none());
    // The other character does: 0.80 - 2 * 0.35 = 0.10 m of free travel.
    let hit = world
        .capsule_sweep(start, Vec3::new(0.5, 0.0, 0.0), HALF, RADIUS, Some(me))
        .expect("the other capsule must be reported");
    assert_eq!(hit.character, Some(other));
    assert!(hit.body.is_none(), "a character capsule has no plain body id");
    assert!(
        (hit.toi - 0.10 / 0.5).abs() < 0.02,
        "toi {:.4}, expected {:.4}",
        hit.toi,
        0.2
    );
    // Without the exclusion the own capsule overlaps the start pose.
    let own = world
        .capsule_sweep(start, Vec3::new(0.5, 0.0, 0.0), HALF, RADIUS, None)
        .expect("own capsule is reported when it is not excluded");
    assert_eq!(own.character, Some(me));
    assert_eq!(own.toi, 0.0);
}

#[test]
fn sensor_colliders_are_ignored() {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .expect("ground");
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.2, 1.0, 2.0))
                .at(Vec3::new(1.0, 1.0, 0.0))
                .with_sensor(),
        )
        .expect("sensor");
    world.step(DT);
    let start = center_at(0.0, 0.02, 0.0);
    assert!(
        world
            .capsule_sweep(start, Vec3::new(2.0, 0.0, 0.0), HALF, RADIUS, None)
            .is_none(),
        "a sensor volume must not block the capsule"
    );
    assert!(
        world
            .capsule_sweep(center_at(1.0, 0.02, 0.0), Vec3::ZERO, HALF, RADIUS, None)
            .is_none(),
        "a sensor volume must not report an overlap"
    );
}

#[test]
fn degenerate_arguments_report_no_obstacle() {
    let world = world_with_box(Vec3::new(2.0, 0.0, -2.0), Vec3::new(2.5, 3.0, 2.0));
    let inside = center_at(2.1, 0.02, 0.0);
    assert!(world
        .capsule_sweep(inside, Vec3::ZERO, HALF, 0.0, None)
        .is_none());
    assert!(world
        .capsule_sweep(inside, Vec3::ZERO, HALF, -0.1, None)
        .is_none());
    assert!(world
        .capsule_sweep(inside, Vec3::ZERO, -0.5, RADIUS, None)
        .is_none());
    assert!(world
        .capsule_sweep(
            Vec3::new(f32::NAN, 0.0, 0.0),
            Vec3::ZERO,
            HALF,
            RADIUS,
            None
        )
        .is_none());
    assert!(world
        .capsule_sweep(inside, Vec3::new(f32::INFINITY, 0.0, 0.0), HALF, RADIUS, None)
        .is_none());
    // An unknown character id simply excludes nothing.
    assert!(world
        .capsule_sweep(
            inside,
            Vec3::ZERO,
            HALF,
            RADIUS,
            Some(gwe_physics::CharacterId(9999))
        )
        .is_some());
}
