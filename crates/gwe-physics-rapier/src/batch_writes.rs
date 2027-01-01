use super::*;

#[test]
fn crowd_colliders_share_only_identical_capsule_geometry() {
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    let mut desc = CharacterControllerDesc::human(Vec3::ZERO);
    let a = world.create_character(&desc).unwrap();
    desc.position = Vec3::X * 4.;
    desc.mode = ControllerMode::Fast;
    let b = world.create_character(&desc).unwrap();
    desc.radius = desc.radius.next_up();
    desc.position = Vec3::X * 8.;
    let c = world.create_character(&desc).unwrap();
    desc.half_height = desc.half_height.next_up();
    desc.position = Vec3::X * 12.;
    let d = world.create_character(&desc).unwrap();
    let shape = |id: CharacterId| {
        let handle = world.characters[id.0 as usize].as_ref().unwrap().collider;
        &world.colliders[handle].shared_shape().0
    };
    assert!(Arc::ptr_eq(shape(a), shape(b)));
    assert!(!Arc::ptr_eq(shape(b), shape(c)));
    assert!(!Arc::ptr_eq(shape(c), shape(d)));
    world.remove_character(a).unwrap();
    world.remove_character(d).unwrap();
    let e = world.create_character(&desc).unwrap();
    world.step(1. / 60.);
    for (x, expected) in [(0., None), (4., Some(b)), (8., Some(c)), (12., Some(e))] {
        assert_eq!(world.cast_ray(Vec3::new(x, 2., 0.), -Vec3::Y, 4.).character, expected);
    }
}

#[cfg(feature = "parallel")]
#[test]
fn direct_motion_publication_covers_factory_and_bounds_large_queues() {
    for width in [12, 21, 24] {
        let count = 50_000usize.div_ceil(CrowdStep::motion_block(50_000, width));
        assert!(CrowdStep::publish_motion_blocks(count, width));
    }
    assert!(!CrowdStep::publish_motion_blocks(100, 7));
    assert!(CrowdStep::publish_motion_blocks(384, 8));
    assert!(!CrowdStep::publish_motion_blocks(385, 8));
    assert!(CrowdStep::publish_motion_blocks(1024, 32));
    assert!(!CrowdStep::publish_motion_blocks(1025, 32));
}

#[cfg(feature = "parallel")]
#[test]
fn dense_motion_grain_keeps_full_blocks_when_enough_work_is_available() {
    assert_eq!(CrowdStep::motion_block(8191, 21), 128);
    assert_eq!(CrowdStep::motion_block(8192, 21), 64);
    assert_eq!(CrowdStep::motion_block(10_000, 21), 64);
    assert_eq!(CrowdStep::motion_block(32_767, 24), 64);
    assert_eq!(CrowdStep::motion_block(32_768, 4), 128);
    assert_eq!(CrowdStep::motion_block(32_768, 8), 128);
    assert_eq!(CrowdStep::motion_block(32_768, 16), 64);
    assert_eq!(CrowdStep::motion_block(50_000, 21), 80);
    assert_eq!(CrowdStep::motion_block(50_000, 32), 64);
    for rows in (80..=128).step_by(16) {
        assert_eq!(CrowdStep::motion_block(rows * 28 * 21 - 1, 21), rows - 16);
        assert_eq!(CrowdStep::motion_block(rows * 28 * 21, 21), rows);
    }
}

#[cfg(feature = "parallel")]
#[test]
fn dense_motion_tail_distinguishes_queue_gaps_ties_and_block_time() {
    // Last start need not be the last finish. A gap before a late
    // block starts must not count towards time alone on the pool.
    assert_eq!(CrowdStep::motion_tail(&[(2, 20), (10, 15)], 24), [18, 4, 10, 2, 18, 5]);
    assert_eq!(CrowdStep::motion_tail(&[(1, 8), (17, 20)], 21), [7, 1, 17, 17, 3, 3]);
    for samples in [[(3, 8), (4, 8)], [(4, 8), (3, 8)]] {
        assert_eq!(CrowdStep::motion_tail(&samples, 8), [5, 0, 4, 3, 5, 0]);
    }
}

#[test]
fn velocity_updates_do_not_cancel_previous_movers_or_pre_batch_edits() {
    let mut pending = Vec::new();
    for (count, corrected) in [(4097, 512), (8321, 512), (1089, 511), (1025, 512), (4097, 1024)] {
        let targets: Vec<_> = (0..count).rev().step_by(2).map(CharacterId).collect();
        let edits: Vec<_> = [0, 1, count - 1].into_iter()
            .chain(2..2 + corrected).map(CharacterId).collect();
        let mut active = vec![0u64; (count as usize).div_ceil(64)];
        // Slots 63/64 straddle a mask boundary and both received a correction.
        active[0] = 1 << 63;
        active[1] = 1;
        let mut expected = active.clone();
        let filtered = corrected >= 512 && corrected as usize >= targets.len() / 8;
        for id in edits[..3].iter().chain(targets.iter().filter(|id| {
            !filtered || !edits.contains(id)
        })) {
            let i = id.0 as usize;
            expected[i / 64] |= 1 << (i % 64);
        }
        CrowdStep::mark_velocity_updates(&mut active, &mut pending, &targets, &edits, 3);
        assert_eq!(active, expected, "size {count}, corrections {corrected}");
    }
}

#[test]
fn capsule_velocity_matches_rapier_bits_across_rounding_boundaries() {
    use rapier3d::dynamics::RigidBodyPosition;

    // At a power of two, even a one-ULP move can disappear when
    // translating back from the centre of mass in Rapier's pose error.
    let positions = [
        Vector::ZERO,
        Vector::new(-0.0, 0.0, -0.0),
        Vector::new(0.0, -0.0, 0.0),
        Vector::new(1.0, -1.0, 1024.0),
        Vector::new(1.0_f32.next_down(), -1.0_f32.next_down(), 1024.0_f32.next_up()),
        Vector::new(-379.0625, 0.92, 0.012),
        Vector::new(-379.09375, 0.92, -0.006),
        Vector::new(1.0e-20, -1.0e-20, 1.0e20),
    ];
    let mut differs_from_simple_delta = false;
    for from in positions {
        for to in positions {
            for inv_dt in [1.0, 1.0 / (1.0 / 60.0), 120.0] {
                let expected = RigidBodyPosition {
                    position: Pose::from_translation(from),
                    next_position: Pose::from_translation(to),
                }
                .interpolate_velocity(inv_dt, Vector::ZERO)
                .linvel;
                let got = CrowdStep::translation_velocity(from, to, Vector::ZERO, inv_dt);
                assert_eq!(
                    got.to_array().map(f32::to_bits),
                    expected.to_array().map(f32::to_bits),
                    "{from:?} -> {to:?}, inv_dt={inv_dt}"
                );
                differs_from_simple_delta |= expected != (to - from) * inv_dt;
            }
        }
    }
    assert!(differs_from_simple_delta);
}

