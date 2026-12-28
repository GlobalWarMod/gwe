//! Plan 100A: periodic dedicated checkpoints, checked signal handler installation,
//! orderly shutdown requests and the terminal `finish` state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::*;

#[test]
fn save_interval_setting_parses_and_is_validated() {
    let root = temp_root("save-interval");
    write_config(&root, "[server]\nport = 27015\nsave_interval_s = 15\n");
    let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
    assert_eq!(loaded.settings.save_interval_s, 15);
    write_config(&root, "[server]\nsave_interval_s = 0\n");
    let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
    assert_eq!(loaded.settings.save_interval_s, 0);
    for (text, needle) in [
        ("[server]\nsave_interval_s = 3601\n", "save_interval_s"),
        ("[server]\nsave_interval_s = -1\n", "save_interval_s"),
        ("[server]\nsave_interval_s = soon\n", "save_interval_s"),
    ] {
        write_config(&root, text);
        let err = load_settings(root.to_str().unwrap(), &CliOverrides::default())
            .expect_err(&format!("must reject: {text}"));
        assert!(
            err.to_lowercase().contains(needle),
            "{text:?}: '{err}' must mention '{needle}'"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dedicated_periodic_checkpoint_writes_the_slot_with_a_frequency_cap() {
    if !real_assets() {
        return;
    }
    let profile = TempProfile::new("checkpoint");
    let slot = format!("gwe-test-ckpt-{}", std::process::id());
    let manager = profile.slot_manager();
    std::fs::write(
        profile.root().join("appdata").join("mp_server.ltx"),
        "[server]\nsave_interval_s = 1\n",
    )
    .unwrap();
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 2;
    options.sim.no_nav = true;
    options.sim.combat = false;
    options.demo_item = false;
    options.save = Some(slot.clone());
    let mut server = DedicatedServer::start(&options).expect("start");
    let initial = server.checkpoint_stats();
    assert!(initial.enabled, "periodic checkpoint must be active with --save");
    assert_eq!(initial.interval_s, 1);
    assert_eq!(initial.written, 0);
    let starting_tick = server.sim().tick;
    // Not due immediately after start.
    server.tick_once();
    assert_eq!(server.checkpoint_stats().written, 0);

    // Wait for the first due checkpoint.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut checkpoint_tick = None;
    while Instant::now() < deadline {
        server.tick_once();
        let stats = server.checkpoint_stats();
        if stats.written == 1 {
            checkpoint_tick = stats.last_tick;
            break;
        }
        // keep ticking until the interval elapses
        std::thread::sleep(Duration::from_millis(20));
    }
    let checkpoint_tick = checkpoint_tick.expect("periodic checkpoint must be written");
    let stats = server.checkpoint_stats();
    assert_eq!(stats.written, 1);
    assert_eq!(stats.failures, 0);
    assert!(stats.max_duration_ms > 0.0);
    assert!(stats.enabled);
    assert_eq!(server.state(), ServerState::Running);

    // The slot on disk already holds the periodic snapshot while the server runs.
    let file = manager.load(&slot).expect("periodic checkpoint slot loads");
    let meta = decode_meta(file.section_bytes("Meta").expect("Meta section")).expect("meta");
    assert_eq!(meta.sim_tick, checkpoint_tick);
    // The owner progresses while the worker verifies the published generation.
    assert_eq!(starting_tick + meta.server_ticks, checkpoint_tick);
    assert!(meta.server_ticks < server.ticks());
    assert!(
        file.section_bytes("World").is_some()
            && file.section_bytes("Players").is_some()
            && file.section_bytes("Items").is_some()
            && file.section_bytes("Intents").is_some(),
        "periodic checkpoint carries all world/players/items/intents sections"
    );

    // Frequency cap: ticks immediately after completion must not write another checkpoint.
    let attempts_before = server.checkpoint_stats().attempts;
    for _ in 0..5 {
        server.tick_once();
    }
    assert_eq!(
        server.checkpoint_stats().written,
        1,
        "second checkpoint before save_interval_s elapsed"
    );
    assert_eq!(server.checkpoint_stats().attempts, attempts_before);

    // Finish writes the final save and does not add a periodic checkpoint afterwards.
    let summary = server.finish();
    assert_eq!(summary.checkpoints_written, 1);
    assert_eq!(server.checkpoint_stats().written, 1);
    assert_eq!(server.state(), ServerState::Finished);
    let final_save = summary.save.clone().expect("final save written");
    assert!(final_save.tick >= checkpoint_tick);
    assert_eq!(manager.load(&slot).expect("final slot loads").metadata.tick, final_save.tick);
    assert_eq!(manager.previous_generation(&slot).unwrap().metadata.tick, checkpoint_tick);
    // After damage in place, a new process must select the verified previous
    // generation before opening for clients, preserving the damaged evidence.
    let mut damaged = manager.load_bytes(&slot).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    let path = manager.path_for(&slot).unwrap();
    std::fs::write(&path, &damaged).unwrap();
    let mut restored = DedicatedServer::start(&DedicatedOptions {
        save: None, load: Some(slot.clone()), ..options.clone()
    }).expect("previous generation");
    let info = restored.loaded_save().unwrap();
    assert_eq!(restored.sim().tick, checkpoint_tick);
    assert!(info.recovered_from.as_deref().unwrap().contains("checksum"));
    assert!(info.path.ends_with(".gwesave.previous"));
    assert_eq!(std::fs::read(path).unwrap(), damaged);
    restored.finish();
}

#[test]
fn finish_is_terminal_and_blocked_ticks_do_not_mutate_world_or_cached_summary() {
    if !real_assets() {
        return;
    }
    let profile = TempProfile::new("finish-terminal");
    let slot = format!("gwe-test-finish-{}", std::process::id());
    let manager = profile.slot_manager();
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 4;
    options.sim.no_nav = true;
    options.demo_item = false;
    options.save = Some(slot.clone());
    options.frames = 10;
    let mut server = DedicatedServer::start(&options).expect("start");
    assert_eq!(server.state(), ServerState::Running);
    server.tick_once();
    server.tick_once();
    assert_eq!(server.ticks(), 2);
    let sim_tick = server.sim().tick;
    let positions: Vec<[f32; 3]> = (0..server.sim().agent_count())
        .filter_map(|agent| {
            server
                .sim()
                .agent_position(agent)
                .map(|p| [p.x, p.y, p.z])
        })
        .collect();
    let first = server.finish();
    assert_eq!(server.state(), ServerState::Finished);
    assert_eq!(first.ticks, 2);
    assert_eq!(first.sim_tick, sim_tick);
    let saved = first.save.clone().expect("finish writes the slot");
    assert_eq!(saved.tick, sim_tick);
    let saved_bytes = std::fs::read(manager.path_for(&slot).unwrap()).unwrap();

    // Repeated finish returns the cached summary and leaves the slot file untouched.
    assert_eq!(server.finish(), first);
    assert_eq!(
        std::fs::read(manager.path_for(&slot).unwrap()).unwrap(),
        saved_bytes,
        "repeated finish must not rewrite the save"
    );

    // After finish ticks are rejected before any mutation and the attempts are counted.
    server.tick_once();
    server.tick_once();
    server.tick_once();
    assert_eq!(server.sim().tick, sim_tick);
    assert_eq!(server.ticks(), 2);
    assert_eq!(server.blocked_ticks(), 3);
    let after_positions: Vec<[f32; 3]> = (0..server.sim().agent_count())
        .filter_map(|agent| {
            server
                .sim()
                .agent_position(agent)
                .map(|p| [p.x, p.y, p.z])
        })
        .collect();
    assert_eq!(after_positions, positions, "world must not mutate after finish");

    // A repeated run_paced on a finished object returns the cached result without a loop.
    let paced = server.run_paced(&AtomicBool::new(false));
    assert_eq!(paced, first);
    assert_eq!(server.sim().tick, sim_tick);
    assert_eq!(server.ticks(), 2);
    assert_eq!(server.blocked_ticks(), 3);
    assert_eq!(server.finish(), first, "summary stays cached after blocked steps");
    assert_eq!(std::fs::read(manager.path_for(&slot).unwrap()).unwrap(), saved_bytes);
}

#[test]
fn orderly_shutdown_request_stops_the_paced_loop_and_saves() {
    if !real_assets() {
        return;
    }
    let profile = TempProfile::new("shutdown-request");
    let slot = format!("gwe-test-shut-{}", std::process::id());
    let manager = profile.slot_manager();
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 2;
    options.sim.no_nav = true;
    options.demo_item = false;
    options.save = Some(slot.clone());
    options.frames = 0;
    let mut server = DedicatedServer::start(&options).expect("start");
    let request = server.shutdown_request();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        request.request();
    });
    let summary = server.run_paced(&AtomicBool::new(false));
    worker.join().unwrap();
    assert_eq!(server.state(), ServerState::Finished);
    assert!(summary.ticks >= 1, "loop ran before the request: {}", summary.ticks);
    let saved = summary.save.clone().expect("managed shutdown writes the slot");
    assert_eq!(saved.slot, slot);
    assert_eq!(saved.tick, summary.sim_tick);
    assert_eq!(manager.load(&slot).expect("saved slot loads").metadata.tick, summary.sim_tick);

    // Direct owner command: Stopping refuses further ticks, finish writes the summary.
    let mut server2 = DedicatedServer::start(&DedicatedOptions {
        save: None,
        frames: 5,
        ..options.clone()
    })
    .expect("start2");
    server2.tick_once();
    let tick_before = server2.sim().tick;
    server2.request_shutdown();
    assert_eq!(server2.state(), ServerState::Stopping);
    server2.tick_once();
    assert_eq!(server2.sim().tick, tick_before, "Stopping must block world mutation");
    assert_eq!(server2.blocked_ticks(), 1);
    let summary2 = server2.run_paced(&AtomicBool::new(false));
    assert_eq!(server2.state(), ServerState::Finished);
    assert_eq!(summary2.ticks, 1);
    assert_eq!(summary2.blocked_ticks, 1);
    let _ = manager.delete(&slot);
}

#[test]
fn signal_handler_installation_is_checked_and_stop_flag_drives_managed_shutdown() {
    install_signal_handler().expect("platform signal handler must install");
    assert!(signal_handler_installed());

    if !real_assets() {
        return;
    }
    let profile = TempProfile::new("signal-stop");
    let slot = format!("gwe-test-signal-{}", std::process::id());
    let manager = profile.slot_manager();
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 2;
    options.sim.no_nav = true;
    options.demo_item = false;
    options.save = Some(slot.clone());
    options.frames = 0;
    let mut server = DedicatedServer::start(&options).expect("start");
    let stop = AtomicBool::new(false);
    let summary = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(40));
            stop.store(true, Ordering::SeqCst);
        });
        server.run_paced(&stop)
    });
    assert_eq!(server.state(), ServerState::Finished);
    assert!(summary.ticks >= 1, "paced loop ran before the stop flag");
    let saved = summary.save.clone().expect("stop flag path writes the save");
    assert_eq!(saved.slot, slot);
    assert_eq!(server.blocked_ticks(), 0);
    let _ = manager.delete(&slot);
}

