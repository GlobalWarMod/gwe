//! N2 (plan 55): a neighbouring character capsule must never hide a wall from the Fast
//! controller, a rejected ray hit must not abandon the rest of the ray, and thin obstacles
//! off the centre line (a post 0.25 m aside, a beam between the ray heights) must stop the
//! capsule before its volume reaches them.
//!
//! Every scenario runs through both the single (`move_character`) and the batch
//! (`move_characters_batch`) path and checks the whole path, not only the end position.

use gwe_physics::{
    BodyDesc, BodyId, CharacterControllerDesc, CharacterId, CharacterMoveRequest, ColliderShape,
    ControllerMode, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;

const DT: f32 = 1.0 / 60.0;
/// Capsule radius of the human controller (0.35 m) plus its skin offset (0.02 m).
const SKIN: f32 = 0.37;
/// -X face of the test wall.
const WALL_FACE_X: f32 = 2.5;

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

/// Wall with its -X face at [`WALL_FACE_X`], 4 m tall and 16 m long along Z.
fn add_wall(world: &mut RapierPhysicsWorld) -> BodyId {
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 2.0, 8.0))
                .at(Vec3::new(WALL_FACE_X + 0.5, 2.0, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap()
}

fn add_box(world: &mut RapierPhysicsWorld, center: Vec3, half: Vec3) -> BodyId {
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                .at(center)
                .with_material(0.9, 0.0),
        )
        .unwrap()
}

fn fast_desc(position: Vec3) -> CharacterControllerDesc {
    let mut desc = CharacterControllerDesc::human(position).with_mode(ControllerMode::Fast);
    desc.max_step_height = 0.35;
    desc.snap_to_ground = 0.25;
    desc
}

#[test]
fn world_queries_follow_level_replacement_and_mixed_worlds() {
    use gwe_physics::{Quat, Transform};
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    let at = Vec3::Y;
    let char_id = world.create_character(&fast_desc(at + Vec3::X)).unwrap();
    let wall = add_wall(&mut world);
    let ray = |w: &RapierPhysicsWorld| w.cast_ray_world(at, Vec3::X, 10.);
    world.step(DT);
    assert_eq!(ray(&world).body, Some(wall));
    assert_eq!(world.cast_ray(at, Vec3::X, 10.).character, Some(char_id));
    assert!(world.capsule_blocked(at + Vec3::X * 3., 0.3, 0.2));
    assert!(!world.capsule_blocked(at + Vec3::X, 0.3, 0.2));
    let moved = Transform::new(Vec3::new(3., 2., 30.), Quat::IDENTITY);
    world.set_body_transform(wall, moved).unwrap();
    world.step(DT);
    assert!(!ray(&world).hit);
    let other = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.5)).at(at + Vec3::X * 4.))
        .unwrap();
    world.step(DT);
    assert_eq!(ray(&world).body, Some(other));
    world.remove_body(other).unwrap();
    world.step(DT);
    assert!(!ray(&world).hit);
    world.remove_body(wall).unwrap();
    let replacement = add_wall(&mut world);
    world.step(DT);
    assert_eq!(ray(&world).body, Some(replacement));
}

/// Per-character observations over one walk.
#[derive(Debug, Clone)]
struct Walk {
    /// Largest X reached by the capsule centre over the whole walk.
    max_x: f32,
    /// Smallest Y reached (guards against falling through the floor).
    min_y: f32,
    end: Vec3,
    /// Collision bodies reported along the walk.
    hit_bodies: Vec<BodyId>,
    /// Largest normal component along -X reported for the limiting hits.
    min_normal_x: f32,
    grounded_frames: usize,
}

/// Settles freshly created characters on the ground (10 idle ticks).
fn settle(world: &mut RapierPhysicsWorld, chars: &[CharacterId]) {
    world.step(DT);
    for _ in 0..10 {
        for ch in chars {
            world.move_character(*ch, Vec3::ZERO, DT).unwrap();
        }
        world.step(DT);
    }
}