#[test]
fn translation_velocity_preserves_rapier_rounding() {
    use rapier3d::dynamics::RigidBodyPosition;

    let mut differs_from_naive = false;
    for x in [-1024.5, -12.75, -0.0, 0.0, 0.1, 150.25, 1000000.0] {
        let from = Vector::new(x, 0.92, -x);
        for to in [from, from + Vector::splat(0.03), Vector::new(0.3, -0.15, 5.)] {
            for local_com in [Vector::ZERO, Vector::new(0.08, -0.12, 0.33)] {
                let poses = RigidBodyPosition {
                    position: Pose::from_translation(from),
                    next_position: Pose::from_translation(to),
                };
                for inv_dt in [30., 60., 144.] {
                    let expected = poses.interpolate_velocity(inv_dt, local_com).linvel;
                    let actual = CrowdStep::translation_velocity(from, to, local_com, inv_dt);
                    assert_eq!(actual, expected);
                    differs_from_naive |= expected != (to - from) * inv_dt;
                }
            }
        }
    }
    assert!(differs_from_naive);
}

#[test]
fn dense_write_flags_keep_order_and_ignore_padding() {
    for n in 0u32..=33 {
        for invalid in [None, Some(n / 2), Some(n.saturating_sub(1))] {
            let mut crowd = CrowdStep::default();
            let first = CharacterId(101);
            let mut expected = Vec::new();
            for i in 0..n {
                let mut flags = if i % 2 == 0 { CrowdStep::REUSED } else { 0 };
                if i % 3 != 0 || Some(i) == invalid {
                    flags |= CrowdStep::WRITE;
                    expected.push(CharacterId(first.0 + i));
                }
                if Some(i) == invalid {
                    flags |= CrowdStep::INVALID;
                }
                crowd.decisions.push(flags);
            }
            crowd.defer_dense(first);
            assert_eq!(crowd.targets, expected);
            assert_eq!(crowd.blocked, invalid.is_some() && n != 0);
        }
    }
}

#[test]
fn unchanged_checks_both_poses_and_exact_target_bits() {
    let mut world = RapierPhysicsWorld::new();
    let id = world
        .create_character(&CharacterControllerDesc::human(Vec3::ZERO))
        .unwrap();
    let entry = world.characters[id.0 as usize].as_ref().unwrap();
    for step in [None, Some(1)] {
        assert!(unchanged_batch_target(&world.bodies, entry, Vector::ZERO, step));
        assert!(!unchanged_batch_target(
            &world.bodies,
            entry,
            Vector::new(-0.0, 0., 0.),
            step,
        ));
    }
    let h = entry.body;
    world
        .bodies
        .get_mut(h)
        .unwrap()
        .set_next_kinematic_translation(Vector::X);
    // Returning to the present position must cancel a pending translation.
    assert!(!unchanged_translation(&world.bodies, h, Vector::ZERO));
    // Reissuing a pending translation may wake the body.
    assert!(!unchanged_translation(&world.bodies, h, Vector::X));
}

