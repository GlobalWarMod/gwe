//! Real-level save/load tests (`labx8` continuation, player+items+weather
//! roundtrip and the 1000-agent `factory` benchmark).

use super::super::*;
use super::{real_level_ready, TempSaves, REAL_ROOT};
use crate::cvars_app;

/// Deterministic continuation: save at tick N -> load -> K ticks must give
/// the exact same `WorldSim` snapshot as K ticks without the save/load.
/// Also measures the real save/load times and slot size.
#[test]
fn real_level_sim_save_load_continuation_is_bit_exact() {
    const LEVEL: &str = "labx8";
    if !real_level_ready(LEVEL) {
        eprintln!("skip: {LEVEL} level files are not present under {REAL_ROOT}");
        return;
    }
    let mut rt = SimRuntime::new(REAL_ROOT, LEVEL, 4).expect("build sim");
    for _ in 0..12 {
        rt.tick_once();
    }
    let saved_tick = rt.sim.tick;
    let saved_snapshot = rt.sim.save_snapshot().expect("snapshot at save");
    let saves = TempSaves::new("real-cont");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let cvars = cvars_app::new_registry();
    let slot = format!("gwe-test-cont-{}", std::process::id());
    let report = save_to_slot(
        &mut store,
        &slot,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&rt),
            player: None,
            items: None,
            ui_lua: None,
            cvars: &cvars,
        },
    )
    .expect("save sim");
    assert_eq!(report.metadata.tick, saved_tick);
    // Reference continuation without load.
    for _ in 0..8 {
        rt.tick_once();
    }
    let expected = rt.sim.save_snapshot().expect("expected snapshot");
    // Fresh world loaded from the slot then the same 8 ticks.
    let mut rt2 = SimRuntime::new(REAL_ROOT, LEVEL, 4).expect("build sim 2");
    let mut targets = LoadTargets {
        props: None,
        sim: Some(&mut rt2),
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, &slot, &mut targets).expect("load sim");
    assert!(summary.sim_restored);
    assert_eq!(rt2.sim.tick, saved_tick);
    assert_eq!(rt2.ticks(), saved_tick);
    let loaded_snapshot = rt2.sim.save_snapshot().expect("loaded snapshot");
    assert_eq!(
        loaded_snapshot, saved_snapshot,
        "the loaded world snapshot equals the snapshot taken at save time"
    );
    for _ in 0..8 {
        rt2.tick_once();
    }
    let actual = rt2.sim.save_snapshot().expect("actual snapshot");
    // Counters section: 40 u64 words + nav_path_len_m f64 = 328 bytes of
    // simulation counters, then 11 f64 PhaseTimes wall-clock diagnostics,
    // then measured_ticks + resnapped. The wall-clock timings are not
    // simulation state; everything else must be bit-identical.
    const COUNTERS_STATE_PREFIX: usize = 40 * 8 + 8;
    const COUNTERS_STATE_TRAILER: usize = 2 * 8;
    let same = (|| {
        let Ok(pa) = gwe_world::snapshot::parse_container(&actual) else {
            return false;
        };
        let Ok(pe) = gwe_world::snapshot::parse_container(&expected) else {
            return false;
        };
        if pa.header.tick != pe.header.tick {
            return false;
        }
        for id in 1..=8u32 {
            match (pa.section(id), pe.section(id)) {
                (None, None) => {}
                (Some(a), Some(e)) => {
                    if a.len() != e.len() {
                        return false;
                    }
                    if id == 2
                        && a.len() >= COUNTERS_STATE_PREFIX + COUNTERS_STATE_TRAILER
                    {
                        let len = a.len();
                        if a[..COUNTERS_STATE_PREFIX]
                            != e[..COUNTERS_STATE_PREFIX]
                            || a[len - COUNTERS_STATE_TRAILER..]
                                != e[len - COUNTERS_STATE_TRAILER..]
                        {
                            return false;
                        }
                    } else if a != e {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    })();
    assert!(
        same,
        "continuation after load must match the no-save reference bit for bit \
         (excluding PhaseTimes wall-clock diagnostics); actual {} bytes, expected {} bytes",
        actual.len(),
        expected.len()
    );
    println!(
        "save/load measured ({} agents): slot {} bytes, encode {:.2} ms, save {:.2} ms, load {:.2} ms",
        4, report.bytes, report.encode_ms, report.save_ms, summary.load_ms
    );
    let _ = store.slot_manager().delete(&slot);
}

/// Autosave is a pure I/O side effect: writing the `autosave` slot at a tick
/// does not change the live simulation state, so a run with autosave enabled
/// produces the same continuation as a run without it.
#[test]
fn real_level_autosave_is_a_pure_side_effect() {
    const LEVEL: &str = "labx8";
    if !real_level_ready(LEVEL) {
        eprintln!("skip: {LEVEL} level files are not present under {REAL_ROOT}");
        return;
    }
    let mut rt = SimRuntime::new(REAL_ROOT, LEVEL, 4).expect("build sim");
    for _ in 0..30 {
        rt.tick_once();
    }
    let before = rt.sim.save_snapshot().expect("snapshot before autosave");
    let cvars = cvars_app::new_registry();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: Some(&rt),
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    let saves = TempSaves::new("real-autosave");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let mut timer = AutosaveTimer::new();
    // Arm at tick 0 of the timer, then fire at tick 60 (1 s interval). With a
    // simulation the timer follows the simulation tick clock; the write goes
    // to the background IO worker (one encode, no disk wait on the frame).
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs),
        AutosaveOutcome::Idle
    ));
    let job = match autosave_if_due(&mut store, &mut timer, 1.0, 60, false, &inputs) {
        AutosaveOutcome::Queued(job) => job,
        other => panic!("expected a queued autosave, got {other:?}"),
    };
    assert_eq!(job.slot, AUTOSAVE_SLOT);
    assert_eq!(job.metadata.tick, rt.sim.tick);
    let report = job.wait(&store).expect("autosave written");
    assert_eq!(report.slot, AUTOSAVE_SLOT);
    assert_eq!(report.metadata.tick, rt.sim.tick);
    let after = rt.sim.save_snapshot().expect("snapshot after autosave");
    assert_eq!(
        before, after,
        "autosave must not mutate the simulation state (bit-identical snapshot)"
    );
    // The autosave slot carries the preview metadata of this run.
    let views = list_save_views(&store).expect("views");
    let auto = views
        .iter()
        .find(|v| v.info.slot == AUTOSAVE_SLOT)
        .expect("autosave slot listed");
    assert_eq!(auto.preview.as_ref().map(|p| p.sim_agents), Some(4));
    assert_eq!(
        auto.info.metadata.as_ref().map(|m| m.tick),
        Some(rt.sim.tick)
    );
    let _ = store.slot_manager().delete(AUTOSAVE_SLOT);
}

