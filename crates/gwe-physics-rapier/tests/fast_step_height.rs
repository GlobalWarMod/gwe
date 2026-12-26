//! N4 (plan 55): the Fast controller must never raise the capsule by more than
//! `max_step_height` in a single tick, no matter whether the rise comes from the step
//! probe, from the ground snap or from both.
//!
//! The horizontal reach of the step probe over the ledge edge is intentional (commit
//! `d1f4e94`): a legitimate step still has to pass. What is checked here is the vertical
//! budget: a curb of 0.34/0.35 m passes at `max_step_height = 0.35`, a curb of 0.36/0.60 m
//! must not be climbed at all, and a stair of 0.34 m steps is climbed with one lift per
//! step and no reversals.

use gwe_physics::{
    BodyDesc, CharacterControllerDesc, ColliderShape, ControllerMode, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;

const DT: f32 = 1.0 / 60.0;
/// X coordinate of the vertical curb face used by every curb scenario.
const CURB_FACE_X: f32 = 1.5;

fn add_flat_ground(world: &mut RapierPhysicsWorld) {
    let v = vec![
        Vec3::new(-50.0, 0.0, -50.0),
        Vec3::new(50.0, 0.0, -50.0),
        Vec3::new(-50.0, 0.0, 50.0),
        Vec3::new(50.0, 0.0, 50.0),
    ];
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]]))
                .with_material(0.9, 0.0),
        )
        .unwrap();
}