#[test]
fn dense_batch_matches_single_thread_with_holes_and_reordered_calls() {
    const DT: f32 = 1.0 / 60.0;
    let n = BATCH_APPLY_PARALLEL_THRESHOLD;
    let make = || {
        let mut world = RapierPhysicsWorld::new();
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, 600.))
                    .at(Vec3::new(0., -0.5, 0.)),
            )
            .unwrap();
        for i in 0..=n {
            let mut desc = CharacterControllerDesc::human(Vec3::new(
                (i % 128) as f32 * 3.,
                0.92,
                (i / 128) as f32 * 3.,
            ));
            if i % 127 != 0 {
                desc.mode = ControllerMode::Fast;
            }
            assert_eq!(
                world.create_character(&desc).unwrap(),
                CharacterId(i as u32)
            );
        }
        world.remove_character(CharacterId(51)).unwrap();
        world.step(DT);
        world
    };
    let mut reference = make();
    let mut actual = make();
    let single = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let workers = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    // Offset by one so that request index and character ID differ.
    let mut requests: Vec<_> = (1..=n)
        .map(|i| CharacterMoveRequest::new(CharacterId(i as u32), Vec3::X))
        .collect();
    for frame in 0..4 {
        if frame == 1 || frame == 2 {
            requests.swap(0, n - 1);
        }
        if frame == 2 {
            requests[0].desired_velocity = Vec3::ZERO;
        }
        let expected = single.install(|| reference.move_characters_batch(&requests, DT).unwrap());
        let result = workers.install(|| actual.move_characters_batch(&requests, DT).unwrap());
        assert_eq!(expected, result);
        assert!(result[50].error.is_some());
        assert_eq!(actual.batch_epoch, u32::from(frame >= 1));
        if frame != 1 {
            reference.step(DT);
            actual.step(DT);
        }
        for i in 0..=n {
            let id = CharacterId(i as u32);
            assert_eq!(
                actual.character_resume_state(id),
                reference.character_resume_state(id)
            );
        }
    }
    let before = actual.character_resume_state(CharacterId(1));
    requests[n - 1] = requests[0];
    assert!(actual.move_characters_batch(&requests, DT).is_err());
    assert_eq!(actual.character_resume_state(CharacterId(1)), before);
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
fn spawn_cache_is_live_after_terrain_step_and_rechecks_inputs() {
    const DT: f32 = 1. / 60.;
    let make = || {
        let mut world = RapierPhysicsWorld::new();
        world.guard_npc_walks(true);
        world.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(12., 0.5, 12.))
                .at(Vec3::new(0., 7.5, 0.)),
        ).unwrap();
        world.step(DT);
        let ids = [0., 3., 6., 9.].map(|x| {
            let y = if x == 9. { 12.0 } else { 8.92 };
            let mut desc = CharacterControllerDesc::human(Vec3::new(x, y, 0.));
            desc.mode = ControllerMode::Fast;
            world.create_character(&desc).unwrap()
        });
        (world, ids)
    };
    let (mut warm, ids) = make();
    let (mut cold, _) = make();
    warm.warm_spawn_moves(&ids, DT);
    let id = ids[0];
    let row = warm.batch_computed[0].as_ref().unwrap();
    let entry = warm.character(id).unwrap();
    assert!(row.cached_result(id, DT, entry, Vector::ZERO).is_some());
    assert!(row.cached_result(id, DT, entry, Vector::X).is_none());
    assert!(row.cached_result(id, DT * 0.5, entry, Vector::ZERO).is_none());
    assert!(row.cached_result(ids[1], DT, entry, Vector::ZERO).is_none());
    let mut req = ids.map(|id| CharacterMoveRequest::new(id, Vec3::ZERO));
    req[1].desired_velocity = Vec3::Z;
    for world in [&mut warm, &mut cold] {
        world.translate_character(ids[2], Vec3::new(7., 8.92, 0.)).unwrap();
    }
    for tick in 0..2 {
        let a = warm.move_characters_batch(&req, DT).unwrap();
        let b = cold.move_characters_batch(&req, DT).unwrap();
        assert_eq!(a, b);
        if tick == 0 {
            let consumed = warm.batch_computed[0].as_ref().unwrap();
            assert!(warm.batch_computed[3].as_ref().unwrap().cached.is_none());
            let cache = consumed.cached.as_ref().expect("flat spawn should settle");
            assert!(!cache.spawned && cache.rest_dy.is_none());
            assert_eq!(cache.start, consumed.position);
            assert_ne!(cache.translation.y, 0.0);
            assert!(!consumed.reused && !consumed.walk_reused);
        } else {
            assert!(warm.batch_computed[0].as_ref().unwrap().reused);
        }
        warm.step(DT);
        cold.step(DT);
    }
    warm.warm_spawn_moves(&[], DT);
    assert_eq!(warm.batch_computed.len(), ids.len());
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
fn repeated_walk_after_correction_requires_identical_input_and_policy() {
    let dt = 1. / 60.;
    let mut world = RapierPhysicsWorld::new();
    world.add_body(
        &BodyDesc::static_body(ColliderShape::cuboid(20., 0.5, 20.))
            .at(Vec3::new(0., 7.5, 0.)),
    ).unwrap();
    let start = Vec3::new(0., 8.92, 0.);
    let mut desc = CharacterControllerDesc::human(start);
    desc.mode = ControllerMode::Fast;
    let id = world.create_character(&desc).unwrap();
    world.step(dt);
    for _ in 0..4 {
        world.move_characters_batch(&[CharacterMoveRequest::new(id, Vec3::ZERO)], dt).unwrap();
        world.step(dt);
    }
    let check = |w: &mut RapierPhysicsWorld, desired, expected| {
        let entry = w.character(id).unwrap();
        let fresh = w.move_ctx().compute_move(
            &entry.setup(), entry.state(), to_vec(desired), dt, false,
        );
        let req = CharacterMoveRequest::new(id, desired);
        let batch = w.move_characters_batch(&[req], dt).unwrap();
        assert_eq!(batch[0], applied_outcome(&req, &fresh, dt));
        assert_eq!(w.batch_computed[0].as_ref().unwrap().reused, expected);
        w.translate_character(id, start).unwrap();
        w.step(dt);
    };
    check(&mut world, Vec3::X, false);
    check(&mut world, Vec3::X, true);
    check(&mut world, -Vec3::X, false);
    check(&mut world, -Vec3::X, true);
    world.guard_npc_walks(true);
    check(&mut world, -Vec3::X, false);
    check(&mut world, -Vec3::X, true);
    world.translate_character(id, start + Vec3::Z).unwrap();
    check(&mut world, -Vec3::X, false);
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

#[test]
fn translated_capsule_bounds_match_parry_at_leaf_boundaries() {
    use rapier3d::parry::bounding_volume::BoundingVolume;

    for (half, radius) in [(0.0, 0.1), (0.53, 0.35), (1.1, 0.25)] {
        let shape = Capsule::new_y(half, radius);
        for y in [-4096.0_f32, -half, 0., half, 0.92, 1024., 1.0e20] {
            for margin in [0., 0.001, 0.005, 0.125] {
                let position = Vector::new(y.next_down(), y, y.next_up());
                let expected = shape.aabb(&Pose::from_translation(position)).loosened(margin);
                assert_eq!(CrowdStep::capsule_bounds(&shape, position, margin), expected);
            }
        }
    }
}

#[test]
fn crowd_filter_keeps_escaping_leaves_in_request_order() {
    // Exercise both sides of the conservative padding threshold.
    for n in [546, 547, 2_051, 8_203, LARGE_CROWD_BODIES + 17] {
        check_filter_order(n);
    }
}

fn check_filter_order(n: usize) {
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    let mut handles = Vec::new();
    let mut ids = Vec::new();
    for i in 0..n {
        let pos = Vec3::new(i as f32 * 2., 1., 0.);
        let id = world
            .create_character(&CharacterControllerDesc::human(pos))
            .unwrap();
        handles.push(world.character(id).unwrap().collider);
        ids.push(id);
    }
    world.step(1. / 60.);
    // Force an in-place refit. Newly inserted leaves need not have slack.
    for &h in &handles {
        let co = &mut world.colliders[h];
        co.set_translation(co.translation() + Vector::Z);
    }
    world.broad_phase.update(
        &world.integration_parameters,
        &world.colliders,
        &world.bodies,
        &handles,
        &[],
        &mut Vec::new(),
    );
    handles.reverse();
    ids.reverse();
    let prefix = handles.len().div_ceil(16);
    let positions: Vec<_> = handles
        .iter()
        .map(|&h| world.colliders[h].translation())
        .collect();
    let params = IntegrationParameters {
        dt: 0.,
        ..Default::default()
    };
    let mut crowd = CrowdStep::default();
    let pool = |threads| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
    };
    let workers = [pool(1), pool(4), pool(2)];
    // Include a partial word, an escape at the very end, and both sides of
    // the bulk threshold. Mix the new masks with stale bits from prior runs.
    for escapes in [n, 0, prefix - 1, prefix, prefix + 1, 200, 1] {
        let mut expected = Vec::new();
        let mut padding = prefix.saturating_sub(escapes);
        for (i, &h) in handles.iter().enumerate() {
            let co = &mut world.colliders[h];
            let escaped = (i + 1) * escapes / n != i * escapes / n;
            let delta = if escaped { 2. } else { 0.001 };
            co.set_translation(positions[i] + Vector::Z * delta);
            let ch = world.characters[ids[i].0 as usize].as_mut().unwrap();
            ch.position = co.translation();
            ch.edited_step = if i < 3 { world.steps } else { u64::MAX };
            if escaped {
                expected.push(h);
            } else if padding > 0 {
                expected.push(h);
                padding -= 1;
            }
        }
        // The overlap path must preserve bounds even when Rapier cannot
        // look up the parent of a capsule. Check both pair filters too.
        let empty = RigidBodySet::new();
        let tree = world.query_pipeline(QueryFilter::default()).bvh;
        for &h in &handles {
            let co = &world.colliders[h];
            assert_eq!(
                co.compute_collision_aabb(params.prediction_distance() * 0.5),
                co.compute_broad_phase_aabb(&params, &world.bodies)
            );
            assert_eq!(
                co.compute_broad_phase_aabb(&params, &empty),
                co.compute_broad_phase_aabb(&params, &world.bodies)
            );
        }
        for parents in [&world.bodies, &empty] {
            let mut clone = world.broad_phase.clone();
            let mut events = Vec::new();
            clone.update(&params, &world.colliders, parents, &handles, &[], &mut events);
            assert!(events.is_empty());
        }
        for pool in &workers {
            // Include the first three slots in both lists. A correction
            // supersedes its target without changing the order of writes.
            let mut colliders = world.colliders.clone();
            for (&h, &p) in handles.iter().zip(&positions) {
                colliders[h].set_translation(p);
            }
            let counts = pool.install(|| {
                CrowdStep::stage_colliders(
                    &mut crowd.staged,
                    &ids[..3],
                    &ids,
                    &world.characters,
                    world.steps,
                    tree,
                    &colliders,
                    params.prediction_distance() * 0.5,
                )
            });
            assert_eq!(counts, ColliderCounts { moved: n, escapes, valid: true });
            assert_eq!(crowd.staged.active()[0].rows.len(), 3);
            // The first three batch targets were superseded. No hole or
            // duplicate may leak into the compact run or its escape list.
            assert_eq!(crowd.staged.active()[1].rows.len(), COLLIDER_BLOCK.min(n) - 3);
            let actual_escapes = crowd.staged.active().iter().flat_map(|b| &b.escapes);
            let outside = |i: usize| (i + 1) * escapes / n != i * escapes / n;
            assert!(actual_escapes.copied().eq(handles.iter().enumerate()
                .filter_map(|(i, &h)| outside(i).then_some(h))));
            if escapes == 0 {
                // The required prefix counts actual publications, even
                // across holes from edits that superseded their targets.
                let mut copy = colliders.clone();
                let mut edits = Vec::new();
                CrowdStep::publish_staged(
                    &crowd.staged, &mut copy, &mut edits, 5, Some(n), counts,
                );
                assert_eq!(edits, handles[..5]);
                assert_eq!(copy[handles[n - 1]].position(), world.colliders[handles[n - 1]].position());
            }
            assert!(crowd.staged.updates().map(|u| u.handle).eq(handles.iter().copied()));
            crowd.modified.clear();
            let moved = CrowdStep::publish_staged(
                &crowd.staged, &mut colliders, &mut crowd.modified, 0, Some(n), counts,
            );
            assert_eq!(moved, n);
            let want = if escapes == 0 {
                &[][..]
            } else {
                &expected[..]
            };
            assert_eq!(&crowd.modified, want);
            for &h in &handles {
                assert_eq!(colliders[h].position(), world.colliders[h].position());
            }
            // A stable sparse batch may omit contained leaves. At the
            // threshold with escapes keep only enough to stay bulk.
            // Unknown topology must retain its conservative path.
            let split_cases = (n >= LARGE_CROWD_BODIES)
                .then_some([(4095, Some(n)), (4096, Some(n)), (4097, Some(n))]);
            for (size, stable) in [
                (prefix - 1, Some(n)),
                (prefix, Some(n)),
                (prefix + 7, Some(n)),
                (prefix + 7, None),
                (prefix - 1, None),
            ].into_iter().chain(split_cases.into_iter().flatten()) {
                for (&h, &p) in handles.iter().zip(&positions).take(size) {
                    colliders[h].set_translation(p);
                }
                let mut updates = ColliderStaging::default();
                let sparse = CrowdStep::stage_colliders(
                    &mut updates, &ids[..size], &[], &world.characters,
                    world.steps, tree, &colliders, params.prediction_distance() * 0.5,
                );
                let escaping: Vec<_> = handles[..size].iter().enumerate()
                    .filter_map(|(i, &h)| outside(i).then_some(h))
                    .collect();
                crowd.modified.clear();
                let moved = CrowdStep::publish_staged(
                    &updates, &mut colliders, &mut crowd.modified, 0, stable,
                    sparse,
                );
                assert_eq!(moved, size);
                if stable.is_none() {
                    assert_eq!(crowd.modified, &handles[..size]);
                } else if escaping.is_empty() || size < prefix {
                    assert_eq!(crowd.modified, escaping);
                } else {
                    assert_eq!(crowd.modified.len(), prefix.max(escaping.len()));
                    assert!(escaping.iter().all(|h| crowd.modified.contains(h)));
                }
                for &h in &handles[..size] {
                    assert_eq!(colliders[h].position(), world.colliders[h].position());
                }
            }
            if n > LARGE_CROWD_BODIES && escapes == 1 {
                // Invalid bounds force the unfiltered publication path. The
                // flag must also be reset on the next (shorter) valid batch.
                let invalid = pool.install(|| CrowdStep::stage_colliders(
                    &mut crowd.staged, &[], &ids, &world.characters, world.steps,
                    tree, &world.colliders, f32::INFINITY,
                ));
                // All world poses are current. Force a write in the final
                // partial block instead of relying on the escape count.
                assert_eq!(invalid, ColliderCounts::EMPTY);
                let mut stale = world.colliders.clone();
                stale[*handles.last().unwrap()].set_translation(Vector::ZERO);
                let invalid = pool.install(|| CrowdStep::stage_colliders(
                    &mut crowd.staged, &[], &ids, &world.characters, world.steps,
                    tree, &stale, f32::INFINITY,
                ));
                assert_eq!(invalid, ColliderCounts { moved: 1, escapes: 0, valid: false });
                let valid = pool.install(|| CrowdStep::stage_colliders(
                    &mut crowd.staged, &[], &ids, &world.characters, world.steps,
                    tree, &stale, params.prediction_distance() * 0.5,
                ));
                assert!(valid.valid);
            }
            // Shrink the same staging buffer and overwrite a previously
            // occupied slot with an unchanged collider.
            let empty = CrowdStep::stage_colliders(
                &mut crowd.staged, &ids[..1], &[], &world.characters,
                world.steps, tree, &colliders, params.prediction_distance() * 0.5,
            );
            assert_eq!(empty, ColliderCounts::EMPTY);
            let mut none = Vec::new();
            assert_eq!(CrowdStep::publish_staged(
                &crowd.staged, &mut colliders, &mut none, 1, Some(n), empty,
            ), 0);
            assert!(none.is_empty());
            assert_eq!(crowd.staged.active().len(), 1);
            assert_eq!(crowd.staged.updates().count(), 0);
            assert!(crowd.staged.active()[0].escapes.is_empty());
        }
    }
}

