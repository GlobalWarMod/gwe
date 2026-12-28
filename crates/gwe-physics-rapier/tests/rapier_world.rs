//! Integration tests for the Rapier backend against the `gwe-physics` contract.

use gwe_physics::{
    BodyDesc, BodyId, BodyKind, CharacterControllerDesc, CharacterMoveRequest, ColliderShape,
    ControllerMode, PhysicsError, PhysicsWorld, RaycastResult, Transform, Vec3, Velocity,
};
use gwe_physics_rapier::{JointDesc, JointKind, RapierPhysicsWorld};

const DT: f32 = 1.0 / 60.0;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Flat quad trimesh on the y=0 plane covering [-50, 50]^2.
fn flat_ground() -> ColliderShape {
    let v = vec![
        Vec3::new(-50.0, 0.0, -50.0),
        Vec3::new(50.0, 0.0, -50.0),
        Vec3::new(-50.0, 0.0, 50.0),
        Vec3::new(50.0, 0.0, 50.0),
    ];
    ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]])
}

/// Adds a flat static trimesh ground body at y = 0.
fn add_flat_ground(world: &mut RapierPhysicsWorld) -> BodyId {
    world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .expect("ground")
}

/// Analytic terrain used for the trimesh tests (matches `terrain_mesh`).
fn terrain_height(x: f32, z: f32) -> f32 {
    0.8 * (x * 0.15).sin() + 0.5 * (z * 0.13).cos() - 0.5
}

/// Triangulated terrain patch: `n x n` cells of `cell` size centred at the origin.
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

/// Ramp rising along +X (`angle_deg` degrees from horizontal), z in [-5, 5].
fn ramp(angle_deg: f32) -> ColliderShape {
    let slope = angle_deg.to_radians().tan();
    let x0 = -2.0;
    let x1 = 20.0;
    let y0 = x0 * slope;
    let y1 = x1 * slope;
    let v = vec![
        Vec3::new(x0, y0, -5.0),
        Vec3::new(x1, y1, -5.0),
        Vec3::new(x0, y0, 5.0),
        Vec3::new(x1, y1, 5.0),
    ];
    ColliderShape::trimesh(v, vec![[0, 2, 1], [1, 2, 3]])
}

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

fn vapprox(a: Vec3, b: Vec3, eps: f32) -> bool {
    (a - b).length() <= eps
}

// ---------------------------------------------------------------------------
// Rigid bodies and static trimesh
// ---------------------------------------------------------------------------

#[test]
fn dynamic_sphere_and_box_fall_onto_flat_trimesh_and_rest() {
    let mut world = RapierPhysicsWorld::new();
    let ground = add_flat_ground(&mut world);
    assert_eq!(world.body_kind(ground), Some(BodyKind::Static));

    let sphere = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.5))
                .at(Vec3::new(0.0, 3.0, 0.0))
                .with_material(0.8, 0.0),
        )
        .unwrap();
    let cube = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::cuboid(0.4, 0.4, 0.4))
                .at(Vec3::new(3.0, 2.0, 0.0))
                .with_material(0.8, 0.0),
        )
        .unwrap();

    for _ in 0..240 {
        world.step(DT);
    }

    let ts = world.body_transform(sphere).unwrap();
    let tc = world.body_transform(cube).unwrap();
    assert!(ts.is_finite() && tc.is_finite());
    // Sphere rests on the plane: center at radius 0.5 (allow small penetration/restitution).
    assert!(approx(ts.position.y, 0.5, 0.06), "sphere y = {}", ts.position.y);
    // Box half extent 0.4, possibly tipped on an edge/corner -> y in [0.4, 0.6].
    assert!(
        tc.position.y > 0.3 && tc.position.y < 0.75,
        "box y = {}",
        tc.position.y
    );
    let vs = world.body_velocity(sphere).unwrap();
    let vc = world.body_velocity(cube).unwrap();
    assert!(vs.linear.length() < 0.1, "sphere speed {}", vs.linear.length());
    assert!(vc.linear.length() < 0.1, "cube speed {}", vc.linear.length());
    assert_eq!(world.stats().bodies, 3);
    assert_eq!(world.stats().colliders, 3);
}