/// Player position/velocity/look + inventory + actor + items + weather
/// roundtrip on a real level (`--play`-style state, no world sim).
#[test]
fn real_level_player_items_weather_roundtrip() {
    const LEVEL: &str = "labx8";
    if !real_level_ready(LEVEL) {
        eprintln!("skip: {LEVEL} level files are not present under {REAL_ROOT}");
        return;
    }
    let focus = gwe_render::ViewFocus {
        center: glam::Vec3::new(-81.4, -7.4, 85.8),
        radius: 60.3,
    };
    let mut items = crate::items_app::ItemsApp::load(REAL_ROOT, Some(LEVEL), &[]);
    let picked = items.selftest_pickup().expect("labx8 has a pickup item");
    let mut player = crate::player::PlayerSystem::new_standalone(
        REAL_ROOT,
        LEVEL,
        crate::player::PlayerConfig::from_root(REAL_ROOT),
        focus,
    )
    .expect("spawn player");
    // Move and look so position / yaw / pitch / velocity differ from spawn.
    player.controller.look(120.0, -40.0);
    let input = crate::player::PlayerInput {
        forward: 1.0,
        strafe: 0.25,
        run: true,
        sprint: false,
        jump: false,
        jump_held: false,
        jump_release: false,
    };
    for _ in 0..20 {
        player
            .apply(&input, 1.0 / 60.0, None)
            .expect("player step");
    }
    let saved_position = player.controller.player.position;
    let saved_yaw = player.controller.player.yaw;
    let saved_pitch = player.controller.player.pitch;
    let saved_hp = 73.5;
    {
        let inv = items.shared_inventory();
        inv.add(&picked.section, 2);
        inv.set_money(1234);
        let actor = items.shared_actor();
        actor.set_hp(saved_hp);
        actor.set_stamina(64.0);
        actor.set_ammo(17);
    }
    let cvars = cvars_app::new_registry();
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather", "weather_default_rain").unwrap();
        reg.set("r_weather_hour", "19").unwrap();
        reg.set("r_fixed_time", "42.5").unwrap();
        reg.set("r_water_mode", "high").unwrap();
    }
    let saves = TempSaves::new("real-player");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let slot = format!("gwe-test-player-{}", std::process::id());
    let report = save_to_slot(
        &mut store,
        &slot,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: None,
            player: Some(&player),
            items: Some(&items),
            ui_lua: None,
            cvars: &cvars,
        },
    )
    .expect("save player world");
    assert!(report.bytes > 0);
    // Diverge every piece of live state.
    player.controller.look(-300.0, 80.0);
    for _ in 0..20 {
        player
            .apply(&crate::player::PlayerInput::default(), 1.0 / 60.0, None)
            .expect("step away");
    }
    {
        let inv = items.shared_inventory();
        inv.add("bread", 5);
        inv.set_money(1);
        let actor = items.shared_actor();
        actor.set_hp(10.0);
        actor.set_ammo(1);
    }
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather", "").unwrap();
        reg.set("r_weather_hour", "6").unwrap();
        reg.set("r_fixed_time", "-1").unwrap();
        reg.set("r_water_mode", "xray").unwrap();
    }
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: Some(&mut player),
        items: Some(&mut items),
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, &slot, &mut targets).expect("load player world");
    assert!(summary.player_restored && summary.items_restored);
    assert_eq!(player.controller.player.position, saved_position);
    assert_eq!(player.controller.player.yaw, saved_yaw);
    assert_eq!(player.controller.player.pitch, saved_pitch);
    assert_eq!(items.shared_inventory().money(), 1234);
    assert_eq!(
        items.shared_inventory().count("bread"),
        0,
        "bread added after the save is gone"
    );
    assert_eq!(items.shared_inventory().count(&picked.section), 3);
    let snap = items.shared_actor().snapshot();
    assert_eq!(snap.hp, saved_hp);
    assert_eq!(snap.stamina, 64.0);
    assert_eq!(snap.ammo, 17);
    assert_eq!(items.taken(), 1);
    assert_eq!(items.hidden_visuals(), &{
        let mut set = std::collections::BTreeSet::new();
        for id in picked.visual_ids.iter() {
            set.insert(*id);
        }
        set
    });
    {
        let reg = cvars_app::lock(&cvars);
        assert_eq!(reg.get("r_weather"), Some("weather_default_rain"));
        assert_eq!(reg.get_i32("r_weather_hour"), Some(19));
        assert_eq!(reg.get_f32("r_fixed_time"), Some(42.5));
        assert_eq!(reg.get_enum("r_water_mode"), Some("high"));
    }
    println!(
        "save/load measured (player+items): slot {} bytes, encode {:.2} ms, save {:.2} ms, load {:.2} ms",
        report.bytes, report.encode_ms, report.save_ms, summary.load_ms
    );
    let _ = store.slot_manager().delete(&slot);
}