#[test]
fn crowd_queries_match_full_steps_and_resume_dynamics() {
    compare_crowd_with_full_steps(false, false);
}

#[test]
fn dense_targets_match_full_steps_with_holes_edits_and_repeated_batches() {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap()
        .install(|| compare_crowd_with_full_steps(true, false));
}

#[test]
fn dense_targets_track_changes_in_range_and_request_order() {
    const DT: f32 = 1.0 / 60.0;
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap()
        .install(|| {
            let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
            world.filter_body_writes = true;
            world
                .add_body(&BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, 600.)))
                .unwrap();
            let requests: Vec<_> = (0..CROWD_STEP_MIN + 3)
                .map(|i| {
                    let pos = Vec3::new(1. + (i % 128) as f32 * 3., 4., 1. + (i / 128) as f32 * 3.);
                    let mut desc = CharacterControllerDesc::human(pos);
                    desc.mode = ControllerMode::Fast;
                    let id = world.create_character(&desc).unwrap();
                    let velocity = if i % 2 == 0 { Vec3::X } else { Vec3::ZERO };
                    CharacterMoveRequest::new(id, velocity)
                })
                .collect();
            world.step(DT);
            let mut buffer = Vec::with_capacity(requests.len());
            for (offset, extra, reorder) in [
                (0, 0, false),
                (0, 0, false),
                (1, 0, false),
                (0, 1, false),
                (0, 1, true),
                (0, 1, false),
                (0, 1, false),
            ] {
                let mut batch = requests[offset..offset + CROWD_STEP_MIN + extra].to_vec();
                if reorder {
                    batch.rotate_left(1);
                }
                // Leave the previous results in place. The next batch may
                // shrink, grow, start at another ID or leave the dense path.
                let storage = buffer.as_ptr();
                buffer = world.resolve_batch(&batch, DT, buffer).unwrap();
                assert!(world.crowd.pending);
                assert_eq!(storage, buffer.as_ptr());
                let expected: Vec<_> = batch.iter().zip(&world.batch_computed)
                    .filter(|(_, row)| row.as_ref().is_some_and(|r| r.target.is_some()))
                    .map(|(req, _)| req.character).collect();
                assert_eq!(world.crowd.targets, expected);
                assert_eq!(buffer.len(), batch.len());
                for (out, req) in buffer.iter().zip(&batch) {
                    assert_eq!(out.character, req.character);
                    assert_eq!(out.position, world.character_position(req.character).unwrap());
                }
                assert_eq!(
                    world.crowd.dense_range,
                    (!reorder).then_some((batch[0].character, batch.len()))
                );
                for (request, row) in batch.iter().zip(&world.batch_computed) {
                    let ch = world.character(request.character).unwrap();
                    let row = row.as_ref().unwrap();
                    assert_eq!(
                        row.target.is_none(),
                        unchanged_translation(&world.bodies, ch.body, row.position),
                    );
                }
                world.step(DT);
            }
            // The final repeated batch reused initialized output with a
            // single request in the last work block. Check the latter was
            // scheduled, then exercise a dense prefix with a reordered tail.
            assert_eq!(
                world.crowd.motion_times.len(),
                (CROWD_STEP_MIN + 1).div_ceil(CrowdStep::MOTION_BLOCK),
            );
            let mut arrival = requests[..CROWD_STEP_MIN + 2].to_vec();
            arrival[CROWD_STEP_MIN] = requests[CROWD_STEP_MIN + 2];
            arrival[CROWD_STEP_MIN].desired_velocity = Vec3::X;
            for _ in 0..2 {
                buffer = world.resolve_batch(&arrival, DT, buffer).unwrap();
                assert_eq!(world.crowd.dense_range, Some((arrival[0].character, CROWD_STEP_MIN)));
                assert_eq!(buffer.len(), arrival.len());
                for (out, req) in buffer.iter().zip(&arrival) {
                    assert_eq!(out.character, req.character);
                    assert_eq!(out.position, world.character_position(req.character).unwrap());
                }
                assert!(world.crowd.targets.contains(&arrival[CROWD_STEP_MIN].character));
                world.step(DT);
            }
            arrival[CROWD_STEP_MIN + 1] = arrival[CROWD_STEP_MIN];
            assert!(world.resolve_batch(&arrival, DT, buffer).is_err());
        });
}