/// Static box whose top is at `height` and whose -X face is at `face_x`.
fn add_curb(world: &mut RapierPhysicsWorld, face_x: f32, height: f32, length_x: f32) {
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(length_x * 0.5, height * 0.5, 4.0))
                .at(Vec3::new(face_x + length_x * 0.5, height * 0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
}

fn fast_desc(position: Vec3) -> CharacterControllerDesc {
    let mut desc =
        CharacterControllerDesc::human(position).with_mode(ControllerMode::Fast);
    desc.max_step_height = 0.35;
    desc.min_step_width = 0.35;
    desc.snap_to_ground = 0.25;
    desc
}

/// One walk of `ticks` ticks at `speed` along +X towards the curb at `CURB_FACE_X`.
struct CurbRun {
    rest_y: f32,
    max_y: f32,
    max_x: f32,
    end: Vec3,
    /// `(tick, x_before, y_before, y_after)` for every tick where the centre moved
    /// vertically by more than a millimetre.
    lifts: Vec<(usize, f32, f32, f32)>,
}

fn run_curb(height: f32, step_height: f32, ticks: usize) -> CurbRun {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    add_curb(&mut world, CURB_FACE_X, height, 20.0);
    let mut desc = fast_desc(Vec3::new(0.0, 0.93, 0.0));
    desc.max_step_height = step_height;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    let mut max_y = rest_y;
    let mut max_x = f32::MIN;
    let mut lifts = Vec::new();
    for tick in 0..ticks {
        let before = world.character_position(ch).unwrap();
        let res = world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
        let after = world.character_position(ch).unwrap();
        max_y = max_y.max(after.y);
        max_x = max_x.max(after.x);
        if (after.y - before.y).abs() > 1.0e-3 || res.translation.y.abs() > 1.0e-3 {
            lifts.push((tick, before.x, before.y, after.y));
        }
    }
    CurbRun {
        rest_y,
        max_y,
        max_x,
        end: world.character_position(ch).unwrap(),
        lifts,
    }
}

fn report(name: &str, run: &CurbRun) {
    let lift = run.max_y - run.rest_y;
    println!(
        "{name}: rest_y={:.4} max_y={:.4} (rise {:.4}) max_x={:.4} end=({:.4}, {:.4}) lifts={:?}",
        run.rest_y, run.max_y, lift, run.max_x, run.end.x, run.end.y, run.lifts
    );
}

#[test]
fn fast_controller_climbs_curbs_within_the_step_height() {
    for height in [0.34_f32, 0.35] {
        let run = run_curb(height, 0.35, 120);
        report(&format!("curb {height:.2} @ step 0.35"), &run);
        assert!(
            run.end.x > 2.2,
            "curb {height}: character should have walked past the edge, x = {}",
            run.end.x
        );
        assert!(
            run.end.y > run.rest_y + height - 0.06,
            "curb {height}: character should stand on top, y {} vs rest {}",
            run.end.y,
            run.rest_y
        );
        assert!(
            run.max_y <= run.rest_y + height + 0.05,
            "curb {height}: climbed higher than the curb, rise = {}",
            run.max_y - run.rest_y
        );
    }
}

#[test]
fn fast_controller_does_not_climb_curbs_above_the_step_height() {
    for height in [0.36_f32, 0.60] {
        let run = run_curb(height, 0.35, 180);
        report(&format!("curb {height:.2} @ step 0.35"), &run);
        assert!(
            run.max_y - run.rest_y < 0.05,
            "curb {height}: character climbed a {height} m curb with max_step_height 0.35: \
             rise = {} (lifts {:?})",
            run.max_y - run.rest_y,
            run.lifts
        );
        assert!(
            run.max_x <= CURB_FACE_X - 0.34,
            "curb {height}: capsule penetrated the curb face: max_x = {} (face {CURB_FACE_X})",
            run.max_x
        );
    }
}

#[test]
fn fast_controller_does_not_climb_a_curb_with_step_up_disabled() {
    let run = run_curb(0.36, 0.0, 180);
    report("curb 0.36 @ step 0.00", &run);
    assert!(
        run.max_y - run.rest_y < 0.05,
        "step-up disabled but the character climbed 0.36 m: rise = {}",
        run.max_y - run.rest_y
    );
    assert!(
        run.max_x <= CURB_FACE_X - 0.34,
        "step-up disabled but the capsule penetrated the curb: max_x = {}",
        run.max_x
    );
}

#[test]
fn fast_controller_climbs_a_stair_of_allowed_steps_without_double_lifts() {
    const STEPS: usize = 6;
    const RISE: f32 = 0.34;
    const TREAD: f32 = 0.40;
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    for i in 0..STEPS {
        let top = RISE * (i + 1) as f32;
        let face_x = CURB_FACE_X + TREAD * i as f32;
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(
                    (TREAD * (STEPS - i) as f32 + 10.0) * 0.5,
                    top * 0.5,
                    4.0,
                ))
                .at(Vec3::new(
                    face_x + (TREAD * (STEPS - i) as f32 + 10.0) * 0.5,
                    top * 0.5,
                    0.0,
                ))
                .with_material(0.9, 0.0),
            )
            .unwrap();
    }
    let ch = world
        .create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    let mut lifts: Vec<(usize, f32)> = Vec::new();
    let mut reversals = 0;
    let mut ticks = 0usize;
    while ticks < 240 {
        let before = world.character_position(ch).unwrap();
        world
            .move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT)
            .unwrap();
        world.step(DT);
        let after = world.character_position(ch).unwrap();
        let dy = after.y - before.y;
        if dy > 0.01 {
            lifts.push((ticks, dy));
        }
        if dy < -0.01 {
            reversals += 1;
        }
        ticks += 1;
        if after.x > CURB_FACE_X + TREAD * STEPS as f32 + 0.5 {
            break;
        }
    }
    let end = world.character_position(ch).unwrap();
    println!("stair: end=({:.4}, {:.4}) lifts={lifts:?} reversals={reversals}", end.x, end.y);
    assert!(
        end.y > rest_y + RISE * STEPS as f32 - 0.08,
        "stair: character did not reach the top: y {} vs rest {} (expected {})",
        end.y,
        rest_y,
        rest_y + RISE * STEPS as f32
    );
    assert_eq!(
        lifts.len(),
        STEPS,
        "stair: expected exactly one lift per step, got {lifts:?}"
    );
    for (tick, dy) in &lifts {
        assert!(
            *dy > RISE - 0.05 && *dy < RISE + 0.05,
            "stair: lift at tick {tick} was {dy} m, expected one {RISE} m step"
        );
    }
    assert_eq!(reversals, 0, "stair: the character moved back down while climbing");
}

