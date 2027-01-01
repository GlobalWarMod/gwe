//! MT5.1 + 93/T2. Save on a render frame with zero due ticks, then compare
//! the next player and world commits with and without a round trip.
use super::super::*;
use super::{real_level_ready, TempSaves, REAL_ROOT};
use crate::player::{PlayerConfig, PlayerInput, PlayerSystem};

fn frame(rt: &mut SimRuntime, pl: &mut PlayerSystem, dt: f32, jump: bool) -> usize {
    let input = PlayerInput {
        jump,
        ..Default::default()
    };
    let plan = rt.schedule_frame(dt, false);
    let steps =
        crate::player_frame::advance(pl, None, &input, dt, false, Some(&mut rt.sim.physics))
            .unwrap();
    assert_eq!(steps, rt.run_schedule(&plan));
    assert_eq!(
        rt.accumulator().to_bits(),
        pl.player_clock().accumulator().to_bits()
    );
    assert_eq!(rt.alpha().to_bits(), pl.alpha().to_bits());
    steps
}

#[test]
fn shared_world_preserves_a_zero_step_jump_across_slot_load() {
    const LEVEL: &str = "labx8";
    const DT: f32 = 1. / 60.;
    if !real_level_ready(LEVEL) {
        eprintln!("skip: missing {LEVEL} under {REAL_ROOT}");
        return;
    }
    let mut rt = SimRuntime::new(REAL_ROOT, LEVEL, 4).unwrap();
    let mut pl = PlayerSystem::new_shared(
        &mut rt.sim.physics,
        PlayerConfig::from_root(REAL_ROOT),
        gwe_render::ViewFocus {
            center: glam::Vec3::new(-81.4, -7.4, 85.8),
            radius: 60.3,
        },
        rt.sim.foliage.clone(),
        Default::default(),
    )
    .unwrap();
    for _ in 0..60 {
        assert_eq!(frame(&mut rt, &mut pl, DT, false), 1);
    }
    assert!(pl.controller.player.grounded);
    assert_eq!(frame(&mut rt, &mut pl, 0.005, true), 0);
    assert!(pl.pending_jump());
    let saved_remainder = rt.accumulator();
    let slot = "mt5_jump";
    let cvars = crate::cvars_app::new_registry();
    let temp = TempSaves::new("mt5-player");
    let mut store = temp.store(REAL_ROOT, Some(LEVEL));
    save_to_slot(
        &mut store,
        slot,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&rt),
            player: Some(&pl),
            items: None,
            ui_lua: None,
            cvars: &cvars,
        },
    )
    .unwrap();

    let next = |rt: &mut SimRuntime, pl: &mut PlayerSystem| {
        assert_eq!(frame(rt, pl, DT, false), 1);
        assert!(!pl.pending_jump());
        assert!(!pl.controller.player.grounded);
        (
            gameplay::encode_player(Some(pl)),
            rt.sim.save_snapshot().unwrap(),
        )
    };
    let (player, world) = next(&mut rt, &mut pl);
    let result = load_slot(
        &mut store,
        slot,
        &mut LoadTargets {
            props: None,
            sim: Some(&mut rt),
            player: Some(&mut pl),
            items: None,
            ui_lua: None,
            cull: None,
            cvars: &cvars,
        },
    )
    .unwrap();
    assert!(result.sim_restored && result.player_restored);
    assert_eq!(rt.ticks(), 60);
    assert_eq!(rt.accumulator(), saved_remainder);
    assert!(pl.pending_jump());
    let (restored_player, restored_world) = next(&mut rt, &mut pl);
    assert_eq!(rt.ticks(), 61);
    assert_eq!(player, restored_player);
    assert!(
        world == restored_world,
        "simulation snapshot at tick 61 diverged"
    );
}
