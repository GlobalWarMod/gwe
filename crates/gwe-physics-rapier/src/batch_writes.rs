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