/// A capsule that starts embedded in the floor (an old penetration, a teleport into the
/// ground) is still pushed out by the ground probe: the rise limit only applies to a
/// grounded walk, not to the recovery correction.
#[test]
fn embedded_capsule_is_still_pushed_out_of_the_floor() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let ch = world
        .create_character(&fast_desc(Vec3::new(0.0, 0.50, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let p = world.character_position(ch).unwrap();
    println!("embedded: y={:.4} grounded={:?}", p.y, world.character_grounded(ch));
    assert!(
        (p.y - 0.92).abs() < 0.02,
        "embedded capsule was not recovered to the resting height: y = {}",
        p.y
    );
    assert_eq!(world.character_grounded(ch), Some(true));
}

/// A step under a low overhang (no head room for the lift) must not be climbed.
#[test]
fn low_overhang_blocks_the_step_up() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    // A curb just above the step limit (0.36 m) with a low overhang: the step probe must be
    // refused for lack of head room.
    add_curb(&mut world, CURB_FACE_X, 0.36, 20.0);
    // Overhang at 1.85..1.95: the standing capsule (top 1.82) fits under it, a capsule
    // lifted by the step does not.
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(10.0, 0.05, 4.0))
                .at(Vec3::new(CURB_FACE_X + 10.0, 1.90, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let ch = world
        .create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    let mut max_y = rest_y;
    for _ in 0..120 {
        world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
        max_y = max_y.max(world.character_position(ch).unwrap().y);
    }
    let end = world.character_position(ch).unwrap();
    println!("overhang: rest_y={rest_y:.4} max_y={max_y:.4} end=({:.4}, {:.4})", end.x, end.y);
    assert!(
        max_y - rest_y < 0.05,
        "character stepped up into a 1.85 m overhang: rise = {}",
        max_y - rest_y
    );
    assert!(
        end.x <= CURB_FACE_X - 0.34,
        "character entered the curb under the overhang: x = {}",
        end.x
    );
}

/// A narrow shelf (narrower than the step probe's reach) is not a step: the landing probe
/// only finds the ground in front of it and the capsule stays on the floor.
#[test]
fn narrow_shelf_is_not_a_step() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    // Shelf 0.40 m high, 0.15 m deep, face at CURB_FACE_X: taller than the step limit and
    // narrower than the step probe's reach (the landing probe would overshoot it).
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.075, 0.20, 4.0))
                .at(Vec3::new(CURB_FACE_X + 0.075, 0.20, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let ch = world
        .create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    let mut max_y = rest_y;
    for _ in 0..120 {
        world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
        max_y = max_y.max(world.character_position(ch).unwrap().y);
    }
    let end = world.character_position(ch).unwrap();
    println!("narrow shelf: rest_y={rest_y:.4} max_y={max_y:.4} end=({:.4}, {:.4})", end.x, end.y);
    assert!(
        end.y < rest_y + 0.05,
        "character stood on a 0.15 m narrow shelf: y = {} vs rest {rest_y}",
        end.y
    );
    assert!(
        end.x < CURB_FACE_X + 0.5,
        "character walked past the narrow shelf: x = {}",
        end.x
    );
}

/// A kinematic platform rising within `max_step_height` per tick keeps carrying the capsule
/// (moving support), and a platform that jumps up by more than the step height does not
/// teleport the character with it.
#[test]
fn moving_support_is_followed_within_the_step_height() {
    let mut world = RapierPhysicsWorld::new();
    let platform = world
        .add_body(
            &BodyDesc::kinematic(ColliderShape::cuboid(2.0, 0.1, 2.0))
                .at(Vec3::new(0.0, -0.1, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let ch = world
        .create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    // Rise at 0.6 m/s for 60 ticks: 0.01 m per tick, well inside the step height.
    let mut top = 0.0_f32;
    for _ in 0..60 {
        top += 0.6 * DT;
        world
            .set_body_next_kinematic_transform(
                platform,
                gwe_physics::Transform::from_translation(Vec3::new(0.0, top - 0.1, 0.0)),
            )
            .unwrap();
        world.step(DT);
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
    }
    let lifted = world.character_position(ch).unwrap();
    println!("moving support: rest_y={rest_y:.4} top={top:.4} y={:.4}", lifted.y);
    assert!(
        (lifted.y - (rest_y + top)).abs() < 0.05,
        "capsule did not follow the rising platform: y = {} (expected {})",
        lifted.y,
        rest_y + top
    );
    assert_eq!(world.character_grounded(ch), Some(true));

    // A platform that jumps by 0.8 m in one tick must not carry the capsule along.
    let before = lifted.y;
    world
        .set_body_next_kinematic_transform(
            platform,
            gwe_physics::Transform::from_translation(Vec3::new(0.0, top + 0.8 - 0.1, 0.0)),
        )
        .unwrap();
    world.step(DT);
    world.move_character(ch, Vec3::ZERO, DT).unwrap();
    let after = world.character_position(ch).unwrap();
    println!("moving support jump: before={before:.4} after={:.4}", after.y);
    assert!(
        after.y - before < 0.4,
        "capsule was teleported up by a platform jump: {} -> {}",
        before,
        after.y
    );
}
