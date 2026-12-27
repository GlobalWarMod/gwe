use super::*;

#[test]
fn unchanged_checks_both_poses_and_exact_target_bits() {
    let mut bodies = RigidBodySet::new();
    let h = bodies.insert(RigidBodyBuilder::kinematic_position_based());
    assert!(unchanged_translation(&bodies, h, Vector::ZERO));
    assert!(!unchanged_translation(
        &bodies,
        h,
        Vector::new(-0.0, 0., 0.)
    ));
    bodies
        .get_mut(h)
        .unwrap()
        .set_next_kinematic_translation(Vector::X);
    // Returning to the present position must cancel a pending translation.
    assert!(!unchanged_translation(&bodies, h, Vector::ZERO));
    // Reissuing a pending translation may wake the body.
    assert!(!unchanged_translation(&bodies, h, Vector::X));
}

#[test]
fn large_reordered_batches_preserve_state_across_removal_teleport_and_step() {
    const DT: f32 = 1.0 / 60.0;
    let n = BATCH_APPLY_PARALLEL_THRESHOLD;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    pool.install(|| {
        let make = |filter| {
            let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
            world.filter_body_writes = filter;
            let mut ids = Vec::new();
            for i in 0..=n {
                let desc = CharacterControllerDesc {
                    mode: ControllerMode::Fast,
                    position: Vec3::new((i % 128) as f32 * 4., 1., (i / 128) as f32 * 4.),
                    ..Default::default()
                };
                ids.push(world.create_character(&desc).unwrap());
            }
            world.remove_character(ids[17]).unwrap();
            ids.push(
                world
                    .create_character(&CharacterControllerDesc::human(Vec3::new(-4., 1., 0.)))
                    .unwrap(),
            );
            world.step(DT);
            (world, ids)
        };
        let (mut reference, ids) = make(false);
        let (mut changed, other) = make(true);
        assert_eq!(ids, other);
        let mut requests: Vec<_> = ids
            .iter()
            .rev()
            .map(|&id| CharacterMoveRequest::new(id, Vec3::ZERO))
            .collect();
        for (frame, len) in [n - 1, n, n + 1, n + 2, n + 2].into_iter().enumerate() {
            if frame == 2 {
                for world in [&mut reference, &mut changed] {
                    world
                        .translate_character(ids[24], Vec3::new(0., 2., -4.))
                        .unwrap();
                }
            }
            requests.rotate_left(11);
            for (i, r) in requests.iter_mut().enumerate() {
                r.desired_velocity = if frame == 1 && i % 4 == 0 {
                    Vec3::X
                } else {
                    Vec3::ZERO
                };
            }
            let a = reference
                .move_characters_batch(&requests[..len], DT)
                .unwrap();
            let b = changed.move_characters_batch(&requests[..len], DT).unwrap();
            for (left, right) in a.iter().zip(&b) {
                assert_eq!(left, right);
            }
            if frame == 1 {
                let writes = changed.batch_computed[..len]
                    .iter()
                    .flatten()
                    .filter(|v| v.target.is_some())
                    .count();
                assert!(writes > 0 && writes < n / 2, "writes={writes}");
            }
            // Two batches can run before one step.
            if frame != 1 {
                reference.step(DT);
                changed.step(DT);
            }
            for &id in &ids {
                assert_eq!(reference.character_state(id), changed.character_state(id));
                let Some(entry) = reference.characters[id.0 as usize].as_ref() else {
                    continue;
                };
                let left = &reference.bodies[entry.body];
                let right =
                    &changed.bodies[changed.characters[id.0 as usize].as_ref().unwrap().body];
                assert_eq!(left.position(), right.position());
                assert_eq!(left.next_position(), right.next_position());
                assert_eq!(left.linvel(), right.linvel());
                assert_eq!(left.is_sleeping(), right.is_sleeping());
            }
        }
    });
}

