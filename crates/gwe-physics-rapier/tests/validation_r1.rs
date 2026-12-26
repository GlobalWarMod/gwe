//! R1 regression tests (plan 55 / 55A.1): invalid rotations, gravity, joint local frames
//! and self-joints are rejected before any world mutation; valid scaled quaternions keep
//! working and normalize like their unit counterparts.

use gwe_physics::{
    BodyDesc, BodyId, ColliderShape, PhysicsError, PhysicsWorld, Quat, RaycastResult, Transform,
    Vec3, Velocity,
};
use gwe_physics_rapier::{JointDesc, JointKind, RapierPhysicsWorld};

const DT: f32 = 1.0 / 60.0;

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

/// Test world with ground, a static wall at +X, a falling dynamic sphere, a kinematic box
/// and two link bodies for joints. Stepped once so the query index is built.
struct Scene {
    world: RapierPhysicsWorld,
    wall: BodyId,
    dynamic: BodyId,
    kinematic: BodyId,
    link_a: BodyId,
    link_b: BodyId,
}

fn scene() -> Scene {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(&BodyDesc::static_body(flat_ground()).with_material(0.9, 0.0))
        .expect("ground");
    let wall = world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.25, 1.0, 1.0))
                .at(Vec3::new(3.0, 1.0, 0.0)),
        )
        .expect("wall");
    let dynamic = world
        .add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.25))
                .at(Vec3::new(0.0, 2.0, 0.0))
                .with_material(0.8, 0.0),
        )
        .expect("dynamic sphere");
    let kinematic = world
        .add_body(
            &BodyDesc::kinematic(ColliderShape::cuboid(0.2, 0.2, 0.2))
                .at(Vec3::new(0.0, 1.0, 2.0)),
        )
        .expect("kinematic box");
    let link_a = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.15)).at(Vec3::new(0.0, 4.0, 0.0)))
        .expect("link a");
    let link_b = world
        .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.15)).at(Vec3::new(0.0, 3.7, 0.0)))
        .expect("link b");
    world.step(DT);
    Scene {
        world,
        wall,
        dynamic,
        kinematic,
        link_a,
        link_b,
    }
}

/// Everything a rejected call must leave untouched: counts, poses, velocities and query
/// results of a control ray set.
#[derive(Debug, PartialEq)]
struct Snapshot {
    bodies: usize,
    stats_colliders: u32,
    stats_characters: u32,
    stats_steps: u64,
    joints: usize,
    wall_t: Transform,
    dynamic_t: Transform,
    dynamic_v: Velocity,
    kinematic_t: Transform,
    link_a_t: Transform,
    link_b_t: Transform,
    wall_ray: RaycastResult,
    ground_ray: RaycastResult,
}

fn snapshot(s: &Scene) -> Snapshot {
    let w = &s.world;
    Snapshot {
        bodies: w.body_count(),
        stats_colliders: w.stats().colliders,
        stats_characters: w.stats().characters,
        stats_steps: w.stats().steps,
        joints: w.joint_count(),
        wall_t: w.body_transform(s.wall).expect("wall"),
        dynamic_t: w.body_transform(s.dynamic).expect("dynamic"),
        dynamic_v: w.body_velocity(s.dynamic).expect("dynamic velocity"),
        kinematic_t: w.body_transform(s.kinematic).expect("kinematic"),
        link_a_t: w.body_transform(s.link_a).expect("link a"),
        link_b_t: w.body_transform(s.link_b).expect("link b"),
        wall_ray: w.cast_ray(Vec3::new(0.0, 1.5, 0.6), Vec3::X, 10.0),
        ground_ray: w.cast_ray(Vec3::new(0.0, 1.5, 0.6), Vec3::new(0.0, -1.0, 0.0), 5.0),
    }
}

/// Finitely-encoded quaternions that cannot be normalized to a rotation.
fn bad_quats() -> Vec<(&'static str, Quat)> {
    vec![
        ("zero", Quat::new(0.0, 0.0, 0.0, 0.0)),
        ("tiny underflow", Quat::new(1.0e-30, 0.0, 0.0, 0.0)),
        ("tiny subnormal", Quat::new(1.0e-25, 0.0, 0.0, 0.0)),
        ("overflow x", Quat::new(1.0e30, 0.0, 0.0, 0.0)),
        ("overflow w", Quat::new(0.0, 0.0, 0.0, 3.0e38)),
        ("nan", Quat::new(0.0, f32::NAN, 0.0, 1.0)),
        ("inf", Quat::new(f32::INFINITY, 0.0, 0.0, 0.0)),
    ]
}