#[test]
fn checkpoint_scheduler_caps_frequency_from_completion_and_backs_off_failures() {
    use super::super::checkpoint::CheckpointScheduler;

    let t0 = Instant::now();
    let mut scheduler = CheckpointScheduler::new(60, true, t0);
    assert!(!scheduler.due(t0));
    assert!(!scheduler.due(t0 + Duration::from_secs(59)));
    assert!(scheduler.due(t0 + Duration::from_secs(60)));
    // A slow write (120 s) schedules the next attempt a full interval after completion,
    // never as a queued catch-up burst.
    let completed = t0 + Duration::from_secs(180);
    scheduler.record_success(completed, 100, 120_000.0);
    assert!(!scheduler.due(completed + Duration::from_secs(59)));
    assert!(scheduler.due(completed + Duration::from_secs(60)));
    let stats = scheduler.stats();
    assert_eq!(stats.written, 1);
    assert_eq!(stats.last_tick, Some(100));
    assert_eq!(stats.max_duration_ms, 120_000.0);
    // A failed attempt uses the same full-interval backoff.
    let failed_at = completed + Duration::from_secs(60);
    scheduler.record_failure(failed_at, 5.0, "disk full".to_owned());
    assert!(!scheduler.due(failed_at + Duration::from_secs(59)));
    assert!(scheduler.due(failed_at + Duration::from_secs(60)));
    let stats = scheduler.stats();
    assert_eq!(stats.failures, 1);
    assert_eq!(stats.last_error.as_deref(), Some("disk full"));
    // Disabled modes (interval 0 or no --save slot) never become due.
    let disabled = CheckpointScheduler::new(0, true, t0);
    assert!(!disabled.due(t0 + Duration::from_secs(1000)));
    assert!(!disabled.stats().enabled);
    let no_slot = CheckpointScheduler::new(60, false, t0);
    assert!(!no_slot.due(t0 + Duration::from_secs(1000)));
    assert!(!no_slot.stats().enabled);
}