#[test]
fn dynamic_bodies_fall_onto_sloped_terrain_trimesh() {
    let mut world = RapierPhysicsWorld::new();
    let terrain = world
        .add_body(&BodyDesc::static_body(terrain_mesh(16, 2.0)).with_material(0.9, 0.0))
        .unwrap();
    let mut bodies = Vec::new();
    for (i, (x, z)) in [(-6.0f32, -4.0f32), (0.0, 0.0), (5.0, 3.0), (-2.0, 5.0)]
        .into_iter()
        .enumerate()
    {
        let shape = if i % 2 == 0 {
            ColliderShape::sphere(0.35)
        } else {
            ColliderShape::cuboid(0.3, 0.3, 0.3)
        };
        let id = world
            .add_body(
                &BodyDesc::dynamic(shape.clone())
                    .at(Vec3::new(x, terrain_height(x, z) + 2.5, z))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        bodies.push((id, shape));
    }
    for _ in 0..300 {
        world.step(DT);
    }
    for (id, shape) in bodies {
        let t = world.body_transform(id).unwrap();
        assert!(t.is_finite(), "non-finite transform: {t:?}");
        let ground_y = terrain_height(t.position.x, t.position.z);
        let radius = match shape {
            ColliderShape::Sphere { radius } => radius,
            _ => 0.3,
        };
        // Resting on/near the terrain surface (may have rolled a little down a slope).
        assert!(
            t.position.y > ground_y - 0.3 && t.position.y < ground_y + radius * 2.0 + 1.0,
            "body {id:?} ended at y={} over terrain {ground_y}",
            t.position.y
        );
        assert!(
            t.position.y > terrain_height(-10.0, -10.0) - 5.0,
            "body fell through the terrain: y={}",
            t.position.y
        );
        let v = world.body_velocity(id).unwrap();
        assert!(v.linear.length() < 4.0, "body {id:?} still flying: {:?}", v.linear);
    }
    let _ = terrain;
}

#[test]
fn trimesh_with_bad_indices_is_rejected_by_value() {
    let mut world = RapierPhysicsWorld::new();
    let err = world
        .add_body(&BodyDesc::static_body(ColliderShape::trimesh(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![[0, 1, 9]],
        )))
        .unwrap_err();
    assert!(matches!(err, PhysicsError::InvalidShape(_)), "got {err:?}");
    assert_eq!(world.body_count(), 0);
    assert_eq!(world.stats().colliders, 0);
}

// ---------------------------------------------------------------------------
// Character controller
// ---------------------------------------------------------------------------

#[test]
fn character_stands_on_flat_ground_and_walks() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);

    let desc = CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0));
    let ch = world.create_character(&desc).unwrap();
    // Populate the broad-phase with the ground before the first query.
    world.step(DT);

    let mut grounded_after_settle = None;
    for _ in 0..10 {
        let res = world.move_character(ch, Vec3::new(0.0, 0.0, 0.0), DT).unwrap();
        grounded_after_settle = Some(res.grounded);
        world.step(DT);
    }
    assert_eq!(grounded_after_settle, Some(true), "character should be grounded on flat ground");
    let p0 = world.character_position(ch).unwrap();
    assert!(approx(p0.y, 0.92, 0.03), "resting capsule center y = {}", p0.y);

    // Walk along +X at 4 m/s for one second.
    let start = world.character_position(ch).unwrap();
    let mut last = None;
    for _ in 0..60 {
        last = Some(world.move_character(ch, Vec3::new(4.0, 0.0, 0.0), DT).unwrap());
        world.step(DT);
    }
    let last = last.unwrap();
    let end = world.character_position(ch).unwrap();
    assert!(last.grounded, "character should remain grounded while walking");
    assert!(
        approx(end.x - start.x, 4.0, 0.35),
        "walked {} m in 1 s at 4 m/s",
        end.x - start.x
    );
    assert!(approx(end.y, p0.y, 0.05), "y drifted from {} to {}", p0.y, end.y);
    assert!(
        last.velocity.x > 3.5 && last.velocity.x < 4.2,
        "velocity.x = {}",
        last.velocity.x
    );
    assert_eq!(world.character_grounded(ch), Some(true));

    // Remove character: queries after removal fail by value, stats shrink.
    world.remove_character(ch).unwrap();
    assert_eq!(world.character_position(ch), None);
    assert!(matches!(
        world.move_character(ch, Vec3::ZERO, DT),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    assert_eq!(world.stats().characters, 0);
}

#[test]
fn character_climbs_gentle_slope_and_is_blocked_by_steep_slope() {
    // Gentle 15-degree ramp: climbable (max_slope_climb_angle = 45 deg).
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(ramp(15.0)).with_material(0.9, 0.0))
        .unwrap();
    let slope = 15.0_f32.to_radians().tan();
    let start_pos = Vec3::new(1.0, 1.0 * slope + 0.92, 0.0);
    let ch = world
        .create_character(&CharacterControllerDesc::human(start_pos))
        .unwrap();
    world.step(DT);
    let mut grounded_frames = 0;
    for _ in 0..120 {
        let r = world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        if r.grounded {
            grounded_frames += 1;
        }
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    let advanced = end.x - start_pos.x;
    assert!(
        advanced > 4.0,
        "character should climb a 15 degree slope, advanced {advanced} m (end {:?})",
        end
    );
    assert!(
        end.y > start_pos.y + 0.5,
        "character should gain height on the ramp: start y {} end y {}",
        start_pos.y,
        end.y
    );
    assert!(grounded_frames > 80, "grounded only {grounded_frames}/120 frames on gentle slope");

    // Steep 60-degree ramp: not climbable.
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(ramp(60.0)).with_material(0.9, 0.0))
        .unwrap();
    let slope = 60.0_f32.to_radians().tan();
    let start_pos = Vec3::new(0.5, 0.5 * slope + 0.92, 0.0);
    let ch = world
        .create_character(&CharacterControllerDesc::human(start_pos))
        .unwrap();
    world.step(DT);
    for _ in 0..90 {
        world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    // Free movement would be 4.5 m along +X; on a 60-degree wall the character must not
    // climb it (it stops or slides down).
    assert!(
        end.x - start_pos.x < 1.5,
        "character climbed a 60 degree slope: dx = {} (end {:?})",
        end.x - start_pos.x,
        end
    );
    assert!(
        end.y - start_pos.y < 0.6,
        "character gained too much height on a 60 degree slope: dy = {}",
        end.y - start_pos.y
    );
}

#[test]
fn character_is_blocked_by_wall_and_reports_collision() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let wall = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 2.0, 5.0))
                .at(Vec3::new(3.0, 2.0, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let ch = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }

    let mut total_collisions = 0usize;
    let mut saw_wall = false;
    let mut wall_normal_x = 0.0f32;
    for _ in 0..120 {
        let res = world.move_character(ch, Vec3::new(4.0, 0.0, 0.0), DT).unwrap();
        total_collisions += res.collisions.len();
        for c in &res.collisions {
            if c.body == Some(wall) {
                saw_wall = true;
                wall_normal_x = c.normal.x;
            }
        }
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    // Wall face is at x = 2.5; capsule radius 0.35 + skin offset 0.02 -> stop near 2.13.
    assert!(
        end.x > 1.7 && end.x < 2.35,
        "character should stop at the wall, x = {}",
        end.x
    );
    assert!(total_collisions > 0, "expected collision events while pushed into the wall");
    assert!(saw_wall, "expected a collision attributed to the wall body");
    assert!(
        wall_normal_x < -0.7,
        "expected obstacle normal pointing back along -X, got {wall_normal_x}"
    );
}

#[test]
fn character_jump_rises_and_lands() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let mut desc = CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0));
    desc.jump_speed = 4.5;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    assert_eq!(world.character_grounded(ch), Some(true));

    assert_eq!(world.jump_character(ch).unwrap(), true);
    // Second jump while airborne must be refused.
    assert_eq!(world.jump_character(ch).unwrap(), false);

    let mut max_y = rest_y;
    let mut landed = false;
    for _ in 0..90 {
        let r = world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
        let y = world.character_position(ch).unwrap().y;
        max_y = max_y.max(y);
        if max_y > rest_y + 0.5 && r.grounded && y < rest_y + 0.05 {
            landed = true;
        }
    }
    // v^2 / 2g = 4.5^2 / (2*9.81) ~= 1.03 m apex.
    assert!(
        max_y - rest_y > 0.7 && max_y - rest_y < 1.6,
        "jump apex {} m above rest",
        max_y - rest_y
    );
    assert!(landed, "character should land after the jump");
    assert_eq!(world.character_grounded(ch), Some(true));
    let final_y = world.character_position(ch).unwrap().y;
    assert!(approx(final_y, rest_y, 0.05), "final y {final_y} vs rest {rest_y}");
}

#[test]
fn character_step_up_handles_low_ledge() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    // Ledge 0.4 m high, 8 m long (z) starting at x = 1.5.
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(2.0, 0.2, 4.0))
                .at(Vec3::new(3.5, 0.2, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let mut desc = CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0));
    desc.max_step_height = 0.5;
    // `min_step_width` is both the raised landing-probe distance and the cap on one
    // autostep's horizontal advance: at least the capsule radius lets the probe clear
    // the ledge edge (0.5 m > `sqrt(2*r*0.4 - 0.4^2)` = 0.35 m), so the raw Rapier
    // autostep does reach this single wide ledge when driven with 3 m/s. The player
    // does not use it (small per-tick advances lift and drop the capsule in front of
    // every curb); `gwe-app`'s `player_step` handles steps for the player instead.
    desc.min_step_width = 0.35;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    // 70 steps at 3 m/s = 3.5 m: enough to reach, step up and walk on the ledge.
    for _ in 0..70 {
        world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    assert!(
        end.x > 2.2,
        "character should have stepped onto the ledge and walked along it, x = {} (y = {})",
        end.x,
        end.y
    );
    assert!(
        end.y > rest_y + 0.35,
        "character should stand on top of the 0.4 m ledge: y {} vs rest {}",
        end.y,
        rest_y
    );
}