fn quat_close(a: Quat, b: Quat, eps: f32) -> bool {
    (a.x - b.x).abs() <= eps
        && (a.y - b.y).abs() <= eps
        && (a.z - b.z).abs() <= eps
        && (a.w - b.w).abs() <= eps
}

#[test]
fn degenerate_quaternions_are_rejected_without_mutating_world() {
    let mut s = scene();
    let before = snapshot(&s);
    assert!(before.wall_ray.hit, "control ray must hit the wall");
    assert!(before.ground_ray.hit, "control ray must hit the ground");

    for (label, bad) in bad_quats() {
        // Body creation.
        assert!(
            matches!(
                s.world.add_body(
                    &BodyDesc::dynamic(ColliderShape::sphere(0.3))
                        .at(Vec3::new(1.0, 1.0, -2.0))
                        .with_rotation(bad)
                ),
                Err(PhysicsError::InvalidArgument(_))
            ),
            "add_body must reject {label}"
        );
        // Teleport (dynamic body): position and velocity must stay unchanged.
        assert!(
            matches!(
                s.world
                    .set_body_transform(s.dynamic, Transform::new(Vec3::new(1.0, 4.0, 0.0), bad)),
                Err(PhysicsError::InvalidArgument(_))
            ),
            "set_body_transform must reject {label}"
        );
        // Kinematic next target.
        assert!(
            matches!(
                s.world.set_body_next_kinematic_transform(
                    s.kinematic,
                    Transform::new(Vec3::new(2.0, 1.0, 2.0), bad)
                ),
                Err(PhysicsError::InvalidArgument(_))
            ),
            "kinematic next transform must reject {label}"
        );
        // set_body_next_kinematic_transform on a non-kinematic body (immediate branch).
        assert!(
            matches!(
                s.world.set_body_next_kinematic_transform(
                    s.dynamic,
                    Transform::new(Vec3::new(1.0, 4.0, 0.0), bad)
                ),
                Err(PhysicsError::InvalidArgument(_))
            ),
            "dynamic next transform must reject {label}"
        );
        assert_eq!(snapshot(&s), before, "world mutated by rejected {label}");
    }

    // Non-finite positions keep being rejected too.
    assert!(matches!(
        s.world
            .add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.3)).at(Vec3::new(f32::NAN, 0.0, 0.0))),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        s.world.set_body_transform(
            s.dynamic,
            Transform::new(Vec3::new(f32::INFINITY, 0.0, 0.0), Quat::IDENTITY)
        ),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert!(matches!(
        s.world.set_body_next_kinematic_transform(
            s.kinematic,
            Transform::new(Vec3::new(0.0, f32::NAN, 0.0), Quat::IDENTITY)
        ),
        Err(PhysicsError::InvalidArgument(_))
    ));
    assert_eq!(snapshot(&s), before, "world mutated by rejected position");
}