/// Exercise F9 and menu reads against the same live simulation. The startup
/// high water mark is deliberately outside each slot sample.
#[test]
#[ignore = "factory 1000 NPC F9 memory and timing, run alone with --nocapture"]
fn real_level_factory_quick_read_overlap() {
    use crate::world_barrier::{close_world, mount_world_at, world_epoch};
    use std::time::{Duration, Instant};

    const LEVEL: &str = "factory";
    assert!(real_level_ready(LEVEL), "{LEVEL} is required under {REAL_ROOT}");
    let mut rt = SimRuntime::new_with_combat(REAL_ROOT, LEVEL, 1000, true).expect("sim");
    for _ in 0..30 {
        rt.tick_once();
    }
    let saves = TempSaves::new("factory-quick");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let cvars = cvars_app::new_registry();
    let world = mount_world_at(rt.world_epoch());
    store.bind_world(world);
    let at = rt.sim.tick;
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: Some(&rt), player: None, items: None, ui_lua: None, cvars: &cvars,
    };
    save_to_slot(&mut store, QUICK_SLOT, &inputs).expect("save");
    for trial in 0..6 {
        let round = trial / 2 + 1;
        let menu = trial % 2 == 1;
        let source = if menu { "menu" } else { "F9" };
        rt.tick_once();
        let epoch = rt.world_epoch();
        let started = Instant::now();
        let mut read = if menu {
            QuickRead::start_menu(&mut store, QUICK_SLOT, gwe_save::SlotSource::Own)
        } else {
            QuickRead::start(&mut store)
        }.unwrap();
        let launch_ms = started.elapsed().as_secs_f64() * 1000.;
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut rt), player: None, items: None, ui_lua: None, cull: None, cvars: &cvars,
        };
        let (summary, owner_ms) = loop {
            let poll = Instant::now();
            if let std::task::Poll::Ready(result) = read.poll(&mut store, &mut targets) {
                break (result.expect(source), poll.elapsed().as_secs_f64() * 1000.);
            }
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(1));
        };
        let total_ms = started.elapsed().as_secs_f64() * 1000.;
        assert!(summary.sim_restored);
        assert_eq!(rt.sim.tick, at);
        assert_eq!(rt.world_epoch(), epoch + 1);
        assert_eq!(world_epoch(world), Some(epoch + 1));
        println!("{source} factory round={round} bytes={} wall_ms={total_ms:.3} owner_ms={owner_ms:.3} launch_ms={launch_ms:.3}", summary.bytes);
    }
    close_world(world);
}