#[test]
fn character_position_teleport_and_invalid_ids() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let ch = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);

    world.set_character_position(ch, Vec3::new(10.0, 5.0, 0.0)).unwrap();
    assert!(vapprox(
        world.character_position(ch).unwrap(),
        Vec3::new(10.0, 5.0, 0.0),
        1e-4
    ));
    world.step(DT);
    // Falls onto the ground from 5 m.
    for _ in 0..120 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    assert!(approx(end.y, 0.92, 0.05), "after falling: y = {}", end.y);
    assert_eq!(world.character_grounded(ch), Some(true));

    // Invalid character id -> error by value (never panics).
    let bogus = gwe_physics::CharacterId(9999);
    assert_eq!(world.character_position(bogus), None);
    assert!(matches!(
        world.move_character(bogus, Vec3::ZERO, DT),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    assert!(matches!(
        world.jump_character(bogus),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    assert!(matches!(
        world.move_character(ch, Vec3::new(f32::NAN, 0.0, 0.0), DT),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.move_character(ch, Vec3::ZERO, 0.0),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.create_character(&CharacterControllerDesc::human(Vec3::ZERO).with_capsule(-1.0, 0.3)),
        Err(PhysicsError::InvalidArgument(_))
    ));
}

// ---------------------------------------------------------------------------
// Ray casts & overlap queries
// ---------------------------------------------------------------------------

#[test]
fn raycast_hits_box_misses_and_exclusions() {
    let mut world = RapierPhysicsWorld::new();
    let box_body = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 1.0, 0.5))
                .at(Vec3::new(0.0, 1.0, 0.0)),
        )
        .unwrap();
    let ch = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(10.0, 1.0, 0.0)))
        .unwrap();
    world.step(DT);

    // Frontal hit on the box: front face at z = -0.5, ray from z = -5.
    let hit = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 1.0), 20.0);
    assert!(hit.hit, "ray should hit the box: {hit:?}");
    assert_eq!(hit.body, Some(box_body));
    assert_eq!(hit.character, None);
    assert!(approx(hit.distance, 4.5, 0.02), "distance {}", hit.distance);
    assert!(vapprox(hit.point, Vec3::new(0.0, 1.0, -0.5), 0.02), "point {:?}", hit.point);
    assert!(vapprox(hit.normal, Vec3::new(0.0, 0.0, -1.0), 0.02), "normal {:?}", hit.normal);

    // Direction need not be normalized: same hit with a scaled direction.
    let hit_scaled = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 3.0), 20.0);
    assert!(hit_scaled.hit);
    assert!(approx(hit_scaled.distance, hit.distance, 1e-3));

    // Too short: should miss.
    let miss_short = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 1.0), 2.0);
    assert!(!miss_short.hit, "short ray should miss: {miss_short:?}");
    assert_eq!(miss_short.body, None);
    assert_eq!(miss_short.distance, 0.0);
    assert_eq!(miss_short, RaycastResult::miss());

    // Wrong direction: up into the sky.
    let miss_up = world.cast_ray(Vec3::new(0.0, 1.0, -5.0), Vec3::new(0.0, 1.0, 0.0), 100.0);
    assert!(!miss_up.hit);

    // Parallel but offset in x: misses the box.
    let miss_offset = world.cast_ray(Vec3::new(5.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 1.0), 100.0);
    assert!(!miss_offset.hit);

    // Degenerate inputs: zero direction / non-finite origin / zero distance -> miss.
    assert!(!world.cast_ray(Vec3::ZERO, Vec3::ZERO, 10.0).hit);
    assert!(!world.cast_ray(Vec3::new(f32::NAN, 0.0, 0.0), Vec3::X, 10.0).hit);
    assert!(!world.cast_ray(Vec3::ZERO, Vec3::X, 0.0).hit);

    // Character capsule is hit and reported as a character.
    let hit_char = world.cast_ray(Vec3::new(10.0, 1.0, -5.0), Vec3::new(0.0, 0.0, 1.0), 20.0);
    assert!(hit_char.hit, "ray should hit the character: {hit_char:?}");
    assert_eq!(hit_char.character, Some(ch));
    assert_eq!(hit_char.body, None);
    assert!(hit_char.distance < 5.0 && hit_char.distance > 4.0, "distance {}", hit_char.distance);

    // Excluding that character lets the ray pass through.
    let excluded = world.cast_ray_excluding(
        Vec3::new(10.0, 1.0, -5.0),
        Vec3::new(0.0, 0.0, 1.0),
        20.0,
        None,
        Some(ch),
    );
    assert!(!excluded.hit, "excluded character should not be hit: {excluded:?}");

    // Excluding the box lets the ray pass the box.
    let excluded_box = world.cast_ray_excluding(
        Vec3::new(0.0, 1.0, -5.0),
        Vec3::new(0.0, 0.0, 1.0),
        20.0,
        Some(box_body),
        None,
    );
    assert!(!excluded_box.hit);
}

#[test]
fn overlap_sphere_and_removal_semantics() {
    let mut world = RapierPhysicsWorld::new();
    let sphere = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.5)).at(Vec3::new(0.0, 0.5, 0.0)))
        .unwrap();
    let far = world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 1.0)).at(Vec3::new(30.0, 0.0, 0.0)))
        .unwrap();
    world.step(DT);

    let hits = world.overlap_sphere(Vec3::new(0.0, 0.5, 0.0), 1.0);
    assert!(hits.contains(&sphere), "overlap should find the sphere: {hits:?}");
    assert!(!hits.contains(&far));
    assert!(world.overlap_sphere(Vec3::new(15.0, 0.0, 0.0), 1.0).is_empty());
    assert!(world.overlap_sphere(Vec3::new(0.0, 0.0, 0.0), 0.0).is_empty());
    assert!(world.overlap_sphere(Vec3::new(f32::INFINITY, 0.0, 0.0), 1.0).is_empty());

    // Remove the sphere: it disappears from queries, transforms and overlaps.
    world.remove_body(sphere).unwrap();
    assert_eq!(world.body_transform(sphere), None);
    assert_eq!(world.body_kind(sphere), None);
    assert_eq!(world.body_velocity(sphere), None);
    assert!(!world.overlap_sphere(Vec3::new(0.0, 0.5, 0.0), 1.0).contains(&sphere));
    assert!(matches!(world.remove_body(sphere), Err(PhysicsError::InvalidBody(_))));
    assert_eq!(world.body_count(), 1);
    // Errors for unknown ids are returned by value.
    assert!(matches!(
        world.set_body_transform(sphere, Transform::IDENTITY),
        Err(PhysicsError::InvalidBody(_))
    ));
    assert!(matches!(
        world.apply_impulse(sphere, Vec3::Y),
        Err(PhysicsError::InvalidBody(_))
    ));
    // Removing a body invalidates it in queries immediately.
    let ray = world.cast_ray(Vec3::new(0.0, 0.5, -5.0), Vec3::Z, 10.0);
    assert!(!ray.hit);
}

// ---------------------------------------------------------------------------
// Body API: transforms, velocities, impulses, kinematic targets
// ---------------------------------------------------------------------------

#[test]
fn velocity_impulse_transform_and_kind_rules() {
    let mut world = RapierPhysicsWorld::new();
    let dyn_body = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.5))
                .at(Vec3::new(0.0, 5.0, 0.0))
                .with_mass(1.0)
                .with_gravity_scale(0.0),
        )
        .unwrap();
    let kin = world
        .add_body(&BodyDesc::kinematic(ColliderShape::cuboid(0.5, 0.5, 0.5)).at(Vec3::new(0.0, 1.0, 0.0)))
        .unwrap();
    let stat = world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 1.0)).at(Vec3::new(9.0, 0.0, 0.0)))
        .unwrap();
    assert_eq!(world.body_kind(dyn_body), Some(BodyKind::Dynamic));
    assert_eq!(world.body_kind(kin), Some(BodyKind::Kinematic));
    assert_eq!(world.body_kind(stat), Some(BodyKind::Static));

    // Impulse on a 1 kg body changes velocity by impulse (zero gravity).
    world.apply_impulse(dyn_body, Vec3::new(3.0, 0.0, -2.0)).unwrap();
    let v = world.body_velocity(dyn_body).unwrap();
    assert!(vapprox(v.linear, Vec3::new(3.0, 0.0, -2.0), 0.05), "linear {v:?}");
    // set_body_velocity overrides.
    world
        .set_body_velocity(dyn_body, Velocity { linear: Vec3::new(0.0, 2.0, 0.0), angular: Vec3::ZERO })
        .unwrap();
    world.step(DT);
    let t = world.body_transform(dyn_body).unwrap();
    assert!(t.position.y > 5.02, "body should move with velocity, y={}", t.position.y);

    // Kinematic bodies are position-based: use next-kinematic targets.
    world
        .set_body_next_kinematic_transform(kin, Transform::new(Vec3::new(4.0, 1.0, 0.0), Default::default()))
        .unwrap();
    world.step(DT);
    let tk = world.body_transform(kin).unwrap();
    assert!(vapprox(tk.position, Vec3::new(4.0, 1.0, 0.0), 1e-3), "kinematic pos {:?}", tk.position);
    assert!(matches!(
        world.set_body_velocity(kin, Velocity { linear: Vec3::X, angular: Vec3::ZERO }),
        Err(PhysicsError::Unsupported(_))
    ));
    // Static bodies reject dynamics operations by value.
    assert!(matches!(
        world.apply_impulse(stat, Vec3::Y),
        Err(PhysicsError::Unsupported(_))
    ));
    assert!(matches!(
        world.set_body_velocity(stat, Velocity { linear: Vec3::Y, angular: Vec3::ZERO }),
        Err(PhysicsError::Unsupported(_))
    ));

    // Teleport dynamic body: clears velocities.
    world
        .set_body_transform(dyn_body, Transform::new(Vec3::new(1.0, 3.0, 1.0), Default::default()))
        .unwrap();
    let t2 = world.body_transform(dyn_body).unwrap();
    assert!(vapprox(t2.position, Vec3::new(1.0, 3.0, 1.0), 1e-4));
    assert!(world.body_velocity(dyn_body).unwrap().linear.length() < 1e-3);
    assert!(matches!(
        world.set_body_transform(dyn_body, Transform::new(Vec3::new(f32::NAN, 0.0, 0.0), Default::default())),
        Err(PhysicsError::InvalidArgument(_))
    ));

    // Gravity can be queried and replaced.
    assert!(vapprox(world.gravity(), Vec3::new(0.0, -9.81, 0.0), 1e-4));
    world.set_gravity(Vec3::new(0.0, -20.0, 0.0)).unwrap();
    assert!(vapprox(world.gravity(), Vec3::new(0.0, -20.0, 0.0), 1e-4));
    assert!(matches!(world.set_gravity(Vec3::new(f32::INFINITY, 0.0, 0.0)), Err(PhysicsError::InvalidArgument(_))));
}