#[test]
fn resting_batch_rechecks_state_and_static_scene() {
    const DT: f32 = 1.0 / 60.0;
    let mut world = RapierPhysicsWorld::new();
    // At this height the support probe reaches an exact fixed point.
    let floor = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(10., 0.5, 10.))
                .at(Vec3::new(0., 7.5, 0.)),
        )
        .unwrap();
    let mut desc = CharacterControllerDesc::human(Vec3::new(0., 8.92, 0.));
    desc.mode = ControllerMode::Fast;
    let a = world.create_character(&desc).unwrap();
    let b = world.create_character(&desc).unwrap();
    world.step(DT);
    let idle = |id| CharacterMoveRequest::new(id, Vec3::ZERO);
    let check = |w: &mut RapierPhysicsWorld, id, dt, expected| {
        let out = w.move_characters_batch(&[idle(id)], dt).unwrap();
        assert_eq!(w.batch_computed[0].as_ref().unwrap().reused, expected);
        w.step(dt);
        out[0].grounded
    };
    for _ in 0..6 {
        world.move_characters_batch(&[idle(a), idle(b)], DT).unwrap();
        world.step(DT);
    }
    assert!(check(&mut world, a, DT, true));
    assert!(check(&mut world, b, DT, false)); // Same pose, different controller.
    assert!(check(&mut world, b, DT, true));
    assert!(check(&mut world, b, DT * 0.5, false));
    assert!(check(&mut world, b, DT * 0.5, true));
    world.set_gravity(Vec3::new(0., -5., 0.)).unwrap();
    assert!(check(&mut world, b, DT * 0.5, false));
    assert!(check(&mut world, b, DT * 0.5, true));
    let entry = world.character(b).unwrap();
    // Even a single representable change must force a fresh probe.
    let mut pos = from_vec(entry.position);
    pos.y = f32::from_bits(pos.y.to_bits() + 1);
    world.translate_character(b, pos).unwrap();
    assert!(check(&mut world, b, DT * 0.5, false));
    world.translate_character(b, Vec3::new(2., 8.92, 0.)).unwrap();
    assert!(check(&mut world, b, DT * 0.5, false));
    assert!(check(&mut world, b, DT * 0.5, true));
    world
        .set_body_transform(
            floor,
            Transform::new(Vec3::new(0., -4., 0.), Quat::IDENTITY),
        )
        .unwrap();
    world.step(DT);
    assert!(!check(&mut world, b, DT * 0.5, false));
}

#[test]
fn resting_batch_matches_fresh_queries_on_stop_jump_and_restart() {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(20., 0.5, 20.))
                .at(Vec3::new(0., 7.5, 0.)),
        )
        .unwrap();
    let mut desc = CharacterControllerDesc::human(Vec3::new(0., 8.92, 0.));
    desc.mode = ControllerMode::Fast;
    let id = world.create_character(&desc).unwrap();
    let dt = 1. / 60.;
    world.step(dt);
    let mut reused = 0;
    for tick in 0..120 {
        if tick == 30 {
            assert!(world.jump_character(id).unwrap());
        }
        let velocity = if (10..23).contains(&tick) || tick > 109 {
            Vec3::X
        } else {
            Vec3::ZERO
        };
        let entry = world.character(id).unwrap();
        let fresh = world.move_ctx().compute_move(
            &entry.setup(),
            entry.state(),
            to_vec(velocity),
            dt,
            false,
        );
        let req = CharacterMoveRequest::new(id, velocity);
        let batch = world.move_characters_batch(&[req], dt).unwrap();
        assert_eq!(batch[0], applied_outcome(&req, &fresh, dt));
        let row = world.batch_computed[0].as_ref().unwrap();
        reused += usize::from(row.reused);
        assert_eq!(row.velocity, fresh.velocity);
        assert_eq!(row.support_y, fresh.support_y);
        assert_eq!(row.vertical_velocity, fresh.vertical_velocity);
        world.step(dt);
    }
    assert!(reused > 0);
}
