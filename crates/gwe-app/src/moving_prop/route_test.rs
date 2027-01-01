use super::*;
use gwe_headless::sim::{SimConfig, WorldSim};

#[test]
#[ignore = "requires Cordon level, all.spawn and GW config in GWE_TEST_ROOT"]
fn cordon_npc_passage() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let level = "l01_escape";
    let mut scene = crate::level::load_cancelable(
        &root,
        Some(level),
        crate::level::LoadOptions {
            statics: true,
            prop_doors: true,
            ..Default::default()
        },
        &crate::startup::Cancel::default(),
    )
    .unwrap();
    let mut props = Props::prepare(&mut scene, "interactive").unwrap();
    drop(scene);
    let mut world = WorldSim::new(&SimConfig {
        root,
        level: level.into(),
        agents: 4,
        hz: 60,
        nav_budget_us: 0,
        plan_budget_us: 0,
        ..Default::default()
    })
    .unwrap();
    let index = props
        .bodies
        .iter()
        .position(|p| p.spawn == 961)
        .expect("esc_stalker_base_door_1");
    let door = &props.bodies[index];
    assert!(door.door && door.npc_openable);
    let mid = door.center + Vec3::Y * (0.95 - door.half.y);
    let start = mid - Vec3::Z * 1.6;
    let end = mid + Vec3::Z * 1.6;
    assert!(world.remove_agent(0));
    assert!(world.respawn_agent(0, Some(V::from_array(start.to_array()))));
    world.add_camp_place(end.to_array()).unwrap();
    world.assign_civilian(0, None).unwrap();
    let mut requested = None;
    let mut clear = None;
    for tick in 0..360 {
        props.open_for_npcs(&world);
        props
            .before_timed_tick(&mut world.physics, None, None, tick * 1000 / 60)
            .unwrap();
        props.sync_passages(&mut world);
        let door = &props.bodies[index];
        if door.opened {
            requested.get_or_insert(tick);
        }
        if door.passage_clear(&world.physics) {
            clear.get_or_insert(tick);
        }
        world.tick();
        props.after_tick(&mut world);
        let p = world.agent_position(0).unwrap();
        if tick % 60 == 0 {
            eprintln!(
                "cordon: tick={tick} angle_step={} pos={p:?} failure={:?}",
                props.bodies[index].tick,
                world.agent_order_failure(0)
            );
        }
        if p.z > mid.z {
            assert!(clear.is_some(), "agent crossed a closed door");
        }
        if p.z > mid.z + 0.8 {
            assert!(requested.unwrap() < clear.unwrap());
            eprintln!("cordon: request={requested:?} clear={clear:?} crossed={tick} pos={p:?}");
            return;
        }
    }
    panic!("route incomplete, request={requested:?}, clear={clear:?}");
}

#[test]
#[ignore = "requires Cordon level, all.spawn and GW config in GWE_TEST_ROOT"]
fn cordon_trader_door() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let level = "l01_escape";
    let mut scene = crate::level::load_cancelable(
        &root,
        Some(level),
        crate::level::LoadOptions {
            statics: true,
            prop_doors: true,
            ..Default::default()
        },
        &crate::startup::Cancel::default(),
    )
    .unwrap();
    let mut props = Props::prepare(&mut scene, "interactive").unwrap();
    drop(scene);
    let mut world = WorldSim::new(&SimConfig {
        root,
        level: level.into(),
        agents: 1,
        ..Default::default()
    })
    .unwrap();
    let index = props.bodies.iter().position(|p| p.spawn == 944).unwrap();
    let door = &mut props.bodies[index];
    assert!(door.door && door.interactive && door.npc_openable);
    assert!(door.door_box.is_some(), "trader door OGF has no leaf collider");
    door.before_tick(&mut world.physics).unwrap();
    world.physics.step(1. / 60.);

    // A solid prop in the outer 50 mm must still stop this door.
    let block = world
        .physics
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.01, 0.01, 0.01)).at(V::from_array(
                (door.center + Vec3::Y * (door.half.y - 0.05)).to_array(),
            )),
        )
        .unwrap();
    world.physics.step(1. / 60.);
    let aim = WeaponAim {
        origin: (door.center + Vec3::X * 0.7).to_array(),
        direction: Vec3::NEG_X.to_array(),
    };
    assert!(props.interact(&world.physics, aim), "player could not use trader door");
    let door = &mut props.bodies[index];
    assert!(door.opened);
    door.before_tick(&mut world.physics).unwrap();
    assert_eq!(door.tick, 0);
    world.physics.remove_body(block).unwrap();
    world.physics.step(1. / 60.);

    for _ in 0..60 {
        assert!(!door.passage_clear(&world.physics));
        door.before_tick(&mut world.physics).unwrap();
        world.physics.step(1. / 60.);
    }
    assert!(
        door.passage_clear(&world.physics),
        "trader door stalled at {}",
        door.tick
    );
    door.toggle_door();
    for _ in 0..60 {
        assert!(!door.passage_clear(&world.physics));
        door.before_tick(&mut world.physics).unwrap();
        world.physics.step(1. / 60.);
    }
    assert_eq!(door.tick, 0, "trader door stalled while closing");
}