#[test]
fn invalid_body_descriptors_are_rejected_without_side_effects() {
    let mut world = RapierPhysicsWorld::new();
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.0))),
        Err(PhysicsError::InvalidShape(_))
    ));
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(1.0)).with_material(-1.0, 0.0)),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(1.0)).with_sensor()),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert_eq!(world.body_count(), 0);
    assert_eq!(world.stats().colliders, 0);
    // Sensor on a static body is allowed and is transparent to dynamics.
    let trig = world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(2.0, 2.0, 2.0)).with_sensor())
        .unwrap();
    world.step(DT);
    let hit = world.cast_ray(Vec3::new(0.0, 0.0, -5.0), Vec3::Z, 10.0);
    assert!(hit.hit || hit.body != Some(trig), "sensor hit policy: {hit:?}");
}

// ---------------------------------------------------------------------------
// Ragdoll (joints extension)
// ---------------------------------------------------------------------------

/// Spawns a minimal 5-body ragdoll (pelvis, torso, head, two legs) above `origin`.
fn spawn_ragdoll(world: &mut RapierPhysicsWorld, origin: Vec3) -> Vec<BodyId> {
    let off = |dx: f32, dy: f32, dz: f32| Vec3::new(origin.x + dx, origin.y + dy, origin.z + dz);
    let pelvis = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::cuboid(0.14, 0.10, 0.10))
                .at(origin)
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let torso = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::capsule(0.20, 0.14))
                .at(off(0.0, 0.42, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let head = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.11))
                .at(off(0.0, 0.85, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let leg_l = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::capsule(0.22, 0.075))
                .at(off(-0.10, -0.42, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let leg_r = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::capsule(0.22, 0.075))
                .at(off(0.10, -0.42, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();

    let mut joint = |b1: BodyId, b2: BodyId, kind: JointKind| {
        world.add_joint(&JointDesc { body1: b1, body2: b2, kind }).expect("joint");
    };
    joint(
        pelvis,
        torso,
        JointKind::Spherical {
            anchor1: Vec3::new(0.0, 0.16, 0.0),
            anchor2: Vec3::new(0.0, -0.26, 0.0),
        },
    );
    joint(
        torso,
        head,
        JointKind::Spherical {
            anchor1: Vec3::new(0.0, 0.32, 0.0),
            anchor2: Vec3::new(0.0, -0.11, 0.0),
        },
    );
    joint(
        pelvis,
        leg_l,
        JointKind::Revolute {
            axis: Vec3::X,
            anchor1: Vec3::new(-0.10, -0.10, 0.0),
            anchor2: Vec3::new(0.0, 0.32, 0.0),
            limits: Some([-1.4, 0.4]),
        },
    );
    joint(
        pelvis,
        leg_r,
        JointKind::Revolute {
            axis: Vec3::X,
            anchor1: Vec3::new(0.10, -0.10, 0.0),
            anchor2: Vec3::new(0.0, 32.0 * 0.01, 0.0),
            limits: Some([-1.4, 0.4]),
        },
    );
    vec![pelvis, torso, head, leg_l, leg_r]
}

#[test]
fn ragdoll_falls_onto_ground_stays_connected_and_finite() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let origin = Vec3::new(0.0, 2.0, 0.0);
    let bodies = spawn_ragdoll(&mut world, origin);
    assert_eq!(world.joint_count(), 4);
    for _ in 0..300 {
        world.step(DT);
    }

    let mut pts = Vec::new();
    for id in &bodies {
        let t = world.body_transform(*id).unwrap_or_else(|| panic!("ragdoll body {id:?} lost"));
        assert!(t.is_finite(), "non-finite ragdoll transform: {t:?}");
        assert!(
            t.position.y > -0.5 && t.position.y < 5.0,
            "ragdoll body {id:?} at implausible height {}",
            t.position.y
        );
        let v = world.body_velocity(*id).unwrap();
        assert!(v.linear.is_finite() && v.angular.is_finite());
        assert!(v.linear.length() < 1.0, "ragdoll body {id:?} still moving: {:?}", v.linear);
        pts.push(t.position);
    }
    // Joints keep the bodies together as one assembly (no explosion, no collapse to a point).
    for a in 0..pts.len() {
        for b in (a + 1)..pts.len() {
            let d = pts[a].distance(pts[b]);
            assert!(d > 0.05, "ragdoll bodies {a},{b} collapsed: dist {d}");
            assert!(d < 3.0, "ragdoll bodies {a},{b} exploded: dist {d}");
        }
    }
    // The ragdoll must have dropped near the ground plane.
    let min_y = pts.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    assert!(min_y < 1.0, "ragdoll did not fall: min y = {min_y}");

    // Removing a body drops its attached joints.
    world.remove_body(bodies[0]).unwrap();
    assert!(world.joint_count() < 4);
    world.step(DT);
}

#[test]
fn ragdoll_on_terrain_trimesh_stays_finite() {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(terrain_mesh(12, 2.0)).with_material(0.9, 0.0))
        .unwrap();
    let x = 1.0;
    let z = -1.0;
    let origin = Vec3::new(x, terrain_height(x, z) + 2.5, z);
    let bodies = spawn_ragdoll(&mut world, origin);
    for _ in 0..300 {
        world.step(DT);
    }
    for id in &bodies {
        let t = world.body_transform(*id).unwrap();
        assert!(t.is_finite(), "non-finite ragdoll body on terrain: {t:?}");
        assert!(
            t.position.y > terrain_height(t.position.x, t.position.z) - 2.0,
            "ragdoll body {id:?} tunneled through terrain: y={} ground={}",
            t.position.y,
            terrain_height(t.position.x, t.position.z)
        );
        assert!(t.position.distance(origin) < 25.0, "ragdoll body flew away: {:?}", t.position);
    }
}

#[test]
fn joint_api_validates_ids() {
    let mut world = RapierPhysicsWorld::new();
    let a = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2)).at(Vec3::new(0.0, 5.0, 0.0)))
        .unwrap();
    let b = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2)).at(Vec3::new(0.0, 4.5, 0.0)))
        .unwrap();
    let j = world
        .add_joint(&JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Fixed {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::new(0.0, 0.25, 0.0),
            },
        })
        .unwrap();
    assert_eq!(world.joint_count(), 1);
    world.remove_joint(j).unwrap();
    assert_eq!(world.joint_count(), 0);
    assert!(matches!(world.remove_joint(j), Err(PhysicsError::InvalidArgument(_))));
    assert!(matches!(
        world.add_joint(&JointDesc {
            body1: a,
            body2: BodyId(999),
            kind: JointKind::Spherical { anchor1: Vec3::ZERO, anchor2: Vec3::ZERO },
        }),
        Err(PhysicsError::InvalidBody(_))
    ));
    assert!(matches!(
        world.add_joint(&JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::ZERO,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        }),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.add_joint(&JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::X,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: Some([1.0, -1.0]),
            },
        }),
        Err(PhysicsError::InvalidArgument(_))
    ));
}