#[test]
fn prepared_crowd_handles_removal_and_dynamic_body_before_publication() {
    const DT: f32 = 1.0 / 60.0;
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    world.guard_npc_walks(true);
    world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, 600.))
        .at(Vec3::new(0., -0.5, 0.))).unwrap();
    world.step(DT);
    let mut ids = Vec::new();
    for i in 0..CROWD_STEP_MIN {
        let at = Vec3::new((i % 128) as f32 * 4., 1., (i / 128) as f32 * 4.);
        ids.push(world.create_character(&CharacterControllerDesc::human(at)).unwrap());
    }
    assert!(world.crowd.prepared.is_some());
    let ray = |world: &RapierPhysicsWorld, x| {
        world.cast_ray(Vec3::new(x, 4., 0.), -Vec3::Y, 8.)
    };
    world.step(f32::NAN);
    assert_eq!(world.stats().steps, 1);
    assert_eq!(ray(&world, 4.).character, None);
    world.remove_character(ids[0]).unwrap();
    let ball = world.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.25))
        .at(Vec3::new(0., 1., 0.))).unwrap();
    world.step(DT);
    assert_eq!(world.stats().steps, 2);
    assert!(!world.crowd.was_query_only);
    assert!(world.crowd.prepared.is_none());
    assert_eq!(ray(&world, 0.).body, Some(ball));
    assert_eq!(ray(&world, 4.).character, Some(ids[1]));
}