/// 1000-agent factory budget measurement (run with `--ignored --nocapture`).
#[test]
#[ignore = "1000-agent factory save/load timing (run with --ignored --nocapture)"]
fn real_level_factory_1000_agents_timing() {
    const LEVEL: &str = "factory";
    assert!(real_level_ready(LEVEL), "{LEVEL} is required under {REAL_ROOT}");
    let mut rt = SimRuntime::new_with_combat(REAL_ROOT, LEVEL, 1000, true).expect("sim");
    for _ in 0..30 {
        rt.tick_once();
    }
    let saves = TempSaves::new("real-1000");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let cvars = cvars_app::new_registry();
    let slot = format!("gwe-test-1000-{}", std::process::id());
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: Some(&rt),
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    // save_ms covers disk publication only. Measure the user-facing cost
    // independently and compare identical snapshots with a warm identity.
    let measure = |store: &mut SaveStore, phase: &str| {
        let start = std::time::Instant::now();
        let report = save_to_slot(store, &slot, &inputs).expect("save 1000");
        let wall = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "factory 1000 {phase}: build={:.2} encode={:.2} write={:.2} wall={wall:.2} ms",
            report.build_ms, report.encode_ms, report.save_ms
        );
        report
    };
    let report = measure(&mut store, "cold");
    let warm = measure(&mut store, "warm");
    assert_eq!(report.bytes, warm.bytes);
    store.invalidate_identity();
    let start = std::time::Instant::now();
    store.identity().expect("recompute identity");
    println!("factory 1000 identity={:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
    let mut rt2 = SimRuntime::new_with_combat(REAL_ROOT, LEVEL, 1000, true).expect("sim2");
    let mut targets = LoadTargets {
        props: None,
        sim: Some(&mut rt2),
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, &slot, &mut targets).expect("load 1000");
    println!(
        "1000 agents factory: slot {} bytes, load {:.2} ms",
        report.bytes, summary.load_ms
    );
    assert!(report.encode_ms <= 20.0, "encode budget: {} ms", report.encode_ms);
    assert!(summary.load_ms <= 50.0, "load budget: {} ms", summary.load_ms);
    let _ = store.slot_manager().delete(&slot);
}