// ---------------------------------------------------------------------------
// Trait object & capabilities
// ---------------------------------------------------------------------------

#[test]
fn contract_is_object_safe_and_capabilities_are_reported() {
    let mut world: Box<dyn PhysicsWorld> = Box::new(RapierPhysicsWorld::new());
    let caps = world.capabilities();
    assert!(!caps.backend.is_empty());
    assert!(caps.trimesh);
    assert!(caps.character_controller);
    assert!(caps.joints);
    assert_eq!(caps.max_bodies, u32::MAX);
    assert_eq!(caps.parallel, cfg!(feature = "parallel"));
    assert_eq!(caps.deterministic, cfg!(feature = "enhanced-determinism"));

    let ground = world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .unwrap();
    let ball = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.25)).at(Vec3::new(0.0, 2.0, 0.0)))
        .unwrap();
    let ch = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(5.0, 1.0, 0.0)))
        .unwrap();
    for _ in 0..120 {
        world.move_character(ch, Vec3::new(1.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    let s = world.stats();
    assert_eq!(s.bodies, 2);
    // Ground + ball + character capsule.
    assert_eq!(s.colliders, 3);
    assert_eq!(s.characters, 1);
    assert_eq!(s.steps, 120);
    assert_eq!(world.body_count(), 2);
    assert!(world.body_transform(ball).unwrap().is_finite());
    assert!(world.body_kind(ground).is_some());
    assert!(world.character_position(ch).unwrap().is_finite());
    assert!(world.cast_ray(Vec3::new(0.0, 10.0, 0.0), Vec3::new(0.0, -1.0, 0.0), 100.0).hit);
    let _ = world.overlap_sphere(Vec3::new(0.0, 0.0, 0.0), 5.0);
    let _ = world.cast_ray_excluding(Vec3::ZERO, Vec3::X, 10.0, Some(ball), None);
    let _ = world.body_velocity(ball);
    world.set_gravity(Vec3::new(0.0, -9.81, 0.0)).unwrap();
    world.remove_character(ch).unwrap();
    world.remove_body(ball).unwrap();
    world.remove_body(ground).unwrap();
}

// ---------------------------------------------------------------------------
// Ray-based controller (`ControllerMode::Fast`)
// ---------------------------------------------------------------------------

/// Human controller descriptor in the lightweight ray-based mode.
fn fast_desc(position: Vec3) -> CharacterControllerDesc {
    CharacterControllerDesc::human(position).with_mode(ControllerMode::Fast)
}

#[test]
fn fast_character_stands_and_walks_on_flat_ground() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let ch = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
    world.step(DT);

    let mut grounded_frames = 0;
    for _ in 0..30 {
        let r = world.move_character(ch, Vec3::ZERO, DT).unwrap();
        grounded_frames += r.grounded as usize;
        world.step(DT);
    }
    assert!(
        grounded_frames >= 28,
        "fast controller grounded only {grounded_frames}/30 frames at rest"
    );
    let p0 = world.character_position(ch).unwrap();
    assert!(approx(p0.y, 0.92, 0.03), "resting capsule centre y = {}", p0.y);

    // Walk along +X at 4 m/s for one second.
    let mut walk_grounded = 0;
    let mut last = None;
    for _ in 0..60 {
        let r = world.move_character(ch, Vec3::new(4.0, 0.0, 0.0), DT).unwrap();
        walk_grounded += r.grounded as usize;
        last = Some(r);
        world.step(DT);
    }
    let last = last.unwrap();
    let end = world.character_position(ch).unwrap();
    assert!(
        last.grounded && walk_grounded >= 54,
        "fast controller grounded only {walk_grounded}/60 frames while walking"
    );
    assert!(
        approx(end.x - p0.x, 4.0, 0.3),
        "walked {} m in 1 s at 4 m/s",
        end.x - p0.x
    );
    assert!(approx(end.y, p0.y, 0.05), "y drifted from {} to {}", p0.y, end.y);
    assert!(
        last.velocity.x > 3.5 && last.velocity.x < 4.2,
        "velocity.x = {}",
        last.velocity.x
    );
    assert_eq!(world.character_grounded(ch), Some(true));
}

#[test]
fn fast_character_is_blocked_by_wall_and_reports_collision() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let wall = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 2.0, 5.0))
                .at(Vec3::new(3.0, 2.0, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let ch = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }

    let mut total_collisions = 0usize;
    let mut saw_wall = false;
    let mut wall_normal_x = 0.0f32;
    for _ in 0..120 {
        let res = world.move_character(ch, Vec3::new(4.0, 0.0, 0.0), DT).unwrap();
        total_collisions += res.collisions.len();
        for c in &res.collisions {
            if c.body == Some(wall) {
                saw_wall = true;
                wall_normal_x = c.normal.x;
            }
        }
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    // Wall face is at x = 2.5; capsule radius 0.35 + skin offset 0.02 -> stop near 2.13.
    assert!(
        end.x > 1.9 && end.x < 2.3,
        "character should stop at the wall, x = {}",
        end.x
    );
    assert!(total_collisions > 0, "expected collision events while pushed into the wall");
    assert!(saw_wall, "expected a collision attributed to the wall body");
    assert!(
        wall_normal_x < -0.7,
        "expected obstacle normal pointing back along -X, got {wall_normal_x}"
    );
}

#[test]
fn fast_character_climbs_gentle_slope_and_is_blocked_by_steep_slope() {
    // Gentle 15-degree ramp: climbable (max_slope_climb_angle = 45 deg).
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(ramp(15.0)).with_material(0.9, 0.0))
        .unwrap();
    let slope = 15.0_f32.to_radians().tan();
    let start_pos = Vec3::new(1.0, 1.0 * slope + 0.92, 0.0);
    let ch = world.create_character(&fast_desc(start_pos)).unwrap();
    world.step(DT);
    let mut grounded_frames = 0;
    for _ in 0..120 {
        let r = world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        grounded_frames += r.grounded as usize;
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    let advanced = end.x - start_pos.x;
    assert!(
        advanced > 4.0,
        "fast controller should climb a 15 degree slope, advanced {advanced} m (end {end:?})"
    );
    assert!(
        end.y > start_pos.y + 0.5,
        "fast controller should gain height on the ramp: start y {} end y {}",
        start_pos.y,
        end.y
    );
    assert!(
        grounded_frames > 80,
        "fast controller grounded only {grounded_frames}/120 frames on a gentle slope"
    );

    // Steep 60-degree ramp: not climbable.
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(ramp(60.0)).with_material(0.9, 0.0))
        .unwrap();
    let slope = 60.0_f32.to_radians().tan();
    let start_pos = Vec3::new(0.5, 0.5 * slope + 0.92, 0.0);
    let ch = world.create_character(&fast_desc(start_pos)).unwrap();
    world.step(DT);
    let mut sliding_frames = 0;
    for _ in 0..90 {
        let r = world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        sliding_frames += r.sliding_down_slope as usize;
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    assert!(
        end.x - start_pos.x < 1.5,
        "fast controller climbed a 60 degree slope: dx = {} (end {end:?})",
        end.x - start_pos.x
    );
    assert!(
        end.y - start_pos.y < 0.6,
        "fast controller gained too much height on a 60 degree slope: dy = {}",
        end.y - start_pos.y
    );
    assert!(
        sliding_frames > 0,
        "fast controller should report a non-walkable steep slope as sliding"
    );
}

#[test]
fn fast_character_steps_up_low_ledge() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    // Ledge 0.4 m high, 8 m long (z) starting at x = 1.5.
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(2.0, 0.2, 4.0))
                .at(Vec3::new(3.5, 0.2, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let mut desc = fast_desc(Vec3::new(0.0, 0.93, 0.0));
    desc.max_step_height = 0.5;
    desc.min_step_width = 0.35;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    // 70 steps at 3 m/s = 3.5 m: enough to reach, step up and walk on the ledge.
    for _ in 0..70 {
        world.move_character(ch, Vec3::new(3.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    let end = world.character_position(ch).unwrap();
    assert!(
        end.x > 2.2,
        "fast controller should have stepped onto the ledge, x = {} (y = {})",
        end.x,
        end.y
    );
    assert!(
        end.y > rest_y + 0.35,
        "fast controller should stand on top of the 0.4 m ledge: y {} vs rest {rest_y}",
        end.y
    );
}

#[test]
fn fast_character_jump_rises_and_lands() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let mut desc = fast_desc(Vec3::new(0.0, 0.93, 0.0));
    desc.jump_speed = 4.5;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let rest_y = world.character_position(ch).unwrap().y;
    assert_eq!(world.character_grounded(ch), Some(true));
    assert_eq!(world.jump_character(ch).unwrap(), true);
    assert_eq!(world.jump_character(ch).unwrap(), false);

    let mut max_y = rest_y;
    let mut landed = false;
    for _ in 0..90 {
        let r = world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
        let y = world.character_position(ch).unwrap().y;
        max_y = max_y.max(y);
        if max_y > rest_y + 0.5 && r.grounded && y < rest_y + 0.05 {
            landed = true;
        }
    }
    assert!(
        max_y - rest_y > 0.7 && max_y - rest_y < 1.6,
        "fast controller jump apex {} m above rest",
        max_y - rest_y
    );
    assert!(landed, "fast controller should land after the jump");
    assert_eq!(world.character_grounded(ch), Some(true));
    let final_y = world.character_position(ch).unwrap().y;
    assert!(approx(final_y, rest_y, 0.05), "final y {final_y} vs rest {rest_y}");
}

#[test]
fn fast_character_walks_on_bumpy_trimesh_without_sinking() {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(terrain_mesh(16, 2.0)).with_material(0.9, 0.0))
        .unwrap();
    let start = Vec3::new(0.0, terrain_height(0.0, 0.0) + 0.95, 0.0);
    let ch = world.create_character(&fast_desc(start)).unwrap();
    world.step(DT);
    let mut grounded_frames = 0;
    for i in 0..180 {
        // Slowly turning walk so the capsule crosses ridges in different directions.
        let yaw = (i / 30) as f32 * 1.1;
        let v = Vec3::new(yaw.sin(), 0.0, yaw.cos()) * 3.0;
        let r = world.move_character(ch, v, DT).unwrap();
        grounded_frames += r.grounded as usize;
        world.step(DT);
        let p = world.character_position(ch).unwrap();
        assert!(p.is_finite(), "non-finite position at frame {i}: {p:?}");
        let ground = terrain_height(p.x, p.z);
        assert!(
            p.y > ground - 0.05,
            "fast controller sank into the terrain at frame {i}: y={} ground={ground}",
            p.y
        );
        assert!(
            p.y < ground + 1.2,
            "fast controller floated away at frame {i}: y={} ground={ground}",
            p.y
        );
        assert!(
            p.x.abs() < 16.0 && p.z.abs() < 16.0,
            "fast controller left the terrain patch: {p:?}"
        );
    }
    assert!(
        grounded_frames >= 140,
        "fast controller grounded only {grounded_frames}/180 frames on gentle terrain"
    );
}

// ---------------------------------------------------------------------------
// Batched character movement
// ---------------------------------------------------------------------------

/// Four characters on flat ground walking towards a wall; identical setup in two worlds.
fn crowd_world(mode: ControllerMode) -> (RapierPhysicsWorld, Vec<gwe_physics::CharacterId>, BodyId) {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let wall = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 2.0, 8.0))
                .at(Vec3::new(4.0, 2.0, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    let mut chars = Vec::new();
    for (i, x) in [-6.0f32, -3.0, 0.0, 2.5].into_iter().enumerate() {
        let mut desc = CharacterControllerDesc::human(Vec3::new(x, 0.95, -2.0 + i as f32 * 0.4))
            .with_mode(mode);
        desc.max_step_height = 0.35;
        desc.snap_to_ground = 0.25;
        chars.push(world.create_character(&desc).unwrap());
    }
    world.step(DT);
    (world, chars, wall)
}

/// Desired velocity of crowd member `i` on step `step`.
fn crowd_velocity(i: usize, step: usize) -> Vec3 {
    let yaw = 0.2 * (step as f32) * 0.05 + i as f32 * 0.7;
    Vec3::new(yaw.sin() * 3.0 + 1.5, 0.0, yaw.cos() * 1.2)
}

#[test]
fn batch_move_matches_single_moves_for_both_modes() {
    for mode in [ControllerMode::Full, ControllerMode::Fast] {
        let (mut single, chars_single, _) = crowd_world(mode);
        let (mut batch, chars_batch, _) = crowd_world(mode);
        for step in 0..90 {
            for (i, id) in chars_single.iter().enumerate() {
                single.move_character(*id, crowd_velocity(i, step), DT).unwrap();
            }
            single.step(DT);

            let requests: Vec<CharacterMoveRequest> = chars_batch
                .iter()
                .enumerate()
                .map(|(i, id)| CharacterMoveRequest::new(*id, crowd_velocity(i, step)))
                .collect();
            let outcomes = batch.move_characters_batch(&requests, DT).unwrap();
            batch.step(DT);

            assert_eq!(outcomes.len(), chars_batch.len());
            for (i, out) in outcomes.iter().enumerate() {
                assert_eq!(out.error, None, "mode {mode:?} step {step} char {i}");
                let ps = single.character_position(chars_single[i]).unwrap();
                assert!(
                    vapprox(out.position, ps, 1.0e-5),
                    "mode {mode:?} step {step} char {i}: batch {:?} vs single {ps:?}",
                    out.position
                );
                assert_eq!(
                    out.grounded,
                    single.character_grounded(chars_single[i]).unwrap(),
                    "mode {mode:?} step {step} char {i}: grounded mismatch"
                );
            }
        }
    }
}

#[test]
fn batch_move_validates_arguments_and_reports_unknown_ids() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let ch = world.create_character(&fast_desc(Vec3::new(0.0, 0.93, 0.0))).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }

    // Unknown ids do not fail the whole call: the outcome carries the error.
    let bogus = gwe_physics::CharacterId(7777);
    let requests = [
        CharacterMoveRequest::new(bogus, Vec3::X),
        CharacterMoveRequest::new(ch, Vec3::new(1.0, 0.0, 0.0)),
    ];
    let out = world.move_characters_batch(&requests, DT).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].error, Some(PhysicsError::InvalidCharacter(bogus)));
    assert_eq!(out[1].error, None);
    assert_eq!(out[1].character, ch);
    assert!(out[1].grounded);
    assert!(vapprox(out[1].translation, Vec3::new(1.0, 0.0, 0.0) * DT, 1.0e-5));
    assert!(vapprox(world.character_position(ch).unwrap(), out[1].position, 1.0e-6));
    assert!(out[1].collisions().len() <= out[1].collision_count as usize);

    // A bogus huge id must not resize the duplicate-stamp table (OOM guard):
    // it still fails individually in the outcome.
    let huge = gwe_physics::CharacterId(u32::MAX);
    let requests = [
        CharacterMoveRequest::new(huge, Vec3::X),
        CharacterMoveRequest::new(ch, Vec3::new(0.5, 0.0, 0.0)),
    ];
    let out = world.move_characters_batch(&requests, DT).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].error, Some(PhysicsError::InvalidCharacter(huge)));
    assert_eq!(out[1].error, None);

    // A character may appear only once per batch.
    let dup = [
        CharacterMoveRequest::new(ch, Vec3::X),
        CharacterMoveRequest::new(ch, Vec3::X),
    ];
    assert!(matches!(
        world.move_characters_batch(&dup, DT),
        Err(PhysicsError::InvalidArgument(_))
    ));
    // Invalid dt / velocity fail the whole call.
    assert!(matches!(
        world.move_characters_batch(&[CharacterMoveRequest::new(ch, Vec3::X)], 0.0),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        world.move_characters_batch(
            &[CharacterMoveRequest::new(ch, Vec3::new(f32::NAN, 0.0, 0.0))],
            DT
        ),
        Err(PhysicsError::InvalidArgument(_))
    ));
    // An empty batch is fine.
    assert!(world.move_characters_batch(&[], DT).unwrap().is_empty());
    // The character is still usable after the rejected calls.
    let before = world.character_position(ch).unwrap();
    let out = world
        .move_characters_batch(&[CharacterMoveRequest::new(ch, Vec3::ZERO)], DT)
        .unwrap();
    assert_eq!(out[0].error, None);
    assert!(out[0].translation.length() < 0.01);
    assert!(vapprox(world.character_position(ch).unwrap(), before, 0.01));
}