#[test]
fn valid_scaled_quaternions_normalize_like_unit_quaternions() {
    let yaw = Quat::from_rotation_y(0.7);
    let cases = [
        ("identity length 2", Quat::IDENTITY, Quat::new(0.0, 0.0, 0.0, 2.0)),
        (
            "yaw length 2",
            yaw,
            Quat::new(yaw.x * 2.0, yaw.y * 2.0, yaw.z * 2.0, yaw.w * 2.0),
        ),
        (
            "yaw length 0.5",
            yaw,
            Quat::new(yaw.x * 0.5, yaw.y * 0.5, yaw.z * 0.5, yaw.w * 0.5),
        ),
        (
            "yaw length 1024",
            yaw,
            Quat::new(yaw.x * 1024.0, yaw.y * 1024.0, yaw.z * 1024.0, yaw.w * 1024.0),
        ),
    ];

    for (label, expected_q, input_q) in cases {
        let mut scaled = RapierPhysicsWorld::new();
        let mut unit = RapierPhysicsWorld::new();

        // Creation.
        let sb = scaled
            .add_body(
                &BodyDesc::dynamic(ColliderShape::sphere(0.25))
                    .at(Vec3::new(1.0, 2.0, 3.0))
                    .with_rotation(input_q),
            )
            .unwrap_or_else(|e| panic!("{label}: scaled quaternion must be accepted: {e}"));
        let ub = unit
            .add_body(
                &BodyDesc::dynamic(ColliderShape::sphere(0.25))
                    .at(Vec3::new(1.0, 2.0, 3.0))
                    .with_rotation(expected_q),
            )
            .expect("unit quaternion");
        let st = scaled.body_transform(sb).unwrap();
        let ut = unit.body_transform(ub).unwrap();
        assert_eq!(st.position, ut.position, "{label}");
        assert!(
            quat_close(st.rotation, ut.rotation, 1.0e-5),
            "{label}: created rotation {:?} != {:?}",
            st.rotation,
            ut.rotation
        );

        // Teleport.
        let teleport = Vec3::new(-1.0, 0.5, 2.0);
        scaled
            .set_body_transform(sb, Transform::new(teleport, input_q))
            .expect("teleport with scaled quaternion");
        unit.set_body_transform(ub, Transform::new(teleport, expected_q))
            .expect("teleport with unit quaternion");
        let st = scaled.body_transform(sb).unwrap();
        let ut = unit.body_transform(ub).unwrap();
        assert_eq!(st.position, ut.position, "{label}");
        assert!(
            quat_close(st.rotation, ut.rotation, 1.0e-5),
            "{label}: teleported rotation {:?} != {:?}",
            st.rotation,
            ut.rotation
        );

        // Kinematic next target.
        let sk = scaled
            .add_body(
                &BodyDesc::kinematic(ColliderShape::cuboid(0.2, 0.2, 0.2))
                    .at(Vec3::new(0.0, 1.0, 0.0)),
            )
            .expect("scaled kinematic");
        let uk = unit
            .add_body(
                &BodyDesc::kinematic(ColliderShape::cuboid(0.2, 0.2, 0.2))
                    .at(Vec3::new(0.0, 1.0, 0.0)),
            )
            .expect("unit kinematic");
        let target = Vec3::new(2.0, 1.0, 0.0);
        scaled
            .set_body_next_kinematic_transform(sk, Transform::new(target, input_q))
            .expect("scaled kinematic target");
        unit.set_body_next_kinematic_transform(uk, Transform::new(target, expected_q))
            .expect("unit kinematic target");
        scaled.step(DT);
        unit.step(DT);
        let skt = scaled.body_transform(sk).unwrap();
        let ukt = unit.body_transform(uk).unwrap();
        assert!(
            (skt.position - ukt.position).length() <= 1.0e-5,
            "{label}: kinematic position {:?} != {:?}",
            skt.position,
            ukt.position
        );
        assert!(
            quat_close(skt.rotation, ukt.rotation, 1.0e-5),
            "{label}: kinematic rotation {:?} != {:?}",
            skt.rotation,
            ukt.rotation
        );
    }
}

#[test]
fn non_finite_gravity_anchors_axis_and_self_joints_are_rejected_without_mutation() {
    let mut s = scene();
    let before = snapshot(&s);
    let gravity_before = s.world.gravity();

    for gravity in [
        Vec3::new(f32::NAN, 0.0, 0.0),
        Vec3::new(0.0, f32::NEG_INFINITY, 0.0),
        Vec3::new(f32::INFINITY, 0.0, 0.0),
    ] {
        assert!(matches!(
            s.world.set_gravity(gravity),
            Err(PhysicsError::InvalidArgument(_))
        ));
        assert_eq!(s.world.gravity(), gravity_before, "gravity changed");
    }

    let nan = f32::NAN;
    let inf = f32::INFINITY;
    let a = s.link_a;
    let b = s.link_b;
    let invalid = vec![
        // Spherical: anchors.
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Spherical {
                anchor1: Vec3::new(nan, 0.0, 0.0),
                anchor2: Vec3::ZERO,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Spherical {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::new(0.0, 0.0, inf),
            },
        },
        // Fixed: anchors.
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Fixed {
                anchor1: Vec3::new(0.0, -inf, 0.0),
                anchor2: Vec3::ZERO,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Fixed {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::new(0.0, 0.0, nan),
            },
        },
        // Revolute: anchors, axis, limits.
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::X,
                anchor1: Vec3::new(0.0, 0.0, nan),
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::X,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::new(nan, 0.0, 0.0),
                limits: Some([-1.0, 1.0]),
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::new(nan, 0.0, 0.0),
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::new(0.0, inf, 0.0),
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::new(1.0e30, 0.0, 0.0),
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::new(1.0e-30, 0.0, 0.0),
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::ZERO,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::X,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: Some([nan, 1.0]),
            },
        },
        JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Revolute {
                axis: Vec3::X,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: Some([1.0, -1.0]),
            },
        },
        // Self-joints on every kind.
        JointDesc {
            body1: a,
            body2: a,
            kind: JointKind::Fixed {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
            },
        },
        JointDesc {
            body1: b,
            body2: b,
            kind: JointKind::Spherical {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
            },
        },
        JointDesc {
            body1: a,
            body2: a,
            kind: JointKind::Revolute {
                axis: Vec3::Y,
                anchor1: Vec3::ZERO,
                anchor2: Vec3::ZERO,
                limits: None,
            },
        },
    ];

    for (i, desc) in invalid.iter().enumerate() {
        assert!(
            matches!(s.world.add_joint(desc), Err(PhysicsError::InvalidArgument(_))),
            "joint case {i} must be rejected: {desc:?}"
        );
        assert_eq!(s.world.joint_count(), 0, "rejected joint {i} left a constraint");
        assert_eq!(snapshot(&s), before, "world mutated by rejected joint {i}");
    }

    // A valid joint is still accepted after the rejections and can be removed.
    let joint = s
        .world
        .add_joint(&JointDesc {
            body1: a,
            body2: b,
            kind: JointKind::Spherical {
                anchor1: Vec3::ZERO,
                anchor2: Vec3::new(0.0, 0.3, 0.0),
            },
        })
        .expect("valid spherical joint");
    assert_eq!(s.world.joint_count(), 1);
    s.world.remove_joint(joint).expect("remove joint");
    assert_eq!(s.world.joint_count(), 0);
}