/// Walks every character with the same constant desired velocity for `ticks` ticks.
fn walk(
    world: &mut RapierPhysicsWorld,
    chars: &[CharacterId],
    velocity: Vec3,
    ticks: usize,
    batch: bool,
) -> Vec<Walk> {
    let mut out: Vec<Walk> = chars
        .iter()
        .map(|ch| {
            let p = world.character_position(*ch).unwrap();
            Walk {
                max_x: p.x,
                min_y: p.y,
                end: p,
                hit_bodies: Vec::new(),
                min_normal_x: 0.0,
                grounded_frames: 0,
            }
        })
        .collect();
    for _ in 0..ticks {
        if batch {
            let requests: Vec<CharacterMoveRequest> = chars
                .iter()
                .map(|ch| CharacterMoveRequest::new(*ch, velocity))
                .collect();
            let outcomes = world.move_characters_batch(&requests, DT).unwrap();
            for (i, o) in outcomes.iter().enumerate() {
                assert_eq!(o.error, None, "batch outcome error");
                out[i].grounded_frames += o.grounded as usize;
                for c in o.collisions() {
                    if let Some(b) = c.body {
                        out[i].hit_bodies.push(b);
                    }
                    out[i].min_normal_x = out[i].min_normal_x.min(c.normal.x);
                }
            }
        } else {
            for (i, ch) in chars.iter().enumerate() {
                let r = world.move_character(*ch, velocity, DT).unwrap();
                out[i].grounded_frames += r.grounded as usize;
                for c in &r.collisions {
                    if let Some(b) = c.body {
                        out[i].hit_bodies.push(b);
                    }
                    out[i].min_normal_x = out[i].min_normal_x.min(c.normal.x);
                }
            }
        }
        world.step(DT);
        for (i, ch) in chars.iter().enumerate() {
            let p = world.character_position(*ch).unwrap();
            out[i].max_x = out[i].max_x.max(p.x);
            out[i].min_y = out[i].min_y.min(p.y);
            out[i].end = p;
        }
    }
    out
}

/// Asserts that the capsule never crossed the wall face (capsule surface at or before it)
/// and that the walk did not lose the wall: the final position stops in front of it.
fn assert_stopped_by_wall(name: &str, wall: BodyId, w: &Walk) {
    assert!(
        w.max_x <= WALL_FACE_X - 0.35 + 0.01,
        "{name}: capsule crossed the wall face: max_x = {} (face {WALL_FACE_X}, capsule radius 0.35)",
        w.max_x
    );
    assert!(
        w.end.x > WALL_FACE_X - SKIN - 0.15,
        "{name}: character stopped too far from the wall: x = {}",
        w.end.x
    );
    assert!(
        w.hit_bodies.contains(&wall),
        "{name}: the wall body was never reported in the collisions"
    );
    assert!(
        w.min_normal_x < -0.7,
        "{name}: expected the wall normal to point back along -X, got {}",
        w.min_normal_x
    );
    assert!(w.min_y > -0.5, "{name}: character fell through the ground");
}

#[test]
fn coincident_characters_both_stop_at_the_wall() {
    for batch in [false, true] {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        let wall = add_wall(&mut world);
        // Two NPCs at exactly the same spot: each one's fan rays start inside the other's
        // capsule, which used to return a zero-distance hit with a zero normal and drop the
        // whole ray (the wall behind became invisible).
        let a = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
        let b = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
        let chars = [a, b];
        settle(&mut world, &chars);
        let walks = walk(&mut world, &chars, Vec3::new(4.0, 0.0, 0.0), 90, batch);
        for (i, w) in walks.iter().enumerate() {
            println!("coincident batch={batch} char {i}: max_x={:.4} end={:?}", w.max_x, w.end);
            assert_stopped_by_wall(&format!("coincident batch={batch} char {i}"), wall, w);
        }
    }
}

#[test]
fn adjacent_characters_both_stop_at_the_wall() {
    for batch in [false, true] {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        let wall = add_wall(&mut world);
        // Small XZ offsets: the neighbours overlap each other's fan rays without sharing
        // the centre.
        let a = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
        let b = world.create_character(&fast_desc(Vec3::new(0.05, 0.93, 0.30))).unwrap();
        let c = world.create_character(&fast_desc(Vec3::new(-0.05, 0.93, -0.30))).unwrap();
        let chars = [a, b, c];
        settle(&mut world, &chars);
        let walks = walk(&mut world, &chars, Vec3::new(4.0, 0.0, 0.0), 90, batch);
        for (i, w) in walks.iter().enumerate() {
            println!("adjacent batch={batch} char {i}: max_x={:.4} end={:?}", w.max_x, w.end);
            assert_stopped_by_wall(&format!("adjacent batch={batch} char {i}"), wall, w);
        }
    }
}