/// Plan 93/S2: the `Player` section carries the post-edge grace timer, and a
/// `restore_state` refusal is an honest load error — the load reports it,
/// applies nothing else and never reports `player_restored`.
#[test]
fn player_edge_grace_roundtrips_and_refused_restore_applies_nothing() {
    use gwe_physics::PhysicsWorld as _;
    const LEVEL: &str = "labx8";
    if !real_level_ready(LEVEL) {
        eprintln!("skip: {LEVEL} level files are not present under {REAL_ROOT}");
        return;
    }
    let focus = gwe_render::ViewFocus {
        center: glam::Vec3::new(-81.4, -7.4, 85.8),
        radius: 60.3,
    };
    let mut items = crate::items_app::ItemsApp::load(REAL_ROOT, Some(LEVEL), &[]);
    let mut player = crate::player::PlayerSystem::new_standalone(
        REAL_ROOT,
        LEVEL,
        crate::player::PlayerConfig::from_root(REAL_ROOT),
        focus,
    )
    .expect("spawn player");
    let input = crate::player::PlayerInput {
        forward: 1.0,
        strafe: 0.0,
        run: false,
        sprint: false,
        jump: false,
        jump_held: false,
        jump_release: false,
    };
    for _ in 0..10 {
        player
            .apply(&input, 1.0 / 60.0, None)
            .expect("player step");
    }
    // Both jump timers live outside the physics character state.
    player.controller.set_jump_buffer(0.09);
    player.controller.set_edge_grace(0.07);
    let saved_position = player.controller.player.position;
    let saved_yaw = player.controller.player.yaw;
    let saved_hp = 61.5;
    {
        let inv = items.shared_inventory();
        inv.add("bread", 2);
        inv.set_money(777);
        items.shared_actor().set_hp(saved_hp);
    }
    let cvars = cvars_app::new_registry();
    let saves = TempSaves::new("real-93c");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let slot = format!("gwe-test-93c-{}", std::process::id());
    save_to_slot(
        &mut store,
        &slot,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: None,
            player: Some(&player),
            items: Some(&items),
            ui_lua: None,
            cvars: &cvars,
        },
    )
    .expect("save player");
    // Diverge every piece of live state.
    player.controller.look(-123.0, 40.0);
    player.controller.set_jump_buffer(0.0);
    player.controller.set_edge_grace(0.0);
    for _ in 0..10 {
        player
            .apply(&crate::player::PlayerInput::default(), 1.0 / 60.0, None)
            .expect("step away");
    }
    {
        let inv = items.shared_inventory();
        inv.add("bread", 5);
        inv.set_money(1);
        items.shared_actor().set_hp(9.0);
    }
    {
        let mut targets = LoadTargets {
            props: None,
            sim: None,
            player: Some(&mut player),
            items: Some(&mut items),
            ui_lua: None,
            cull: None,
            cvars: &cvars,
        };
        let summary = load_slot(&mut store, &slot, &mut targets).expect("load player");
        assert!(summary.player_restored && summary.items_restored);
    }
    assert_eq!(player.controller.player.position, saved_position);
    assert_eq!(player.controller.player.yaw, saved_yaw);
    assert_eq!(player.controller.jump_buffer().to_bits(), 0.09f32.to_bits());
    assert_eq!(player.controller.edge_grace().to_bits(), 0.07f32.to_bits());
    assert_eq!(items.shared_inventory().money(), 777);
    assert_eq!(items.shared_actor().snapshot().hp, saved_hp);

    // Forced refusal: the player's physics character no longer exists, so
    // `restore_state` fails. Nothing of the load may be applied.
    {
        let character = player.character;
        let world = player
            .physics_world_mut(None)
            .expect("standalone physics world");
        world
            .remove_character(character)
            .expect("remove player character");
    }
    player.controller.set_jump_buffer(0.02);
    player.controller.set_edge_grace(0.03);
    let before_position = player.controller.player.position;
    let before_yaw = player.controller.player.yaw;
    let before_money = items.shared_inventory().money();
    let before_hp = items.shared_actor().snapshot().hp;
    let err = {
        let mut targets = LoadTargets {
            props: None,
            sim: None,
            player: Some(&mut player),
            items: Some(&mut items),
            ui_lua: None,
            cull: None,
            cvars: &cvars,
        };
        load_slot(&mut store, &slot, &mut targets).expect_err("refused player restore")
    };
    assert!(err.contains("Player restore"), "error: {err}");
    // The refused load applied nothing: the player, its timers and the items
    // are exactly as they were before the call.
    assert_eq!(player.controller.player.position, before_position);
    assert_eq!(player.controller.player.yaw, before_yaw);
    assert_eq!(player.controller.jump_buffer().to_bits(), 0.02f32.to_bits());
    assert_eq!(player.controller.edge_grace().to_bits(), 0.03f32.to_bits());
    assert_eq!(
        items.shared_inventory().money(),
        before_money,
        "items must not be applied after a refused Player restore"
    );
    assert_eq!(items.shared_actor().snapshot().hp, before_hp);
    let _ = store.slot_manager().delete(&slot);
}