#[test]
fn control_step_and_queries_are_unchanged_after_rejections() {
    let mut rejected = scene();
    let mut control = scene();

    // Attempt every category of invalid input on `rejected` only.
    for (_, bad) in bad_quats() {
        let _ = rejected.world.add_body(
            &BodyDesc::dynamic(ColliderShape::sphere(0.3))
                .at(Vec3::new(1.0, 1.0, -2.0))
                .with_rotation(bad),
        );
        let _ = rejected.world.set_body_transform(
            rejected.dynamic,
            Transform::new(Vec3::new(1.0, 4.0, 0.0), bad),
        );
        let _ = rejected.world.set_body_next_kinematic_transform(
            rejected.kinematic,
            Transform::new(Vec3::new(2.0, 1.0, 2.0), bad),
        );
        let _ = rejected.world.set_body_next_kinematic_transform(
            rejected.dynamic,
            Transform::new(Vec3::new(1.0, 4.0, 0.0), bad),
        );
    }
    let _ = rejected.world.set_gravity(Vec3::new(0.0, f32::NAN, 0.0));
    let _ = rejected.world.add_joint(&JointDesc {
        body1: rejected.link_a,
        body2: rejected.link_a,
        kind: JointKind::Fixed {
            anchor1: Vec3::ZERO,
            anchor2: Vec3::ZERO,
        },
    });
    let _ = rejected.world.add_joint(&JointDesc {
        body1: rejected.link_a,
        body2: rejected.link_b,
        kind: JointKind::Revolute {
            axis: Vec3::X,
            anchor1: Vec3::new(f32::NAN, 0.0, 0.0),
            anchor2: Vec3::ZERO,
            limits: Some([-0.5, 0.5]),
        },
    });

    assert_eq!(
        snapshot(&rejected),
        snapshot(&control),
        "rejections must leave the world identical to an untouched twin"
    );

    // The control step keeps producing identical state and query results on both worlds.
    for tick in 0..120 {
        rejected.world.step(DT);
        control.world.step(DT);
        let ray_rejected = rejected
            .world
            .cast_ray(Vec3::new(0.0, 1.5, 0.6), Vec3::X, 10.0);
        let ray_control = control.world.cast_ray(Vec3::new(0.0, 1.5, 0.6), Vec3::X, 10.0);
        assert_eq!(ray_rejected, ray_control, "ray diverged at tick {tick}");
        assert_eq!(
            ray_rejected.body,
            Some(rejected.wall),
            "control ray still hits the wall at tick {tick}: {ray_rejected:?}"
        );
        assert_eq!(
            rejected.world.body_transform(rejected.dynamic),
            control.world.body_transform(control.dynamic),
            "dynamic pose diverged at tick {tick}"
        );
        assert_eq!(
            rejected.world.body_velocity(rejected.dynamic),
            control.world.body_velocity(control.dynamic),
            "dynamic velocity diverged at tick {tick}"
        );
        assert_eq!(
            rejected.world.body_transform(rejected.kinematic),
            control.world.body_transform(control.kinematic),
            "kinematic pose diverged at tick {tick}"
        );
        assert_eq!(rejected.world.joint_count(), 0);
    }

    let dynamic_t = rejected.world.body_transform(rejected.dynamic).unwrap();
    assert!(dynamic_t.is_finite(), "dynamic body stayed finite: {dynamic_t:?}");
    assert!(
        dynamic_t.position.y < 0.5,
        "dynamic body fell and rests on the ground: {dynamic_t:?}"
    );
    let ground = rejected
        .world
        .cast_ray(Vec3::new(0.0, 1.5, 0.6), Vec3::new(0.0, -1.0, 0.0), 5.0);
    assert!(ground.hit, "ground ray still hits: {ground:?}");
    assert!(
        (ground.distance - 1.5).abs() < 1.0e-3,
        "ground distance unchanged: {ground:?}"
    );
}