#[test]
fn prepared_player_tail_allows_further_spawns_and_teleports() {
    const DT: f32 = 1.0 / 60.0;
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    world.guard_npc_walks(true);
    world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, 600.))
        .at(Vec3::new(0., -0.5, 0.))).unwrap();
    world.step(DT);
    let mut requests = Vec::new();
    for i in 0..CROWD_STEP_MIN + 3 {
        let at = Vec3::new((i % 128) as f32 * 4., 1., (i / 128) as f32 * 4.);
        let mut desc = CharacterControllerDesc::human(at);
        desc.mode = ControllerMode::Fast;
        let id = world.create_character(&desc).unwrap();
        requests.push(CharacterMoveRequest::new(id, Vec3::ZERO));
    }
    let player = world.create_character(&CharacterControllerDesc::human(
        Vec3::new(-8., 1., 0.),
    )).unwrap();
    let tail = requests.len() + 1;
    assert_eq!(world.crowd.registered_tail, tail);
    assert_eq!(world.batch_computed.len(), tail);
    let extra = world.create_character(&CharacterControllerDesc::human(
        Vec3::new(-16., 1., 0.),
    )).unwrap();
    assert_eq!(world.crowd.registered_tail, tail);
    world.set_character_position(player, Vec3::new(-12., 1., 0.)).unwrap();
    let hit = |w: &RapierPhysicsWorld, x| {
        w.cast_ray(Vec3::new(x, 4., 0.), -Vec3::Y, 8.).character
    };
    assert_eq!(hit(&world, -12.), None);
    assert_eq!(hit(&world, -16.), None);
    world.move_characters_batch(&requests, DT).unwrap();
    world.step(DT);
    assert!(world.crowd.was_query_only);
    assert_eq!(hit(&world, -8.), None);
    assert_eq!(hit(&world, -12.), Some(player));
    assert_eq!(hit(&world, -16.), Some(extra));
    // With no new batch, even prepared characters which never moved
    // must rejoin the ordinary solver in position control.
    world.step(DT);
    assert!(!world.crowd.was_query_only);
    for ch in world.characters.iter().flatten() {
        let body = &world.bodies[ch.body];
        assert_eq!(body.body_type(), RigidBodyType::KinematicPositionBased);
        assert_eq!(body.translation(), ch.position);
        assert_eq!(body.linvel(), Vector::ZERO);
    }
}

#[test]
fn first_crowd_bounds_cover_motion_without_enlarging_ray_hits() {
    const DT: f32 = 1.0 / 60.0;
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    world.guard_npc_walks(true);
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, 600.))
                .at(Vec3::new(0., -0.5, 0.)),
        )
        .unwrap();
    world.step(DT);
    let mut requests = Vec::new();
    for i in 0..CROWD_STEP_MIN {
        let at = Vec3::new((i % 128) as f32 * 4., 5., (i / 128) as f32 * 4.);
        let mut desc = CharacterControllerDesc::human(at);
        desc.mode = ControllerMode::Fast;
        let id = world.create_character(&desc).unwrap();
        // One outlier escapes the initial leaf. All other poses move 2 cm.
        let dx = if i + 1 == CROWD_STEP_MIN { 0.30 } else { 0.02 };
        let velocity = Vec3::new(dx / DT, 0.6, 0.);
        requests.push(CharacterMoveRequest::new(id, velocity));
    }
    world.move_characters_batch(&requests, DT).unwrap();
    world.step(DT);
    assert!(world.crowd.was_query_only);
    assert!(!world.broad_phase.adaptive_change_detection_margin);
    #[cfg(feature = "parallel")]
    if rayon::current_num_threads() > 1 {
        assert!(world.crowd.modified.len() < requests.len() / 2);
    }
    for i in [0, CROWD_STEP_MIN - 2, CROWD_STEP_MIN - 1] {
        let id = requests[i].character;
        let ch = world.character(id).unwrap();
        assert_eq!(world.colliders[ch.collider].translation(), ch.position);
        if i + 1 == CROWD_STEP_MIN {
            assert!(world.crowd.modified.contains(&ch.collider));
            // The replacement leaf has room for another 5 cm, beyond
            // Rapier's default 4 cm. The actual ray below still misses
            // only 1 cm outside the unmodified capsule.
            let pipeline = world.query_pipeline(QueryFilter::default());
            let leaf = pipeline.bvh.leaf_node(ch.collider.into_raw_parts().0).unwrap();
            let next = ch.position + Vector::X * 0.05;
            assert!(leaf.contains_aabb(&ch.shape.aabb(&Pose::from_translation(next))));
        }
        let pos = world.character_position(id).unwrap();
        let dx = pos.x - (i % 128) as f32 * 4.;
        assert!((dx - requests[i].desired_velocity.x * DT).abs() < 0.0001);
        let hit = |dx| world.cast_ray(pos + Vec3::new(dx, 2., 0.), -Vec3::Y, 4.).character;
        assert_eq!(hit(ch.desc.radius - 0.01), Some(id));
        assert_eq!(hit(-ch.desc.radius - 0.01), None);
    }
}

#[test]
fn spawn_velocity_validates_the_whole_layout_before_writing() {
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    world
        .add_body(&BodyDesc::static_body(ColliderShape::cuboid(50., 0.5, 50.)))
        .unwrap();
    // Two full masks and a partial last word. Leave the second word idle.
    for i in 0..129 {
        let start = Vec3::new(i as f32, 1., 0.);
        let id = world.create_character(&CharacterControllerDesc::human(start)).unwrap();
        if i == 0 || i == 128 {
            world.characters[id.0 as usize].as_mut().unwrap().position.y += 0.125;
        }
    }
    let mut masks = Vec::new();
    let mut publish = |world: &mut RapierPhysicsWorld| {
        CrowdStep::publish_spawn(&mut masks, &world.characters, &mut world.bodies, 60.)
    };
    world.characters.swap(127, 128);
    assert!(!publish(&mut world));
    let first = world.characters[0].as_ref().unwrap().body;
    assert_eq!(world.bodies[first].translation().y, 1.);
    assert_eq!(world.bodies[first].linvel(), Vector::ZERO);
    world.characters.swap(127, 128);
    assert!(publish(&mut world));
    assert_eq!(masks, [1, 0, 1]);
    assert_eq!(world.bodies[first].translation().y, 1.125);
    assert_eq!(world.bodies[first].linvel().y, 7.5);
}

#[cfg(feature = "parallel")]
#[test]
fn travel_velocity_maps_reused_tail_handles_to_character_masks() {
    let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
    world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(50., 0.5, 50.))).unwrap();
    let desc = CharacterControllerDesc::human(Vec3::Y);
    for _ in 0..544 {
        world.create_character(&desc).unwrap();
    }
    for i in 512..544 {
        world.remove_character(CharacterId(i)).unwrap();
    }
    let player = world.create_character(&desc).unwrap();
    let incoming = world.create_character(&desc).unwrap();
    let mut masks = Vec::new();
    for i in [3, 511, player.0 as usize, incoming.0 as usize] {
        world.characters[i].as_mut().unwrap().position.y += 0.125;
    }
    assert!(CrowdStep::publish_spawn(&mut masks, &world.characters, &mut world.bodies, 60.));
    assert_eq!(masks.iter().map(|m| m.count_ones()).sum::<u32>(), 4);
    for i in [3, 511, player.0 as usize, incoming.0 as usize] {
        let handle = world.characters[i].as_ref().unwrap().body;
        assert_ne!(masks[i / 64] & (1 << (i % 64)), 0);
        assert_eq!(world.bodies[handle].linvel().y, 7.5);
    }
}