#[test]
fn batch_move_handles_a_crowd_and_reports_wall_collisions() {
    for mode in [ControllerMode::Full, ControllerMode::Fast] {
        let (mut world, chars, wall) = crowd_world(mode);
        let mut wall_hits = 0u64;
        let mut grounded = 0u64;
        let mut samples = 0u64;
        for step in 0..90 {
            let requests: Vec<CharacterMoveRequest> = chars
                .iter()
                .enumerate()
                .map(|(i, id)| CharacterMoveRequest::new(*id, crowd_velocity(i, step)))
                .collect();
            let outcomes = world.move_characters_batch(&requests, DT).unwrap();
            world.step(DT);
            for out in &outcomes {
                assert_eq!(out.error, None);
                assert!(out.position.is_finite(), "mode {mode:?}: non-finite position");
                samples += 1;
                grounded += out.grounded as u64;
                for c in out.collisions() {
                    if c.body == Some(wall) {
                        wall_hits += 1;
                        assert!(c.normal.is_finite());
                    }
                }
            }
        }
        assert!(
            grounded as f64 / samples as f64 > 0.8,
            "mode {mode:?}: crowd grounded only {grounded}/{samples}"
        );
        assert!(wall_hits > 0, "mode {mode:?}: crowd never reported the wall");
        for id in &chars {
            let p = world.character_position(*id).unwrap();
            assert!(p.is_finite(), "mode {mode:?}: character left with a non-finite position");
            assert!(p.x < 5.8, "mode {mode:?}: character went through the wall: x = {}", p.x);
            assert!(p.y > -1.0, "mode {mode:?}: character fell through the ground: y = {}", p.y);
        }
    }
}