#[test]
fn thin_post_off_the_path_is_hit() {
    for batch in [false, true] {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        // Thin post 0.25 m aside of the +X path: it intersects the capsule volume
        // (radius 0.35) but lies between the centre rays and the side rays.
        let post = add_box(
            &mut world,
            Vec3::new(2.0, 1.0, 0.25),
            Vec3::new(0.05, 1.0, 0.05),
        );
        let ch = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
        let chars = [ch];
        settle(&mut world, &chars);
        let walks = walk(&mut world, &chars, Vec3::new(4.0, 0.0, 0.0), 90, batch);
        let w = &walks[0];
        println!("thin post batch={batch}: max_x={:.4} end={:?}", w.max_x, w.end);
        assert!(
            w.max_x <= 2.0 - 0.05 - 0.20,
            "batch={batch}: capsule passed the thin post: max_x = {} (post face 1.95, capsule radius 0.35)",
            w.max_x
        );
        assert!(
            w.hit_bodies.contains(&post),
            "batch={batch}: the post was never reported in the collisions"
        );
    }
}

#[test]
fn beam_between_the_ray_heights_is_hit() {
    for batch in [false, true] {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        // Horizontal beam whose vertical span (1.115..1.275) lies strictly between the
        // centre fan ray heights (0.37, 0.92, 1.47 above the ground).
        let beam = add_box(
            &mut world,
            Vec3::new(2.0, 1.195, 0.0),
            Vec3::new(0.10, 0.08, 4.0),
        );
        let ch = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
        let chars = [ch];
        settle(&mut world, &chars);
        let walks = walk(&mut world, &chars, Vec3::new(4.0, 0.0, 0.0), 90, batch);
        let w = &walks[0];
        println!("beam batch={batch}: max_x={:.4} end={:?}", w.max_x, w.end);
        assert!(
            w.max_x <= 2.0 - 0.10 - 0.34,
            "batch={batch}: capsule passed the beam: max_x = {} (beam face 1.9, capsule radius 0.35)",
            w.max_x
        );
        assert!(
            w.hit_bodies.contains(&beam),
            "batch={batch}: the beam was never reported in the collisions"
        );
    }
}

#[test]
fn sliding_along_the_wall_at_an_acute_angle_with_a_neighbour() {
    for batch in [false, true] {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        let wall = add_wall(&mut world);
        // Two coincident characters walking into the wall at ~34 degrees: they must slide
        // along it (+Z) and never lose the wall.
        let a = world.create_character(&fast_desc(Vec3::new(1.0, 0.93, -2.0))).unwrap();
        let b = world.create_character(&fast_desc(Vec3::new(1.0, 0.93, -2.0))).unwrap();
        let chars = [a, b];
        settle(&mut world, &chars);
        let walks = walk(&mut world, &chars, Vec3::new(3.0, 0.0, 2.0), 120, batch);
        for (i, w) in walks.iter().enumerate() {
            println!("slide batch={batch} char {i}: max_x={:.4} end={:?}", w.max_x, w.end);
            assert_stopped_by_wall(&format!("slide batch={batch} char {i}"), wall, w);
            assert!(
                w.end.z > 1.8,
                "batch={batch} char {i}: the character did not slide along the wall: z = {}",
                w.end.z
            );
        }
    }
}

#[test]
fn a_neighbour_does_not_hide_a_thin_post_or_the_wall_behind_it() {
    // A neighbour standing between the character and the wall, plus a thin post further
    // along: the wall and the post must both remain visible.
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let wall = add_wall(&mut world);
    let post = add_box(
        &mut world,
        Vec3::new(1.2, 1.0, 0.25),
        Vec3::new(0.05, 1.0, 0.05),
    );
    let a = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
    let neighbour = world
        .create_character(&fast_desc(Vec3::new(0.30, 0.93, 0.0)))
        .unwrap();
    let chars = [a, neighbour];
    settle(&mut world, &chars);
    let walks = walk(&mut world, &chars, Vec3::new(4.0, 0.0, 0.0), 90, false);
    let w = &walks[0];
    println!("post+wall: max_x={:.4} end={:?}", w.max_x, w.end);
    assert!(
        w.max_x <= 1.2 - 0.05 - 0.20,
        "capsule passed the post behind the neighbour: max_x = {}",
        w.max_x
    );
    assert!(
        w.hit_bodies.contains(&post),
        "the post behind the neighbour was never reported"
    );
    assert!(
        w.max_x <= WALL_FACE_X - 0.35 + 0.01,
        "capsule crossed the wall behind the neighbour: max_x = {}",
        w.max_x
    );
    let _ = wall;
}