#[test]
fn first_crowd_registration_preserves_velocity_queries_and_full_rejoin() {
    compare_crowd_with_full_steps(true, true);
}

#[cfg(feature = "parallel")]
#[test]
fn large_player_batches_match_full_steps_with_colliders_first() {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap()
        .install(|| compare_crowd_size(true, false, LARGE_CROWD_BODIES));
}

fn compare_crowd_with_full_steps(dense: bool, spawning: bool) {
    compare_crowd_size(dense, spawning, CROWD_STEP_MIN);
}

fn compare_crowd_size(dense: bool, spawning: bool, count: usize) {
    const DT: f32 = 1.0 / 60.0;
    let make = |prepare: bool| {
        let mut world = RapierPhysicsWorld::with_gravity(Vec3::ZERO);
        let depth = (count.div_ceil(128) as f32 * 4. + 16.).max(600.);
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(600., 0.5, depth))
                    .at(Vec3::new(0., -0.5, 0.)),
            )
            .unwrap();
        if spawning {
            world.guard_npc_walks(true);
            world.step(DT);
            world.crowd.spawning = prepare;
        }
        let mut requests = Vec::new();
        for i in 0..count {
            let at = Vec3::new((i % 128) as f32 * 4., 1., (i / 128) as f32 * 4.);
            let mut desc = CharacterControllerDesc::human(at);
            desc.mode = ControllerMode::Fast;
            let id = world.create_character(&desc).unwrap();
            requests.push(CharacterMoveRequest::new(id, Vec3::ZERO));
        }
        let outside = world
            .create_character(&CharacterControllerDesc::human(Vec3::new(-16., 1., 0.)))
            .unwrap();
        if !spawning {
            world.step(DT);
        } else {
            assert_eq!(world.crowd.prepared.is_some(), prepare);
            assert_eq!(world.stats().steps, 1);
            let origin = Vec3::new(0., 4., 0.);
            assert_eq!(world.cast_ray(origin, -Vec3::Y, 8.).character, None);
        }
        (world, requests, outside)
    };
    let (mut reference, mut requests, outside) = make(false);
    let (mut actual, _, _) = make(true);
    actual.filter_body_writes = true;
    let first = requests[0].character;
    let last = requests[CROWD_STEP_MIN - 1].character;
    requests[0].desired_velocity = Vec3::X * 3.;
    requests[CROWD_STEP_MIN - 1].desired_velocity = -Vec3::X;
    let mut dynamic = None;
    for tick in 0..14 {
        if !dense {
            requests.rotate_right(19);
        }
        // Exercise both the two-writer and small serial paths. Most bodies
        // move on the two ticks with a direct correction and a restore.
        if (1..=3).contains(&tick) || (spawning && tick == 0) {
            for req in &mut requests {
                if req.character != first && req.character != last {
                    req.desired_velocity = if tick == 3 { Vec3::ZERO } else { Vec3::Z };
                }
            }
        }
        if tick == 2 {
            // A restore before the batch can also be followed by a move.
            for world in [&mut reference, &mut actual] {
                let mut state = world.character_resume_state(first).unwrap();
                state.position.x = -20.;
                world.set_character_resume_state(first, &state).unwrap();
                let mut idle = world.character_state(outside).unwrap();
                idle.position.z = -20.;
                world.set_character_state(outside, &idle).unwrap();
            }
        }
        // Scheduled player moves happen before the NPC batch. Cover a
        // repeated player move, a move also in the batch, a correction,
        // and a later transition to dynamic physics.
        // The extra player moves once and then disappears from both
        // lists. Its velocity must be cleared even without a new target.
        if tick == 0 || tick == 1 {
            let id = if tick == 0 { outside } else { first };
            for world in [&mut reference, &mut actual] {
                world.move_character(id, Vec3::X, DT).unwrap();
            }
        }
        if matches!(tick, 2..=4 | 6 | 8..=10) {
            for id in [outside, outside, first] {
                let velocity = Vec3::X * 3.;
                let a = reference.move_character(id, velocity, DT).unwrap();
                let b = actual.move_character(id, velocity, DT).unwrap();
                assert_eq!(a, b);
            }
        }
        if tick == 4 {
            // This entry has already moved, but its batch request is idle.
            // The body still has two different poses until the next step.
            for world in [&mut reference, &mut actual] {
                world.move_character(requests[150].character, Vec3::X, DT).unwrap();
            }
        }
        reference.crowd.blocked = true;
        let a = reference.move_characters_batch(&requests, DT).unwrap();
        let b = actual.move_characters_batch(&requests, DT).unwrap();
        assert_eq!(a, b);
        assert_eq!(actual.crowd.pending, dynamic.is_none());
        if dense && actual.crowd.pending {
            assert_eq!(actual.crowd.decisions.len(), requests.len());
            let expected: Vec<_> = requests
                .iter()
                .zip(&actual.batch_computed)
                .filter_map(|(req, row)| {
                    let ch = actual.character(req.character)?;
                    let write = !unchanged_translation(&actual.bodies, ch.body, ch.position);
                    assert_eq!(row.as_ref().unwrap().target.is_some(), write);
                    write.then_some(req.character)
                })
                .collect();
            assert_eq!(actual.crowd.targets, expected);
        }
        for world in [&mut reference, &mut actual] {
            if dense && matches!(tick, 1 | 2) {
                // Correct a quarter of the batch. The second wave covers
                // both stationary slots and movers whose velocity must clear.
                let start = if tick == 1 { 100 } else { 100 + count / 8 };
                for req in &requests[start..start + count / 4] {
                    let p = world.character_position(req.character).unwrap();
                    world.translate_character(req.character, p + Vec3::X * 0.125).unwrap();
                }
            }
            match tick {
                1 => {
                    // A correction after the batch writes the body immediately.
                    // Multiple edits must keep the last pose through publication.
                    world.translate_character(first, Vec3::new(0., 1., -6.)).unwrap();
                    // Correct a moving capsule and an initially idle one.
                    world
                        .translate_character(first, Vec3::new(0., 1., -8.))
                        .unwrap();
                    world
                        .translate_character(requests[70].character, Vec3::new(0., 1., -12.))
                        .unwrap();
                }
                2 => {
                    // Neither an invalid dt nor another correction may lose the
                    // edit. Until commit, queries still see the previous pose.
                    world.step(f32::NAN);
                    let old = Vec3::new(-16., 4., 0.);
                    assert_eq!(world.cast_ray(old, -Vec3::Y, 8.).character, Some(outside));
                    world
                        .translate_character(outside, Vec3::new(-16., 1., -24.))
                        .unwrap();
                }
                3 => {
                    world
                        .set_character_position(last, Vec3::new(-8., 1., 0.))
                        .unwrap();
                }
                4 => {
                    // Repeated direct edits end where the capsule already was.
                    let old = world.character_position(outside).unwrap();
                    world.translate_character(outside, old + Vec3::X).unwrap();
                    world.translate_character(outside, old).unwrap();
                }
                5 => {
                    // Caller submits another move before committing the first.
                    world
                        .move_characters_batch(&[CharacterMoveRequest::new(first, -Vec3::X)], DT)
                        .unwrap();
                }
                7 => {
                    world.remove_character(last).unwrap();
                    let new = world
                        .create_character(&CharacterControllerDesc::human(Vec3::new(2., 1., -4.)))
                        .unwrap();
                    assert_ne!(new, last);
                }
                9 => {
                    // A single move after the batch keeps full interpolation.
                    world.move_character(outside, -Vec3::X, DT).unwrap();
                }
                10 => {
                    // The new box overlaps the approaching kinematic capsule.
                    let pos = world.character_position(first).unwrap() + Vec3::X * 0.4;
                    dynamic = Some(
                        world
                            .add_body(
                                &BodyDesc::dynamic(ColliderShape::cuboid(0.25, 0.25, 0.25)).at(pos),
                            )
                            .unwrap(),
                    );
                }
                _ => {}
            }
            world.step(DT);
        }
        assert_eq!(
            actual.crowd.was_query_only,
            matches!(tick, 0..=4 | 6 | 8)
        );
        if spawning && tick == 0 {
            let pipeline = actual.query_pipeline(QueryFilter::default());
            for ch in actual.characters.iter().flatten() {
                let co = &actual.colliders[ch.collider];
                assert_eq!(co.translation(), ch.position);
                let leaf = pipeline.bvh.leaf_node(ch.collider.into_raw_parts().0).unwrap();
                assert!(leaf.contains_aabb(&co.compute_aabb()));
            }
        }
        assert_eq!(actual.stats().steps, reference.stats().steps);
        if actual.crowd.was_query_only {
            assert!(actual.crowd.events.is_empty());
            for (_, co) in actual.colliders.iter() {
                assert_eq!(co.active_collision_types(), rapier3d::prelude::ActiveCollisionTypes::default());
                assert!(!co.is_sensor());
            }
            let modified = &actual.crowd.modified;
            let unique: std::collections::HashSet<_> = modified.iter().collect();
            assert_eq!(modified.len(), unique.len());
            let handle = actual.character(outside).unwrap().collider;
            assert_eq!(unique.contains(&handle), matches!(tick, 0 | 2..=4 | 6 | 8));
            for (i, ch) in actual.characters.iter().enumerate() {
                let Some(ch) = ch else { continue };
                let body = &actual.bodies[ch.body];
                let expected = &reference.bodies[ch.body];
                // Only query steps may retain velocity control. Full
                // character queries use the same poses and point velocities.
                assert!(body.is_kinematic());
                assert_eq!(body.position(), expected.position());
                assert_eq!(body.next_position(), expected.next_position());
                assert_eq!(body.linvel(), expected.linvel(), "velocity at tick {tick}");
                assert_eq!(body.angvel(), expected.angvel());
                let tracked = actual.crowd.velocity_masks[i / 64] & (1 << (i % 64)) != 0;
                assert_eq!(tracked, expected.linvel() != Vector::ZERO);
            }
            if tick == 1 || tick == 2 {
                // Tiny translations may leave the BVH leaf unchanged.
                // All poses still need to reach the collider set.
                let tree = actual.query_pipeline(QueryFilter::default()).bvh;
                for req in &requests {
                    let ch = actual.character(req.character).unwrap();
                    let expected = reference.character(req.character).unwrap();
                    let leaf = tree.leaf_node(ch.collider.into_raw_parts().0).unwrap();
                    assert!(leaf.contains_aabb(&actual.colliders[ch.collider].compute_aabb()));
                    assert_eq!(
                        actual.bodies[ch.body].position(),
                        reference.bodies[expected.body].position()
                    );
                    assert_eq!(
                        actual.colliders[ch.collider].position(),
                        reference.colliders[expected.collider].position()
                    );
                }
            }
        }
        if actual.crowd.was_query_only {
            if tick == 0 {
                let body = actual.character(first).unwrap().body;
                assert_eq!(actual.bodies[body].body_type(), RigidBodyType::KinematicVelocityBased);
            }
        } else {
            // A second batch, topology change, individual move or new
            // dynamic body must return every slot to position control.
            for ch in actual.characters.iter().flatten() {
                let body = &actual.bodies[ch.body];
                let expected = &reference.bodies[ch.body];
                assert_eq!(body.body_type(), RigidBodyType::KinematicPositionBased);
                assert_eq!(body.body_type(), expected.body_type());
                assert_eq!(body.position(), expected.position());
                assert_eq!(body.linvel(), expected.linvel());
            }
        }
        if tick == 2 {
            let old = Vec3::new(-16., 4., 0.);
            assert_eq!(actual.cast_ray(old, -Vec3::Y, 8.).character, None);
        }
        for id in [first, last, outside, requests[70].character] {
            let state = reference.character_resume_state(id);
            assert_eq!(actual.character_resume_state(id), state);
            let Some(state) = state else { continue };
            let origin = state.position + Vec3::Y * 3.;
            let hit = actual.cast_ray(origin, -Vec3::Y, 8.);
            assert_eq!(hit, reference.cast_ray(origin, -Vec3::Y, 8.));
            assert_eq!(hit.character, Some(id));
            let excluded = actual.cast_ray_excluding(origin, -Vec3::Y, 8., None, Some(id));
            assert_eq!(excluded, actual.cast_ray_world(origin, -Vec3::Y, 8.));
            let ch = actual.character(id).unwrap();
            let rb = &actual.bodies[ch.body];
            assert_eq!(from_vec(rb.translation()), state.position);
            assert_eq!(actual.colliders[ch.collider].position(), rb.position());
        }
        if let Some(id) = dynamic {
            assert_eq!(actual.body_transform(id), reference.body_transform(id));
            assert_eq!(actual.body_velocity(id), reference.body_velocity(id));
        }
    }
    assert!(
        actual
            .body_velocity(dynamic.unwrap())
            .unwrap()
            .linear
            .length()
            > 0.
    );
}