#[test]
fn character_state_roundtrip_and_validation() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let ch = world
        .create_character(&CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0)))
        .unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let standing = world.character_state(ch).expect("character state");
    assert!(standing.grounded);
    assert!(standing.vertical_velocity == 0.0, "vv = {}", standing.vertical_velocity);
    assert!(matches!(
        world.set_character_state(gwe_physics::CharacterId(999), &standing),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    assert!(world.character_state(gwe_physics::CharacterId(999)).is_none());
    let bad = gwe_physics::CharacterState::new(Vec3::new(f32::NAN, 0.0, 0.0), 0.0, false);
    assert!(matches!(
        world.set_character_state(ch, &bad),
        Err(PhysicsError::InvalidArgument(_))
    ));
    // Jump and take an airborne state mid-flight.
    assert!(world.jump_character(ch).unwrap());
    for _ in 0..4 {
        world.move_character(ch, Vec3::new(1.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    let airborne = world.character_state(ch).expect("airborne state");
    assert!(!airborne.grounded);
    assert!(airborne.vertical_velocity.is_finite());
    // Move further away, then restore the captured airborne state bit-exactly.
    for _ in 0..20 {
        world.move_character(ch, Vec3::new(-2.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    world.set_character_state(ch, &airborne).unwrap();
    let restored = world.character_state(ch).expect("restored state");
    assert_eq!(restored.position.x.to_bits(), airborne.position.x.to_bits());
    assert_eq!(restored.position.y.to_bits(), airborne.position.y.to_bits());
    assert_eq!(restored.position.z.to_bits(), airborne.position.z.to_bits());
    assert_eq!(
        restored.vertical_velocity.to_bits(),
        airborne.vertical_velocity.to_bits()
    );
    assert_eq!(restored.grounded, airborne.grounded);
}

#[test]
fn character_state_restore_continues_bit_exact() {
    for mode in [ControllerMode::Fast, ControllerMode::Full] {
        let mut a = RapierPhysicsWorld::new();
        add_flat_ground(&mut a);
        a.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.5, 4.0))
                .at(Vec3::new(4.0, 0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
        let mut desc = CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0));
        desc.mode = mode;
        let ca = a.create_character(&desc).unwrap();
        a.step(DT);
        for _ in 0..10 {
            a.move_character(ca, Vec3::ZERO, DT).unwrap();
            a.step(DT);
        }
        // Jump into the air and move horizontally before the branch point.
        assert!(a.jump_character(ca).unwrap());
        for _ in 0..5 {
            a.move_character(ca, Vec3::new(2.5, 0.0, 0.3), DT).unwrap();
            a.step(DT);
        }
        let snapshot = a.character_state(ca).unwrap();
        assert!(!snapshot.grounded, "mode {mode:?}: expected airborne state");

        // Independent world B with identical static geometry, restored at the
        // same branch point (including the broad-phase `step` the snapshot
        // loader performs).
        let mut b = RapierPhysicsWorld::new();
        add_flat_ground(&mut b);
        b.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.5, 4.0))
                .at(Vec3::new(4.0, 0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
        let cb = b.create_character(&desc).unwrap();
        b.step(DT);
        b.set_character_state(cb, &snapshot).unwrap();
        b.step(DT);

        // Continue both with the same inputs over ground contact, obstacle hit
        // and a second jump: every state and move result must match bit-for-bit.
        for tick in 0..150 {
            let vel = Vec3::new(2.5, 0.0, if tick < 60 { 0.3 } else { -0.2 });
            if tick == 80 {
                assert_eq!(a.jump_character(ca).unwrap(), b.jump_character(cb).unwrap());
            }
            let ra = a.move_character(ca, vel, DT).unwrap();
            let rb = b.move_character(cb, vel, DT).unwrap();
            assert_eq!(ra.translation.x.to_bits(), rb.translation.x.to_bits(), "mode {mode:?} tick {tick} tx");
            assert_eq!(ra.translation.y.to_bits(), rb.translation.y.to_bits(), "mode {mode:?} tick {tick} ty");
            assert_eq!(ra.translation.z.to_bits(), rb.translation.z.to_bits(), "mode {mode:?} tick {tick} tz");
            assert_eq!(ra.grounded, rb.grounded, "mode {mode:?} tick {tick} grounded");
            assert_eq!(ra.sliding_down_slope, rb.sliding_down_slope, "mode {mode:?} tick {tick} sliding");
            assert_eq!(ra.collisions.len(), rb.collisions.len(), "mode {mode:?} tick {tick} collisions");
            a.step(DT);
            b.step(DT);
            let sa = a.character_state(ca).unwrap();
            let sb = b.character_state(cb).unwrap();
            assert_eq!(sa.position.x.to_bits(), sb.position.x.to_bits(), "mode {mode:?} tick {tick} x");
            assert_eq!(sa.position.y.to_bits(), sb.position.y.to_bits(), "mode {mode:?} tick {tick} y");
            assert_eq!(sa.position.z.to_bits(), sb.position.z.to_bits(), "mode {mode:?} tick {tick} z");
            assert_eq!(
                sa.vertical_velocity.to_bits(),
                sb.vertical_velocity.to_bits(),
                "mode {mode:?} tick {tick} vv"
            );
            assert_eq!(sa.grounded, sb.grounded, "mode {mode:?} tick {tick} state grounded");
        }
    }
}

/// Compares two controller resume states bit-for-bit.
fn assert_resume_state_eq(a: &gwe_physics::CharacterResumeState, b: &gwe_physics::CharacterResumeState, context: &str) {
    assert_eq!(a.position.x.to_bits(), b.position.x.to_bits(), "{context}: x");
    assert_eq!(a.position.y.to_bits(), b.position.y.to_bits(), "{context}: y");
    assert_eq!(a.position.z.to_bits(), b.position.z.to_bits(), "{context}: z");
    assert_eq!(
        a.vertical_velocity.to_bits(),
        b.vertical_velocity.to_bits(),
        "{context}: vertical velocity"
    );
    assert_eq!(a.grounded, b.grounded, "{context}: grounded");
    assert_eq!(
        a.support_y.map(f32::to_bits),
        b.support_y.map(f32::to_bits),
        "{context}: support height"
    );
}

#[test]
fn character_resume_state_roundtrip_and_validation() {
    let mut world = RapierPhysicsWorld::new();
    add_flat_ground(&mut world);
    let mut desc = CharacterControllerDesc::human(Vec3::new(0.0, 0.93, 0.0));
    desc.mode = ControllerMode::Fast;
    let ch = world.create_character(&desc).unwrap();
    world.step(DT);
    for _ in 0..10 {
        world.move_character(ch, Vec3::ZERO, DT).unwrap();
        world.step(DT);
    }
    let resume = world.character_resume_state(ch).expect("resume state");
    assert!(resume.grounded, "standing on flat ground must be grounded");
    // The Fast controller caches the support height: on flat ground y = 0.
    let support = resume.support_y.expect("fast controller caches the support height");
    assert!(approx(support, 0.0, 0.01), "support height {support}");
    // The contract-level state is the same without the cached support.
    let contract = world.character_state(ch).expect("character state");
    assert_eq!(resume.state(), contract);
    assert_eq!(gwe_physics::CharacterResumeState::from(contract).support_y, None);
    // Unknown ids are reported as such.
    assert!(world.character_resume_state(gwe_physics::CharacterId(999)).is_none());
    assert!(matches!(
        world.set_character_resume_state(gwe_physics::CharacterId(999), &resume),
        Err(PhysicsError::InvalidCharacter(_))
    ));
    // A non-finite position, vertical velocity or support height is rejected.
    for bad in [
        gwe_physics::CharacterResumeState::new(resume.position, 0.0, true, Some(f32::NAN)),
        gwe_physics::CharacterResumeState::new(resume.position, f32::INFINITY, true, Some(0.0)),
        gwe_physics::CharacterResumeState::new(Vec3::new(f32::NAN, 0.0, 0.0), 0.0, true, None),
    ] {
        assert!(matches!(
            world.set_character_resume_state(ch, &bad),
            Err(PhysicsError::InvalidArgument(_))
        ));
    }
    // Move away, then restore the captured state bit-exactly.
    for _ in 0..20 {
        world.move_character(ch, Vec3::new(1.0, 0.0, 0.0), DT).unwrap();
        world.step(DT);
    }
    world.set_character_resume_state(ch, &resume).unwrap();
    let restored = world.character_resume_state(ch).expect("restored resume state");
    assert_resume_state_eq(&restored, &resume, "resume state roundtrip");
}

/// Plan 93/S1: on a slope the cached support height differs from the flat
/// fallback (`pos.y - flat_target`) a restore without it derives, so the
/// restored controller must keep it to continue the continuous run
/// bit-for-bit.
#[test]
fn character_resume_state_restore_continues_bit_exact_on_slope() {
    let build = || {
        let mut world = RapierPhysicsWorld::new();
        add_flat_ground(&mut world);
        world
            .add_body(&BodyDesc::static_body(ramp(20.0)).with_material(0.9, 0.0))
            .unwrap();
        // The ramp only rises above the y = 0 ground for x > 0, so start on
        // the positive half of the slope.
        let mut desc = CharacterControllerDesc::human(Vec3::new(2.0, 1.75, 0.0));
        desc.mode = ControllerMode::Fast;
        let character = world.create_character(&desc).unwrap();
        world.step(DT);
        (world, character)
    };
    let (mut a, ca) = build();
    for _ in 0..30 {
        a.move_character(ca, Vec3::new(1.5, 0.0, 0.0), DT).unwrap();
        a.step(DT);
    }
    let snapshot = a.character_resume_state(ca).expect("resume state");
    assert!(snapshot.grounded, "walking up a 20 degree ramp keeps the capsule grounded");
    let support = snapshot.support_y.expect("fast controller caches the support height");
    let flat_target = 0.55 + 0.35 + 0.02;
    let fallback = snapshot.position.y - flat_target;
    assert!(
        (support - fallback).abs() > 0.005,
        "cached support {support} must differ from the flat fallback {fallback}"
    );

    // Branch B: fresh world restored from the resume state, including the
    // broad-phase `step` the snapshot loader performs.
    let (mut b, cb) = build();
    b.set_character_resume_state(cb, &snapshot).unwrap();
    assert_resume_state_eq(
        &b.character_resume_state(cb).unwrap(),
        &snapshot,
        "restore roundtrip on slope",
    );
    a.step(DT);
    b.step(DT);

    for tick in 0..60 {
        let vel = Vec3::new(1.5, 0.0, 0.0);
        let ra = a.move_character(ca, vel, DT).unwrap();
        let rb = b.move_character(cb, vel, DT).unwrap();
        for (name, x, y) in [
            ("x", ra.translation.x, rb.translation.x),
            ("y", ra.translation.y, rb.translation.y),
            ("z", ra.translation.z, rb.translation.z),
        ] {
            assert_eq!(x.to_bits(), y.to_bits(), "tick {tick}: translation {name}");
        }
        assert_eq!(ra.grounded, rb.grounded, "tick {tick}: grounded");
        assert_eq!(ra.sliding_down_slope, rb.sliding_down_slope, "tick {tick}: sliding");
        assert_eq!(ra.collisions.len(), rb.collisions.len(), "tick {tick}: collisions");
        a.step(DT);
        b.step(DT);
        let sa = a.character_resume_state(ca).unwrap();
        let sb = b.character_resume_state(cb).unwrap();
        assert_resume_state_eq(&sa, &sb, &format!("tick {tick} after step"));
    }
}

#[test]
fn material_contacts_follow_triangle_order_on_both_sides() {
    use gwe_physics::ImpactSurface::*;
    let mut world = RapierPhysicsWorld::new();
    let body = world.add_body(&BodyDesc::static_body(flat_ground())).unwrap();
    world.set_triangle_materials(body, [4, 9].into_iter(), [(9, "materials/wood"), (4, "metal_plate")].into_iter());
    world.step(DT);
    for y in [-1.0, 1.0] {
        for (x, surface) in [(-5.0, Metal), (5.0, Wood)] {
            let hit = world.cast_ray(Vec3::new(x, y, x), Vec3::new(0.0, -y, 0.0), 2.0);
            assert_eq!(hit.surface, Some(surface));
            assert_eq!(hit.normal.y, y);
        }
    }
    let player = world.create_character(&CharacterControllerDesc::human(Vec3::Y)).unwrap();
    world.step(DT);
    let state = world.character_resume_state(player).unwrap();
    let (scene, _, _) = world.character_scene(player).unwrap().into_queries(&state).unwrap();
    for queries in [&world, &scene] {
        assert_eq!(queries.footstep_material(Vec3::new(-5., 0., -5.)), Some(4));
        assert_eq!(queries.footstep_material(Vec3::new(5., 0., 5.)), Some(9));
        assert_eq!(queries.footstep_material(Vec3::Y), None);
    }
    world.set_triangle_materials(body, [4].into_iter(), [(4, "metal")].into_iter());
    assert_eq!(world.cast_ray(Vec3::new(-5.0, 1.0, -5.0), -Vec3::Y, 2.0).surface, None);
}
