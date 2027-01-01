//! Container, metadata, slot-name, weather and player codec tests.

use super::super::gameplay::{decode_player, PlayerData};
use super::super::meta::{decode_weather, encode_weather};
use super::super::*;
use super::{fake_level_root, temp_root};
use crate::cvars_app;
use crate::player::{PlayerConfig, PlayerController};

#[test]
fn runoff_slot_load_and_resave_before_rendering() {
    let root = fake_level_root("puddle_runoff");
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let cvars = cvars_app::new_registry();
    cvars_app::lock(&cvars).set("r_puddle_dynamic", "1").unwrap();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    save_to_slot(&mut store, "old", &inputs).unwrap();
    store.runoff_restore = Some(Some(gwe_render::rain_cover::RunoffSnapshot {
        size: [2, 1],
        grid: [0.0, 0.0, 2.0, 0.325],
        geometry: 17,
        elapsed: 0.125,
        depth: vec![0.0, 0.04],
    }));
    save_to_slot(&mut store, "wet", &inputs).unwrap();
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    for _ in 0..2 {
        load_slot(&mut store, "old", &mut targets).unwrap();
        assert!(matches!(store.runoff_restore, Some(None)));
        load_slot(&mut store, "wet", &mut targets).unwrap();
        let snapshot = store.runoff_restore.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(snapshot.depth, [0.0, 0.04]);
        assert_eq!(snapshot.elapsed, 0.125);
    }

    let mut invalid = store.slot_manager().load("wet").unwrap();
    invalid.section_mut(runoff::SECTION).unwrap().bytes.pop();
    store.slot_manager().save("broken", &invalid).unwrap();
    assert!(load_slot(&mut store, "broken", &mut targets).unwrap_err().contains(runoff::SECTION));
    assert!(matches!(store.runoff_restore, Some(Some(_))));

    cvars_app::lock(&cvars).set("r_puddle_save", "0").unwrap();
    let (file, _) = build_save_file(&mut store, "disabled", &inputs).unwrap();
    assert!(file.section(runoff::SECTION).is_none());
    load_slot(&mut store, "wet", &mut targets).unwrap();
    assert!(matches!(store.runoff_restore, Some(None)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn leaf_litter_local_slot_restores_deposition_and_old_slot_clears_it() {
    use crate::climate::{LEAF_LITTER_SAVE, LEAF_LITTER_STATE};
    use crate::weather_app::WeatherRuntime;

    let root = fake_level_root("leaf_litter");
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let cvars = cvars_app::new_registry();
    let state = "v2:3fd80000000000003fe0000000000000bfd0000000000000";
    cvars_app::lock(&cvars).set("g_seasons", "1").unwrap();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    save_to_slot(&mut store, "old", &inputs).unwrap();
    cvars_app::lock(&cvars).set(LEAF_LITTER_STATE, state).unwrap();
    save_to_slot(&mut store, "leaves", &inputs).unwrap();
    let mut runtime = WeatherRuntime::new(&crate::Config::default());
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let snapshot = || {
        cvars_app::lock(&cvars)
            .get(LEAF_LITTER_STATE)
            .unwrap()
            .to_owned()
    };

    for _ in 0..2 {
        load_slot(&mut store, "leaves", &mut targets).unwrap();
        assert_eq!(snapshot(), state);
        runtime.sync_state(&cvars);
        cvars_app::lock(&cvars).set(LEAF_LITTER_STATE, "").unwrap();
        runtime.sync_state(&cvars);
        assert_eq!(snapshot(), state);

        load_slot(&mut store, "old", &mut targets).unwrap();
        assert_eq!(snapshot(), "");
        runtime.sync_state(&cvars);
        assert_eq!(snapshot(), "");
    }

    cvars_app::lock(&cvars).set(LEAF_LITTER_SAVE, "0").unwrap();
    load_slot(&mut store, "leaves", &mut targets).unwrap();
    runtime.sync_state(&cvars);
    cvars_app::lock(&cvars).set(LEAF_LITTER_SAVE, "1").unwrap();
    runtime.sync_state(&cvars);
    assert_eq!(snapshot(), "");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn weather_roundtrip_and_unknown_cvar_rejected() {
    let cvars = cvars_app::new_registry();
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather", "weather_default_rain").unwrap();
        reg.set("r_weather_hour", "21").unwrap();
        reg.set("r_water_mode", "high").unwrap();
    }
    let bytes = encode_weather(&cvars).expect("encode weather");
    // Mutate the live cvars and restore from the payload.
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather", "").unwrap();
        reg.set("r_weather_hour", "12").unwrap();
        reg.set("r_water_mode", "xray").unwrap();
    }
    let pairs = decode_weather(&bytes).expect("decode");
    {
        let mut reg = cvars_app::lock(&cvars);
        for (name, value) in &pairs {
            reg.set(name, value).unwrap();
        }
    }
    let reg = cvars_app::lock(&cvars);
    assert_eq!(reg.get("r_weather"), Some("weather_default_rain"));
    assert_eq!(reg.get_i32("r_weather_hour"), Some(21));
    assert_eq!(reg.get_enum("r_water_mode"), Some("high"));
    // A crafted payload with an unknown cvar name is rejected.
    let mut w = Writer::new();
    w.u32(1);
    w.str("r_resolution");
    w.str("1920x1080");
    let err = decode_weather(&w.into_vec()).expect_err("unknown cvar");
    assert!(err.contains("unknown cvar"), "{err}");
    // Truncated payload is an error, never a panic.
    assert!(decode_weather(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn player_payload_roundtrips_and_rejects_non_finite() {
    let mut cfg = PlayerConfig::default();
    cfg.walk_speed = 4.1;
    cfg.gravity = -19.62;
    cfg.max_pitch = 1.4;
    let feet = glam::Vec3::new(1.5, 2.25, -3.75);
    let mut controller = PlayerController::new(feet, cfg.clone());
    controller.player.velocity = glam::Vec3::new(0.5, -1.25, 0.75);
    controller.player.horizontal_velocity = glam::Vec3::new(2.0, 0.0, -1.0);
    controller.player.spawn = glam::Vec3::new(0.0, 2.0, 0.0);
    controller.player.yaw = 0.75;
    controller.player.pitch = -0.25;
    controller.player.grounded = true;
    controller.prev_position = glam::Vec3::new(1.4, 2.2, -3.6);
    controller.set_jump_buffer(0.125);
    // Encode a minimal struct through the same field list the live
    // encoder uses (the encode function needs a PlayerSystem, so compare
    // the payload format through a synthetic `PlayerData` roundtrip).
    let data = PlayerData {
        cfg: controller.cfg.clone(),
        position: feet.to_array(),
        velocity: [0.5, -1.25, 0.75],
        horizontal_velocity: [2.0, 0.0, -1.0],
        spawn: [0.0, 2.0, 0.0],
        prev_position: [1.4, 2.2, -3.6],
        yaw: 0.75,
        pitch: -0.25,
        grounded: true,
        jump_buffer: 0.125,
        edge_grace: 0.05,
        pending_jump: true,
        alpha: 0.5,
        clock_acc: 0.01,
        clock_alpha: 0.6,
    };
    let mut w = Writer::new();
    w.bool(true);
    for value in [
        data.cfg.walk_speed,
        data.cfg.run_speed,
        data.cfg.sprint_speed,
        data.cfg.ground_accel,
        data.cfg.ground_friction,
        data.cfg.air_control,
        data.cfg.gravity,
        data.cfg.jump_speed,
        data.cfg.eye_height,
        data.cfg.capsule_half_height,
        data.cfg.capsule_radius,
        data.cfg.max_slope_deg,
        data.cfg.max_step_height,
        data.cfg.step_rise_speed,
        data.cfg.snap_to_ground,
        data.cfg.mouse_sensitivity,
        data.cfg.max_pitch,
        data.cfg.fov_y_deg,
        data.cfg.start_yaw,
    ] {
        w.f32(value);
    }
    for v in [
        data.position,
        data.velocity,
        data.horizontal_velocity,
        data.spawn,
        data.prev_position,
    ] {
        for c in v {
            w.f32(c);
        }
    }
    w.f32(data.yaw);
    w.f32(data.pitch);
    w.bool(data.grounded);
    w.f32(data.jump_buffer);
    w.f32(data.edge_grace);
    w.bool(data.pending_jump);
    w.f32(data.alpha);
    w.f64(data.clock_acc);
    w.f32(data.clock_alpha);
    let payload = w.into_vec();
    let decoded = decode_player(&payload).expect("decode").expect("present");
    assert_eq!(decoded.cfg, cfg);
    assert_eq!(decoded.position, data.position);
    assert_eq!(decoded.velocity, data.velocity);
    assert_eq!(decoded.horizontal_velocity, data.horizontal_velocity);
    assert_eq!(decoded.spawn, data.spawn);
    assert_eq!(decoded.prev_position, data.prev_position);
    assert_eq!(decoded.yaw, data.yaw);
    assert_eq!(decoded.pitch, data.pitch);
    assert_eq!(decoded.grounded, data.grounded);
    assert_eq!(decoded.jump_buffer, data.jump_buffer);
    assert_eq!(decoded.edge_grace, data.edge_grace);
    assert_eq!(decoded.pending_jump, data.pending_jump);
    assert_eq!(decoded.alpha, data.alpha);
    assert_eq!(decoded.clock_acc, data.clock_acc);
    assert_eq!(decoded.clock_alpha, data.clock_alpha);
    // Absent player marker.
    let mut w = Writer::new();
    w.bool(false);
    assert!(decode_player(&w.into_vec()).unwrap().is_none());
    // Non-finite position rejected.
    let mut bad = payload.clone();
    // Config 19 * 4 bytes after the bool marker, first position float.
    let pos = 1 + 19 * 4;
    bad[pos..pos + 4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
    assert!(decode_player(&bad).is_err());
    // Truncation rejected.
    assert!(decode_player(&payload[..payload.len() - 3]).is_err());
}

#[test]
fn slot_listing_reports_valid_and_corrupt_files() {
    let root = temp_root("list");
    let store = SaveStore::new(&root.to_string_lossy(), None);
    let manager = store.slot_manager();
    let meta = SaveMetadata {
        slot: "alpha".to_owned(),
        display_name: "alpha".to_owned(),
        level: "factory".to_owned(),
        fingerprint: [7u8; 16],
        tick: 120,
        game_time_ms: 2000,
        hours: 2000.0 / 3_600_000.0,
        saved_at_ms: 1_700_000_000_000,
        engine_version: "0.1.0".to_owned(),
    };
    let mut file = SaveFile::new(meta);
    file.set_section(Section::new("Lua", 1, Vec::new())).unwrap();
    manager.save("alpha", &file).expect("save alpha");
    std::fs::write(manager.dir().join("broken.gwesave"), b"not a save").unwrap();
    let text = format_save_list(&store).expect("list");
    assert!(text.contains("saves: 2 slot(s)"), "{text}");
    assert!(text.contains("alpha — "), "{text}");
    assert!(text.contains("level 'factory'"), "{text}");
    assert!(text.contains("tick 120"), "{text}");
    assert!(text.contains("broken.gwesave") == false);
    assert!(text.contains("broken — "), "{text}");
    assert!(text.contains("invalid:"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn slot_name_validation_rejects_traversal() {
    for bad in ["../evil", "a/b", "a\\b", "con", "..", "", "with space"] {
        assert!(validate_slot_name(bad).is_err(), "{bad:?} accepted");
    }
    for good in ["quick", "slot_1", "my-save"] {
        assert!(validate_slot_name(good).is_ok(), "{good:?} rejected");
    }
}

#[test]
fn container_save_roundtrip_unknown_sections_and_clear_rejections() {
    let root = fake_level_root("container");
    let root_text = root.to_string_lossy().to_string();
    let mut store = SaveStore::new(&root_text, Some("testlevel"));
    let cvars = cvars_app::new_registry();
    cvars_app::lock(&cvars)
        .set("r_weather_hour", "22")
        .unwrap();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    let report = save_to_slot(&mut store, "slot1", &inputs).expect("save");
    assert_eq!(report.slot, "slot1");
    assert!(report.bytes > 0);
    assert_eq!(report.metadata.level, "testlevel");
    for section in [
        SECTION_PLAYER,
        SECTION_ACTOR,
        SECTION_INVENTORY,
        SECTION_ITEMS,
        SECTION_HUD,
        SECTION_WEATHER,
        "Lua",
    ] {
        assert!(
            report.sections.iter().any(|s| s == section),
            "missing section {section}: {:?}",
            report.sections
        );
    }
    // Lua hooks absent -> section still present and decodes to an empty LuaSection.
    let saved = store.slot_manager().load("slot1").expect("reload");
    let lua = LuaSection::from_section(
        saved.section("Lua").expect("Lua section"),
        &Limits::default(),
    )
    .expect("lua section decodes");
    assert!(lua.is_empty());

    // Load restores Weather/Time and keeps the world untouched on success.
    cvars_app::lock(&cvars)
        .set("r_weather_hour", "5")
        .unwrap();
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, "slot1", &mut targets).expect("load");
    assert!(!summary.sim_restored && !summary.player_restored && !summary.items_restored);
    assert_eq!(cvars_app::lock(&cvars).get_i32("r_weather_hour"), Some(22));

    // Unknown optional section: ignored on load, preserved through the next save.
    let mut with_extra = saved.clone();
    with_extra
        .set_section(Section::new("Future/Extra", 7, vec![1, 2, 3]))
        .unwrap();
    store
        .slot_manager()
        .save("slot_extra", &with_extra)
        .expect("save extra");
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, "slot_extra", &mut targets).expect("load extra");
    assert_eq!(summary.unknown_sections, vec!["Future/Extra".to_string()]);
    assert_eq!(store.unknown_sections().len(), 1);
    let report_resave = save_to_slot(&mut store, "slot_extra2", &inputs).expect("resave");
    assert!(report_resave
        .sections
        .iter()
        .any(|s| s == "Future/Extra"));
    let reparsed = store.slot_manager().load("slot_extra2").expect("reparse");
    assert_eq!(
        reparsed.section_bytes("Future/Extra"),
        Some(&[1u8, 2, 3][..])
    );
    assert_eq!(reparsed.section("Future/Extra").unwrap().version, 7);
    store.set_unknown_sections(Vec::new());

    // Unknown required section is rejected.
    let mut required_extra = saved.clone();
    required_extra
        .set_section(Section::new("Future/Required", 1, vec![0]).required())
        .unwrap();
    store
        .slot_manager()
        .save("slot_req", &required_extra)
        .unwrap();
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let err = load_slot(&mut store, "slot_req", &mut targets).expect_err("required extra");
    assert!(err.contains("unknown required section"), "{err}");

    // Known section with an unsupported payload version is rejected.
    let mut wrong_version = saved.clone();
    wrong_version.section_mut("Inventory").unwrap().version = 2;
    store
        .slot_manager()
        .save("slot_version", &wrong_version)
        .unwrap();
    let err = load_slot(&mut store, "slot_version", &mut targets).expect_err("version");
    assert!(err.contains("payload version 2"), "{err}");

    // Missing required section is rejected.
    let mut missing = saved.clone();
    missing.remove_section(SECTION_INVENTORY);
    store.slot_manager().save("slot_missing", &missing).unwrap();
    let err = load_slot(&mut store, "slot_missing", &mut targets).expect_err("missing");
    assert!(err.contains("missing required section 'Inventory'"), "{err}");

    // CRC mismatch, truncation and bad magic are rejected with clear text.
    let path = store.slot_manager().path_for("slot1").unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut crc_bad = bytes.clone();
    let last = crc_bad.len() - 1;
    crc_bad[last] ^= 0xFF;
    std::fs::write(store.slot_manager().path_for("slot_crc").unwrap(), &crc_bad).unwrap();
    let err = load_slot(&mut store, "slot_crc", &mut targets).expect_err("crc");
    assert!(err.to_ascii_lowercase().contains("checksum") || err.contains("CRC"), "{err}");
    let trunc = &bytes[..bytes.len() - 12];
    std::fs::write(store.slot_manager().path_for("slot_trunc").unwrap(), trunc).unwrap();
    let err = load_slot(&mut store, "slot_trunc", &mut targets).expect_err("truncated");
    assert!(!err.is_empty());
    let mut magic_bad = bytes.clone();
    magic_bad[0] = b'X';
    std::fs::write(store.slot_manager().path_for("slot_magic").unwrap(), &magic_bad).unwrap();
    let err = load_slot(&mut store, "slot_magic", &mut targets).expect_err("magic");
    assert!(err.contains("magic") || err.contains("GWESAVE"), "{err}");

    // A corrupt slot leaves the live cvars untouched (the original error
    // happens before any apply).
    cvars_app::lock(&cvars)
        .set("r_weather_hour", "9")
        .unwrap();
    let _ = load_slot(&mut store, "slot_crc", &mut targets).expect_err("crc again");
    assert_eq!(cvars_app::lock(&cvars).get_i32("r_weather_hour"), Some(9));

    // Level name mismatch: a save copied from another level metadata.
    let mut wrong_level = saved.clone();
    wrong_level.metadata.level = "otherlevel".to_owned();
    store
        .slot_manager()
        .save("slot_level", &wrong_level)
        .unwrap();
    let err = load_slot(&mut store, "slot_level", &mut targets).expect_err("level");
    assert!(err.contains("is for level 'otherlevel'"), "{err}");

    // Fingerprint mismatch: changing a hashed level file invalidates the save.
    std::fs::write(
        root.join("gamedata/levels/testlevel/level.geom"),
        b"geom-v2-changed",
    )
    .unwrap();
    let mut fresh_store = SaveStore::new(&root_text, Some("testlevel"));
    let err = load_slot(&mut fresh_store, "slot1", &mut targets).expect_err("fingerprint");
    assert!(err.contains("fingerprint mismatch"), "{err}");

    // Bad slot names (path traversal) are rejected before touching the FS.
    for bad in ["../evil", "a/b", "con"] {
        let err = save_to_slot(&mut store, bad, &inputs).expect_err("bad slot");
        assert!(err.contains("bad slot name"), "{err}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn preview_section_is_optional_and_44a_saves_still_load() {
    let root = fake_level_root("preview");
    let cvars = cvars_app::new_registry();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let report = save_to_slot(&mut store, "newsave", &inputs).expect("save");
    assert!(
        report.sections.iter().any(|s| s == SECTION_PREVIEW),
        "44D saves carry the Preview section: {:?}",
        report.sections
    );
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 1);
    let preview = views[0].preview.as_ref().expect("preview decoded");
    assert!(!preview.has_actor && !preview.has_player);
    assert_eq!(preview.sim_agents, 0);
    assert!(slot_detail_text(&views[0]).contains("preview: "));
    assert!(format_save_list(&store).unwrap().contains("preview: "));

    // Strip the Preview section: this is exactly what a 44A file looks like.
    let saved = store.slot_manager().load("newsave").expect("reload");
    let mut old = saved.clone();
    old.remove_section(SECTION_PREVIEW);
    store.slot_manager().save("oldsave", &old).expect("save old");
    let views = list_save_views(&store).expect("views");
    let old_view = views.iter().find(|v| v.info.slot == "oldsave").expect("old");
    assert!(old_view.preview.is_none(), "44A file has no preview");
    assert_eq!(old_view.info.slot, "oldsave");
    assert!(slot_detail_text(old_view).contains("pre-44D save"));
    // The old file loads with the same pipeline (no Preview validation).
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let summary = load_slot(&mut store, "oldsave", &mut targets).expect("old save loads");
    assert!(summary.unknown_sections.is_empty());
    // A corrupt Preview payload is rejected on load (known optional section).
    let mut bad = saved.clone();
    bad.section_mut(SECTION_PREVIEW).unwrap().bytes = vec![0xff, 0x00];
    store.slot_manager().save("badpreview", &bad).unwrap();
    let err = load_slot(&mut store, "badpreview", &mut targets).expect_err("bad preview");
    assert!(err.contains("Preview"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn autosave_timer_queues_the_autosave_slot_and_skips_busy_or_level_less() {
    let root = fake_level_root("autosave");
    let cvars = cvars_app::new_registry();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let mut timer = AutosaveTimer::new();
    timer.set_now_ms(Some(1_000));
    // Off: no slot, no timer state.
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 0.0, 10, false, &inputs),
        AutosaveOutcome::Idle
    ));
    assert!(!store.slot_manager().dir().exists(), "off writes nothing");
    // Without a simulation the timer follows the monotonic clock (1 s
    // interval = 1000 ms): the frame counter `tick` is ignored, the first poll
    // arms the countdown and the poll 1 s later queues the write.
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 1.0, 100, false, &inputs),
        AutosaveOutcome::Idle
    ));
    assert_eq!(timer.clock(), Some(AutosaveClock::Monotonic));
    timer.set_now_ms(Some(1_999));
    assert!(matches!(
        autosave_with_sync(&mut store, &mut timer, 1.0, 4_000, false, &inputs, || panic!("idle sync")),
        AutosaveOutcome::Idle
    ));
    timer.set_now_ms(Some(2_000));
    let mut synced = false;
    let job = match autosave_with_sync(&mut store, &mut timer, 1.0, 9_000, false, &inputs, || synced = true) {
        AutosaveOutcome::Queued(job) => job,
        other => panic!("expected Queued, got {other:?}"),
    };
    assert!(synced);
    assert_eq!(job.slot, AUTOSAVE_SLOT);
    assert_eq!(job.slot, "autosave");
    assert_eq!(job.kind, gwe_save::SaveKind::Autosave);
    assert_eq!(timer.saves(), 1);
    // The frame-side call only queued the write: `wait` reports success after
    // the rename.
    let report = job.wait(&store).expect("autosave written");
    assert_eq!(report.slot, AUTOSAVE_SLOT);
    assert_eq!(report.bytes, job.bytes);
    assert!(store.slot_manager().exists(AUTOSAVE_SLOT).unwrap());
    let views = list_save_views(&store).expect("views");
    let auto = views
        .iter()
        .find(|v| v.info.slot == AUTOSAVE_SLOT)
        .expect("autosave slot listed");
    assert!(auto.info.is_valid(), "autosave slot parses");
    assert!(auto.preview.is_some(), "autosave slot has preview metadata");
    // Busy host (save menu / console): the due moment is skipped, no write.
    timer.set_now_ms(Some(3_000));
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 1.0, 10_000, true, &inputs),
        AutosaveOutcome::Skipped("busy")
    ));
    assert_eq!(timer.saves(), 1);
    assert_eq!(timer.skips(), 1);
    // A store without a loaded level skips as well.
    let mut no_level = SaveStore::new(&root.to_string_lossy(), None);
    timer.set_now_ms(Some(4_000));
    assert!(matches!(
        autosave_if_due(&mut no_level, &mut timer, 1.0, 10_000, false, &inputs),
        AutosaveOutcome::Skipped("no loaded level")
    ));
    // The next due moment with a valid level queues again.
    timer.set_now_ms(Some(5_000));
    match autosave_if_due(&mut store, &mut timer, 1.0, 10_000, false, &inputs) {
        AutosaveOutcome::Queued(job) => {
            job.wait(&store).expect("second autosave written");
        }
        other => panic!("expected Queued, got {other:?}"),
    }
    assert_eq!(timer.saves(), 2);
    store.flush_saves();
    assert_eq!(store.pending_saves(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn console_saves_lists_previews_and_deletes_slots() {
    let root = fake_level_root("saves-cmd");
    let cvars = cvars_app::new_registry();
    let inputs = SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars: &cvars,
    };
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    save_to_slot(&mut store, "quick", &inputs).expect("save");
    let text = console_saves(&store, &[]).expect("list");
    assert!(text.contains("saves: 1 slot(s)"), "{text}");
    assert!(text.contains("preview: "), "{text}");
    let err = console_saves(&store, &["bogus".to_owned()]).expect_err("unknown option");
    assert!(err.contains("unknown saves option"), "{err}");
    let err = console_saves(&store, &["delete".to_owned()]).expect_err("missing slot");
    assert!(err.contains("usage: saves delete <slot>"), "{err}");
    let out = console_saves(
        &store,
        &["delete".to_owned(), "quick".to_owned()],
    )
    .expect("delete");
    assert!(out.contains("deleted slot 'quick'"), "{out}");
    assert!(!store.slot_manager().exists("quick").unwrap());
    assert!(console_saves(&store, &[]).unwrap().contains("saves: 0 slot(s)"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn weather_integration_fields_roundtrip_and_old_slots_load() {
    // Old-slot payload written before the weather integration: only the
    // original entries, decoded without errors and leaving the added cvars
    // at their current defaults.
    let mut w = Writer::new();
    w.u32(2);
    w.str("r_weather");
    w.str("weather_default_clear");
    w.str("r_weather_hour");
    w.str("7");
    let pairs = decode_weather(&w.into_vec()).expect("old payload decodes");
    assert_eq!(pairs.len(), 2);
    let cvars = cvars_app::new_registry();
    {
        let mut reg = cvars_app::lock(&cvars);
        for (name, value) in &pairs {
            reg.set(name, value).expect("apply old entry");
        }
    }
    {
        let reg = cvars_app::lock(&cvars);
        assert_eq!(reg.get("r_weather"), Some("weather_default_clear"));
        assert_eq!(reg.get_i32("r_weather_hour"), Some(7));
        assert_eq!(reg.get_bool("r_weather_visual"), Some(true));
        assert_eq!(reg.get_bool("r_weather_dynamic"), Some(false));
        assert_eq!(reg.get_i32("r_weather_dynamic_seed"), Some(1));
        assert_eq!(reg.get_f32("r_weather_dynamic_hold"), Some(240.0));
        assert_eq!(reg.get_f32("r_weather_dynamic_blend"), Some(10.0));
        assert_eq!(reg.get("r_weather_dynamic_state"), Some(""));
    }
    // New save section carries the added visual / dynamic cvars and the
    // serialized dynamic machine state.
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather_visual", "1").expect("visual");
        reg.set("r_weather_fog", "1").expect("fog");
        reg.set("r_weather_fog_density", "0.03").expect("density");
        reg.set("r_weather_rain_layers", "2").expect("layers");
        reg.set("r_weather_dynamic", "1").expect("dynamic");
        reg.set("r_weather_dynamic_seed", "42").expect("seed");
        reg.set("r_weather_dynamic_hold", "30").expect("hold");
        reg.set("r_weather_dynamic_blend", "4").expect("blend");
        reg.set(
            "r_weather_dynamic_state",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42",
        )
        .expect("state");
    }
    let bytes = encode_weather(&cvars).expect("encode new payload");
    let decoded = decode_weather(&bytes).expect("decode new payload");
    let find = |name: &str| {
        decoded
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(find("r_weather_visual"), Some("1"));
    assert_eq!(find("r_weather_fog"), Some("1"));
    assert_eq!(find("r_weather_fog_density"), Some("0.03"));
    assert_eq!(find("r_weather_rain_layers"), Some("2"));
    assert_eq!(find("r_weather_dynamic"), Some("1"));
    assert_eq!(find("r_weather_dynamic_seed"), Some("42"));
    assert_eq!(find("r_weather_dynamic_hold"), Some("30"));
    assert_eq!(find("r_weather_dynamic_blend"), Some("4"));
    assert_eq!(
        find("r_weather_dynamic_state"),
        Some("v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42")
    );
    // Restore into mutated cvars.
    {
        let mut reg = cvars_app::lock(&cvars);
        reg.set("r_weather_visual", "0").expect("reset visual");
        reg.set("r_weather_dynamic", "0").expect("reset dynamic");
        reg.set("r_weather_dynamic_state", "").expect("reset state");
        reg.set("r_weather_dynamic_seed", "1").expect("reset seed");
        for (name, value) in &decoded {
            reg.set(name, value).expect("restore weather entry");
        }
    }
    let reg = cvars_app::lock(&cvars);
    assert_eq!(reg.get_bool("r_weather_visual"), Some(true));
    assert_eq!(reg.get_f32("r_weather_fog_density"), Some(0.03));
    assert_eq!(reg.get_bool("r_weather_dynamic"), Some(true));
    assert_eq!(reg.get_i32("r_weather_dynamic_seed"), Some(42));
    assert_eq!(
        reg.get("r_weather_dynamic_state"),
        Some("v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42")
    );
}

// ---------------------------------------------------------------------------
// Plan 53 S1: one encode per save, background write, clocks
// ---------------------------------------------------------------------------

fn simple_inputs<'a>(cvars: &'a gwe_core::SharedCVars) -> SaveInputs<'a> {
    SaveInputs {
        renderer: None,
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars,
    }
}

#[test]
fn every_save_encodes_the_container_exactly_once() {
    let root = fake_level_root("single-encode");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));

    // Synchronous save: build + one encode + atomic write of those bytes.
    gwe_save::reset_encode_calls();
    let report = save_to_slot(&mut store, "slot1", &inputs).expect("save");
    assert_eq!(
        gwe_save::encode_calls(),
        1,
        "save_to_slot must encode the container once"
    );
    assert_eq!(report.queue_wait_ms, 0.0);
    let on_disk = store.slot_manager().load_bytes("slot1").unwrap();
    assert_eq!(report.bytes, on_disk.len() as u64, "size comes from the bytes");
    println!(
        "single encode (sync): {} bytes, build {:.3} ms, encode {:.3} ms, write {:.3} ms",
        report.bytes, report.build_ms, report.encode_ms, report.save_ms
    );

    // Background save: one encode on the calling thread, none in the worker.
    gwe_save::reset_encode_calls();
    let job = submit_save(&mut store, "slot2", &inputs, gwe_save::SaveKind::Autosave)
        .expect("submit");
    assert_eq!(gwe_save::encode_calls(), 1, "submit_save encodes once");
    let report = job.wait(&store).expect("written");
    assert_eq!(
        gwe_save::encode_calls(),
        1,
        "the background write must not encode again"
    );
    assert_eq!(report.bytes, job.bytes);
    assert_eq!(
        report.bytes,
        store.slot_manager().load_bytes("slot2").unwrap().len() as u64
    );
    assert!(report.save_ms >= 0.0);
    println!(
        "single encode (async): {} bytes, build {:.3} ms, encode {:.3} ms, submit {:.3} ms, queue {:.3} ms, write {:.3} ms",
        report.bytes, report.build_ms, report.encode_ms, job.submit_ms, report.queue_wait_ms, report.save_ms
    );

    // Autosave goes through the same single-encode path.
    let mut timer = AutosaveTimer::new();
    timer.set_now_ms(Some(0));
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs),
        AutosaveOutcome::Idle
    ));
    timer.set_now_ms(Some(1_000));
    gwe_save::reset_encode_calls();
    match autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs) {
        AutosaveOutcome::Queued(job) => {
            assert_eq!(gwe_save::encode_calls(), 1, "autosave encodes once");
            job.wait(&store).expect("autosave written");
        }
        other => panic!("expected Queued, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn background_save_returns_before_the_disk_and_flushes_on_drop() {
    let root = fake_level_root("bg-save");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    // Slow disk (150 ms per write) through the IO test hook.
    store.slot_io().set_hooks(gwe_save::IoHooks {
        write_delay: std::time::Duration::from_millis(150),
        fail_before_rename: false,
    });
    let started = Instant::now();
    let job = submit_save(&mut store, "slot1", &inputs, gwe_save::SaveKind::Autosave)
        .expect("submit");
    let frame_side_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(
        frame_side_ms < 100.0,
        "the frame-side save call must not wait for the 150 ms disk write (took {frame_side_ms:.2} ms)"
    );
    assert_eq!(store.pending_saves(), 1, "one pending job in the queue");
    let report = job.wait(&store).expect("written");
    assert!(
        report.save_ms >= 150.0,
        "the write itself includes the injected disk delay: {} ms",
        report.save_ms
    );
    assert!(report.queue_wait_ms < 100.0, "queue wait {}", report.queue_wait_ms);
    let stats = store.save_io_stats().expect("stats");
    assert_eq!(stats.written, 1);
    assert_eq!(stats.pending, 0);
    assert_eq!(stats.max_pending, 1);
    assert!(stats.max_write_ms >= 150.0);
    println!(
        "background save: frame side {:.3} ms (build {:.3}, encode {:.3}, submit {:.3}), queue wait {:.3} ms, write {:.3} ms (injected 150 ms)",
        frame_side_ms, job.build_ms, job.encode_ms, job.submit_ms, report.queue_wait_ms, report.save_ms
    );

    // Exit with a queued save: dropping the store flushes and joins the
    // writer, so the pending file is complete on disk afterwards.
    let manager = store.slot_manager();
    let job = submit_save(&mut store, "slot2", &inputs, gwe_save::SaveKind::Autosave)
        .expect("submit");
    assert_eq!(store.pending_saves(), 1);
    drop(store);
    assert!(manager.exists("slot2").expect("exists"), "flush on drop");
    assert!(manager.load("slot2").expect("loads").metadata.slot == "slot2");
    let _ = job; // the job handle is only a token; the drop flush wrote it
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn background_saves_keep_order_coalesce_autosaves_and_report_failures() {
    let root = fake_level_root("bg-order");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    store.slot_io().set_hooks(gwe_save::IoHooks {
        write_delay: std::time::Duration::from_millis(40),
        fail_before_rename: false,
    });
    // Two mandatory saves into one slot: strict order, the later one wins.
    cvars_app::lock(&cvars).set("r_weather_hour", "3").unwrap();
    let first = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("first");
    cvars_app::lock(&cvars).set("r_weather_hour", "9").unwrap();
    let second = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("second");
    assert_ne!(first.id, second.id, "mandatory saves are never coalesced");
    assert!(first.wait(&store).is_ok());
    assert!(second.wait(&store).is_ok());
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    cvars_app::lock(&cvars).set("r_weather_hour", "1").unwrap();
    load_slot(&mut store, "quick", &mut targets).expect("load quick");
    assert_eq!(
        cvars_app::lock(&cvars).get_i32("r_weather_hour"),
        Some(9),
        "the later save of the slot wins"
    );

    // Two autosaves of the same slot while the worker is busy: the queued
    // (not started) autosave is coalesced into one write.
    store.slot_io().set_hooks(gwe_save::IoHooks {
        write_delay: std::time::Duration::from_millis(200),
        fail_before_rename: false,
    });
    let busy = submit_save(&mut store, "other", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("busy");
    let mut timer = AutosaveTimer::new();
    timer.set_now_ms(Some(0));
    assert!(matches!(
        autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs),
        AutosaveOutcome::Idle
    ));
    cvars_app::lock(&cvars).set("r_weather_hour", "11").unwrap();
    timer.set_now_ms(Some(1_000));
    let job_a = match autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs) {
        AutosaveOutcome::Queued(job) => job,
        other => panic!("expected Queued, got {other:?}"),
    };
    cvars_app::lock(&cvars).set("r_weather_hour", "17").unwrap();
    timer.set_now_ms(Some(2_000));
    let job_b = match autosave_if_due(&mut store, &mut timer, 1.0, 0, false, &inputs) {
        AutosaveOutcome::Queued(job) => job,
        other => panic!("expected Queued, got {other:?}"),
    };
    assert_ne!(job_a.id, job_b.id, "each coalesced autosave keeps its own id");
    let superseded = job_a
        .wait(&store)
        .expect_err("the replaced autosave was never written");
    assert!(
        superseded.contains("superseded"),
        "the replaced autosave reports its own result: {superseded}"
    );
    let stats = store.save_io_stats().expect("stats");
    assert_eq!(stats.coalesced, 1);
    assert!(busy.wait(&store).is_ok());
    store.flush_saves();
    assert_eq!(
        store.save_io_stats().expect("stats").written,
        4,
        "quick x2 (mandatory, never coalesced) + busy 'other' + one coalesced autosave"
    );
    cvars_app::lock(&cvars).set("r_weather_hour", "1").unwrap();
    load_slot(&mut store, AUTOSAVE_SLOT, &mut targets).expect("load autosave");
    assert_eq!(
        cvars_app::lock(&cvars).get_i32("r_weather_hour"),
        Some(17),
        "the coalesced autosave carries the newer state"
    );

    // A failing disk: the error is reported and the previous slot stays.
    let before = store.slot_manager().load_bytes("quick").expect("quick bytes");
    store.slot_io().set_hooks(gwe_save::IoHooks {
        write_delay: std::time::Duration::ZERO,
        fail_before_rename: true,
    });
    cvars_app::lock(&cvars).set("r_weather_hour", "23").unwrap();
    let failed = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("submit failing save");
    let error = failed.wait(&store).expect_err("the write must fail");
    assert!(error.contains("write slot 'quick'"), "{error}");
    assert_eq!(
        store.slot_manager().load_bytes("quick").expect("quick bytes"),
        before,
        "previous slot file intact after a failed write"
    );
    assert_eq!(store.save_io_stats().expect("stats").failed, 1);
    store.slot_io().set_hooks(gwe_save::IoHooks::default());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn load_waits_for_a_pending_background_write_of_the_same_slot() {
    let root = fake_level_root("load-wait");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    cvars_app::lock(&cvars).set("r_weather_hour", "22").unwrap();
    save_to_slot(&mut store, "slot1", &inputs).expect("sync save");
    store.slot_io().set_hooks(gwe_save::IoHooks {
        write_delay: std::time::Duration::from_millis(150),
        fail_before_rename: false,
    });
    cvars_app::lock(&cvars).set("r_weather_hour", "5").unwrap();
    let job = submit_save(&mut store, "slot1", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("submit");
    // The live cvars change again while the write is in flight.
    cvars_app::lock(&cvars).set("r_weather_hour", "8").unwrap();
    let mut targets = LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars: &cvars,
    };
    let started = Instant::now();
    let summary = load_slot(&mut store, "slot1", &mut targets).expect("load");
    let waited_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(
        waited_ms >= 50.0,
        "load must wait for the pending write (waited {waited_ms:.2} ms)"
    );
    assert!(summary.bytes > 0);
    assert_eq!(
        cvars_app::lock(&cvars).get_i32("r_weather_hour"),
        Some(5),
        "the load read the new content, not the previous slot file"
    );
    assert!(job.wait(&store).is_ok());
    println!("load during pending write: waited {waited_ms:.2} ms for the write");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn autosave_period_does_not_depend_on_frame_rate() {
    // No simulation: the timer follows the monotonic clock, so 60/120/240 FPS
    // over the same wall time fire the same number of autosaves at the same
    // moment (the old `frames * 60` rule fired 4x earlier at 240 FPS).
    for fps in [60u32, 120, 240] {
        let root = fake_level_root(&format!("fps-{fps}"));
        let cvars = cvars_app::new_registry();
        let inputs = simple_inputs(&cvars);
        let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        let mut timer = AutosaveTimer::new();
        let frame_ms = 1000.0 / f64::from(fps);
        let frames = 61 * u64::from(fps);
        let mut fires = Vec::new();
        for frame in 0..frames {
            let now_ms = (frame as f64 * frame_ms).round() as u64;
            timer.set_now_ms(Some(now_ms));
            // The host passes the frame counter as `tick` without `--sim`.
            match autosave_if_due(&mut store, &mut timer, 60.0, frame + 1, false, &inputs) {
                AutosaveOutcome::Queued(job) => fires.push((now_ms, job)),
                AutosaveOutcome::Idle => {}
                other => panic!("{fps} FPS: unexpected {other:?}"),
            }
        }
        assert_eq!(fires.len(), 1, "{fps} FPS fired {fires:?}");
        let (at_ms, job) = &fires[0];
        assert!(
            (59_900..=60_100).contains(at_ms),
            "{fps} FPS fired at {at_ms} ms"
        );
        job.wait(&store).expect("autosave written");
        store.flush_saves();
        println!("autosave clock: {fps} FPS fired once at {at_ms} ms (60 s interval)");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn level_identity_cache_is_invalidated_on_level_change() {
    let root = fake_level_root("identity");
    // Second level in the same root with different files.
    let other = root.join("gamedata").join("levels").join("otherlevel");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("level.geom"), b"geom-v2").unwrap();
    std::fs::write(other.join("level.cform"), b"cform-v2").unwrap();
    std::fs::write(other.join("level.ltx"), b"[level]\nname = otherlevel\n").unwrap();
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let first = save_to_slot(&mut store, "slot1", &inputs).expect("save");
    assert_eq!(first.metadata.level, "testlevel");
    // Same level name: the cached identity is reused (no file re-read).
    let cached = store.identity().expect("cached identity");
    assert_eq!(cached.fingerprint, first.metadata.fingerprint);
    store.set_level(Some("testlevel"));
    assert_eq!(store.identity().expect("still cached").fingerprint, cached.fingerprint);
    // A level change drops the cache: the next save fingerprints the new level.
    store.set_level(Some("otherlevel"));
    let second = save_to_slot(&mut store, "slot2", &inputs).expect("save other level");
    assert_eq!(second.metadata.level, "otherlevel");
    assert_ne!(
        second.metadata.fingerprint, first.metadata.fingerprint,
        "level change invalidated the cached identity"
    );
    // Explicit invalidation (level files changed under the same name).
    std::fs::write(other.join("level.cform"), b"cform-v3").unwrap();
    store.invalidate_identity();
    let third = save_to_slot(&mut store, "slot3", &inputs).expect("save changed level");
    assert_ne!(
        third.metadata.fingerprint, second.metadata.fingerprint,
        "invalidate_identity re-reads the level files"
    );
    let _ = std::fs::remove_dir_all(&root);
}
