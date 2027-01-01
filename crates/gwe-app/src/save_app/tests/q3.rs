//! Plan 67 Q3 tests: console save/saves use the same ordered writer/revision
//! journal as F5 and the autosave (no direct `write_encoded` bypass).
//!
//! * F5(A) -> console `save quick` (B) -> F9 waits on revision B and loads B;
//! * `saves delete quick` -> console save -> `load quick` finds the file;
//! * a pending write is waited for by the load (replacement during read);
//!   an out-of-band replacement of the file is reported, never substituted;
//! * a failed console save leaves the failure in the journal, the next
//!   command clears the stale "previous version" offer and succeeds.

use super::super::*;
use super::fake_level_root;
use crate::cvars_app;
use gwe_save::io::{container_digest, IoHooks};
use gwe_save::{SaveKind, SlotManager, SlotSource};
use std::time::Duration;

fn poll_slot(
    read: &mut QuickRead,
    store: &mut SaveStore,
    targets: &mut LoadTargets<'_>,
) -> Result<LoadSummary, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let std::task::Poll::Ready(result) = read.poll(store, targets) {
            return result;
        }
        assert!(std::time::Instant::now() < deadline, "slot reader stalled");
        read.wait_for_redraw();
    }
}

#[test]
fn quick_read_cancellation_revision_race_budget_and_retry_preserve_the_owner() {
    use crate::world_barrier::{close_world, mount_world_at, world_epoch, WorldSwitch};
    let root = fake_level_root("q3-quick-read");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let world = mount_world_at(7);
    store.bind_world(world);
    set_weather(&cvars, "weather_a", "1");
    store.slot_io().set_hooks(slow(80));
    let a = submit_save(&mut store, QUICK_SLOT, &inputs(&cvars), SaveKind::Mandatory).unwrap();
    let pending = QuickRead::start(&mut store).unwrap();
    assert!(WorldSwitch::begin(world).is_err());
    drop(pending);
    assert!(WorldSwitch::begin(world).is_ok(), "cancel releases the owner immediately");
    a.wait(&store).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.reader.upgrade().is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut stale = QuickRead::start(&mut store).unwrap();
    set_weather(&cvars, "weather_b", "7");
    let b = submit_save(&mut store, QUICK_SLOT, &inputs(&cvars), SaveKind::Mandatory).unwrap();
    set_weather(&cvars, "live", "8");
    let mut t = targets(&cvars);
    let err = poll_slot(&mut stale, &mut store, &mut t).unwrap_err();
    assert!(err.contains("revision changed"), "{err}");
    b.wait(&store).unwrap();
    store.scene_bytes = usize::MAX;
    let mut denied = QuickRead::start(&mut store).unwrap();
    assert!(poll_slot(&mut denied, &mut store, &mut t).is_err());
    assert_eq!(weather(&cvars), ("live".to_owned(), 8));
    assert_eq!(world_epoch(world), Some(7));
    store.scene_bytes = 0;
    let mut fresh = QuickRead::start(&mut store).unwrap();
    poll_slot(&mut fresh, &mut store, &mut t).expect("retry");
    assert_eq!(weather(&cvars), ("weather_b".to_owned(), 7));
    assert_eq!(world_epoch(world), Some(8));
    close_world(world);
    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn menu_read_pins_the_selected_source_and_only_tracks_own_revisions_for_own_rows() {
    let root = fake_level_root("menu-read-source");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let mut t = targets(&cvars);
    let slot = "camp";
    set_weather(&cvars, "legacy", "3");
    let old = save_to_slot(&mut store, slot, &inputs(&cvars)).unwrap();
    let shared = SlotManager::for_appdata(&root);
    std::fs::create_dir_all(shared.dir()).unwrap();
    std::fs::rename(&old.path, shared.path_for(slot).unwrap()).unwrap();

    // The own row disappeared after listing. It cannot import a namesake.
    set_weather(&cvars, "live", "8");
    let mut missing = QuickRead::start_menu(&mut store, slot, SlotSource::Own).unwrap();
    assert!(poll_slot(&mut missing, &mut store, &mut t).is_err());
    assert_eq!(weather(&cvars), ("live".to_owned(), 8));

    // A concurrent own write must neither replace nor invalidate the import.
    let mut import = QuickRead::start_menu(&mut store, slot, SlotSource::Legacy).unwrap();
    let job = submit_save(&mut store, slot, &inputs(&cvars), SaveKind::Mandatory).unwrap();
    job.wait(&store).unwrap();
    assert_eq!(poll_slot(&mut import, &mut store, &mut t).unwrap().slot, slot);
    assert_eq!(weather(&cvars), ("legacy".to_owned(), 3));

    let mut stale = QuickRead::start_menu(&mut store, slot, SlotSource::Own).unwrap();
    set_weather(&cvars, "new", "9");
    let job = submit_save(&mut store, slot, &inputs(&cvars), SaveKind::Mandatory).unwrap();
    let error = poll_slot(&mut stale, &mut store, &mut t).unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    set_weather(&cvars, "live", "8");
    let mut fresh = QuickRead::start_menu(&mut store, slot, SlotSource::Own).unwrap();
    poll_slot(&mut fresh, &mut store, &mut t).unwrap();
    job.wait(&store).unwrap();
    assert_eq!(weather(&cvars), ("new".to_owned(), 9));
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn menu_read_checks_network_role_before_reading_and_before_installing() {
    use crate::world_barrier::{bind_session, close_world, mount_world_at, world_epoch, WorldRole};
    let root = fake_level_root("menu-read-role");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let world = mount_world_at(12);
    store.bind_world(world);
    set_weather(&cvars, "saved", "6");
    save_to_slot(&mut store, "camp", &inputs(&cvars)).unwrap();
    let mut read = QuickRead::start_menu(&mut store, "camp", SlotSource::Own).unwrap();
    set_weather(&cvars, "live", "8");
    bind_session(world, WorldRole::Host);
    let error = poll_slot(&mut read, &mut store, &mut targets(&cvars)).unwrap_err();
    assert!(error.contains("session changed"), "{error}");
    assert_eq!(weather(&cvars), ("live".to_owned(), 8));
    assert_eq!(world_epoch(world), Some(12));
    bind_session(world, WorldRole::Client);
    assert!(QuickRead::start_menu(&mut store, "camp", SlotSource::Legacy).is_err());
    close_world(world);
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn menu_read_cancelled_after_validation_does_not_consume_recovery_confirmation() {
    use crate::world_barrier::{close_world, mount_world_at, world_epoch, WorldSwitch};
    let root = fake_level_root("menu-read-recovery");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let world = mount_world_at(20);
    store.bind_world(world);
    for (name, hour) in [("backup", "1"), ("primary", "2")] {
        set_weather(&cvars, name, hour);
        save_to_slot(&mut store, "camp", &inputs(&cvars)).unwrap();
    }
    let path = store.slot_manager().path_for("camp").unwrap();
    std::fs::write(&path, b"damaged").unwrap();
    let row = list_save_views(&store).unwrap().remove(0);
    assert!(row.can_load() && row.recovery_tick.is_some());
    let start = |store: &mut SaveStore| QuickRead::start_menu(store, &row.info.slot, row.info.source).unwrap();
    set_weather(&cvars, "live", "8");
    let mut t = targets(&cvars);
    let error = poll_slot(&mut start(&mut store), &mut store, &mut t).unwrap_err();
    assert!(error.contains("previous generation tick"), "{error}");

    let cancelled = start(&mut store);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.reader.upgrade().is_some() {
        assert!(std::time::Instant::now() < deadline, "slot reader stalled");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(WorldSwitch::begin(world).is_err());
    drop(cancelled);
    assert!(WorldSwitch::begin(world).is_ok());
    assert_eq!(world_epoch(world), Some(20));
    assert_eq!(weather(&cvars), ("live".to_owned(), 8));

    poll_slot(&mut start(&mut store), &mut store, &mut t).unwrap();
    assert_eq!(world_epoch(world), Some(21));
    assert_eq!(weather(&cvars), ("backup".to_owned(), 1));
    assert_eq!(std::fs::read(path).unwrap(), b"damaged");
    close_world(world);
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

fn inputs<'a>(cvars: &'a gwe_core::SharedCVars) -> SaveInputs<'a> {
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

fn targets<'a>(cvars: &'a gwe_core::SharedCVars) -> LoadTargets<'a> {
    LoadTargets {
        props: None,
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cull: None,
        cvars,
    }
}

fn set_weather(cvars: &gwe_core::SharedCVars, name: &str, hour: &str) {
    let mut reg = cvars_app::lock(cvars);
    reg.set("r_weather", name).unwrap();
    reg.set("r_weather_hour", hour).unwrap();
}

fn weather(cvars: &gwe_core::SharedCVars) -> (String, i32) {
    let reg = cvars_app::lock(cvars);
    (
        reg.get("r_weather").unwrap_or_default().to_owned(),
        reg.get_i32("r_weather_hour").unwrap_or(-1),
    )
}

fn slow(ms: u64) -> IoHooks {
    IoHooks {
        write_delay: Duration::from_millis(ms),
        fail_before_rename: false,
    }
}

fn failing(ms: u64) -> IoHooks {
    IoHooks {
        write_delay: Duration::from_millis(ms),
        fail_before_rename: true,
    }
}

#[test]
fn console_save_after_f5_updates_the_revision_journal_and_f9_loads_it() {
    let root = fake_level_root("q3-f5");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));

    // F5 writes A through the queue.
    set_weather(&cvars, "weather_a", "1");
    let f5 = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("F5 submit");
    let report_a = f5.wait(&store).expect("F5 written");
    let bytes_a = store.slot_manager().load_bytes(QUICK_SLOT).expect("A bytes");
    assert_eq!(report_a.bytes, bytes_a.len() as u64);
    let rev_a = store.slot_revision(QUICK_SLOT);
    assert_eq!((rev_a.accepted, rev_a.committed), (1, 1));
    let _ = store.take_save_events();

    // Console `save quick` writes B with different bytes through the same
    // ordered writer/revision journal.
    set_weather(&cvars, "weather_b", "17");
    let line = console_save(
        &mut store,
        Some(QUICK_SLOT),
        None,
        None,
        None,
        None,
        None,
        None,
        &cvars,
    )
    .expect("console save");
    assert!(
        line.contains("save: slot 'quick' ->"),
        "console output format kept: {line}"
    );
    assert!(line.contains("bytes,") && line.contains("tick 0"), "{line}");
    let bytes_b = store.slot_manager().load_bytes(QUICK_SLOT).expect("B bytes");
    println!(
        "q3 console save B: F5 A {} bytes -> B {} bytes; console line: {line}",
        bytes_a.len(),
        bytes_b.len()
    );
    assert_ne!(bytes_a, bytes_b, "console save wrote different bytes B");
    let rev_b = store.slot_revision(QUICK_SLOT);
    assert_eq!(
        (rev_b.accepted, rev_b.committed),
        (2, 2),
        "console save took its own revision in the journal"
    );
    assert_eq!(rev_b.committed_bytes, bytes_b.len() as u64);
    assert_eq!(rev_b.committed_digest, container_digest(&bytes_b));
    assert!(
        !rev_b.has_pending() && rev_b.newest_committed(),
        "console save is finished and committed: {rev_b:?}"
    );
    assert_eq!(store.pending_saves(), 0);
    // The finished console write is published as the same SaveEvent the
    // F5 / autosave path emits (the host drains it for the save-menu status).
    let events = store.take_save_events();
    assert_eq!(events.len(), 1, "one published save event: {events:?}");
    assert_eq!(events[0].slot, QUICK_SLOT);
    assert!(events[0].is_written() && events[0].error.is_none(), "{events:?}");

    // F9 after the console save must load B (previously it failed against
    // the digest of A because the console write bypassed the journal).
    set_weather(&cvars, "weather_live", "5");
    let mut t = targets(&cvars);
    let summary = load_slot(&mut store, QUICK_SLOT, &mut t).expect("F9 loads B");
    assert_eq!(summary.bytes, bytes_b.len() as u64);
    assert_eq!(
        weather(&cvars),
        ("weather_b".to_owned(), 17),
        "F9 restored the console save B, not A"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn delete_then_console_save_leaves_the_file_and_the_load_finds_it() {
    let root = fake_level_root("q3-delete");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    // Slow writer: the delete must be ordered behind the accepted write and
    // the console save after the delete.
    store.slot_io().set_hooks(slow(60));

    set_weather(&cvars, "weather_a", "2");
    let pending = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("F5 A");
    let del = console_saves(
        &store,
        &["delete".to_owned(), QUICK_SLOT.to_owned()],
    )
    .expect("saves delete quick");
    assert!(del.contains("deleted slot 'quick'"), "{del}");
    assert!(pending.wait(&store).is_ok(), "the queued F5 write finished");
    assert!(
        !store.slot_manager().exists(QUICK_SLOT).unwrap(),
        "the delete removed the slot behind the pending write"
    );
    let _ = store.take_save_events();

    // Console save after the delete re-creates the file through the queue.
    set_weather(&cvars, "weather_b", "8");
    let line = console_save(
        &mut store,
        Some(QUICK_SLOT),
        None,
        None,
        None,
        None,
        None,
        None,
        &cvars,
    )
    .expect("console save after delete");
    assert!(line.contains("save: slot 'quick' ->"), "{line}");
    assert!(
        store.slot_manager().exists(QUICK_SLOT).unwrap(),
        "the console save left a file on disk"
    );
    let bytes_b = store.slot_manager().load_bytes(QUICK_SLOT).expect("B bytes");
    assert_eq!(
        store.slot_revision(QUICK_SLOT).committed_bytes,
        bytes_b.len() as u64
    );

    // Load finds the file and restores B.
    set_weather(&cvars, "weather_live", "1");
    let mut t = targets(&cvars);
    load_slot(&mut store, QUICK_SLOT, &mut t).expect("load after delete+save");
    assert_eq!(weather(&cvars), ("weather_b".to_owned(), 8));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pending_and_replaced_slots_are_not_silently_substituted() {
    let root = fake_level_root("q3-read");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    store.slot_io().set_hooks(slow(80));

    // A is written; then a slow B is accepted. A load arriving while B is
    // still being written waits for B's revision and loads B.
    set_weather(&cvars, "weather_a", "1");
    let a = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("A submit");
    assert!(a.wait(&store).is_ok());
    set_weather(&cvars, "weather_b", "9");
    let b = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("B submit");
    set_weather(&cvars, "weather_live", "4");
    let mut t = targets(&cvars);
    let summary = load_slot(&mut store, QUICK_SLOT, &mut t).expect("load waits for B");
    assert!(b.wait(&store).is_ok());
    let on_disk = store.slot_manager().load_bytes(QUICK_SLOT).expect("B bytes");
    assert_eq!(
        summary.bytes,
        on_disk.len() as u64,
        "the load read the pending write's bytes, not the stale A"
    );
    assert_eq!(weather(&cvars), ("weather_b".to_owned(), 9));

    // A file replaced behind the writer (not through the journal) must be
    // reported instead of silently loading another version.
    store.slot_io().set_hooks(IoHooks::default());
    set_weather(&cvars, "weather_other", "6");
    console_save(&mut store, Some("other"), None, None, None, None, None, None, &cvars).expect("other");
    let other_file = store.slot_manager().load("other").expect("other file");
    store
        .slot_manager()
        .save(QUICK_SLOT, &other_file)
        .expect("out-of-band replace");
    set_weather(&cvars, "weather_live", "4");
    let mut t = targets(&cvars);
    let err = load_slot(&mut store, QUICK_SLOT, &mut t)
        .expect_err("replaced file must not be loaded silently");
    assert!(
        err.contains("replaced by a newer save while loading"),
        "{err}"
    );
    assert_eq!(
        weather(&cvars),
        ("weather_live".to_owned(), 4),
        "the rejected load left the live cvars untouched"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn console_save_failure_is_recorded_and_the_next_command_recovers() {
    let root = fake_level_root("q3-fail");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));

    // First console save creates the writer and commits A.
    set_weather(&cvars, "weather_a", "1");
    console_save(&mut store, None, None, None, None, None, None, None, &cvars).expect("console save A");
    let a_bytes = store.slot_manager().load_bytes(QUICK_SLOT).expect("A bytes");
    let _ = store.take_save_events();

    // Next console save fails before the rename: reported and recorded.
    store.slot_io().set_hooks(failing(20));
    set_weather(&cvars, "weather_bad", "7");
    let err = console_save(&mut store, None, None, None, None, None, None, None, &cvars)
        .expect_err("failed console save");
    assert!(err.contains("write slot 'quick'"), "{err}");
    let events = store.take_save_events();
    assert_eq!(events.len(), 1, "one published failure event: {events:?}");
    assert!(!events[0].is_written(), "the event reports the failure");
    assert!(
        events[0]
            .error
            .as_deref()
            .is_some_and(|e| !e.is_empty()),
        "{events:?}"
    );
    let revision = store.slot_revision(QUICK_SLOT);
    assert!(revision.newest_failed(), "{revision:?}");
    assert_eq!(revision.committed, 1, "the committed revision is still A");
    assert_eq!(
        store.slot_manager().load_bytes(QUICK_SLOT).unwrap(),
        a_bytes,
        "the previous slot file stayed intact"
    );

    // F9 does not silently load the older A; the live state stays untouched.
    set_weather(&cvars, "weather_live", "3");
    let mut t = targets(&cvars);
    let err = load_slot(&mut store, QUICK_SLOT, &mut t).expect_err("failed newest save");
    assert!(err.contains("failed") && err.contains("NOT loaded"), "{err}");
    assert_eq!(weather(&cvars), ("weather_live".to_owned(), 3));

    // The next console command after the failure succeeds, clears the stale
    // offer and is loaded by the following F9.
    store.slot_io().set_hooks(IoHooks::default());
    set_weather(&cvars, "weather_c", "11");
    let line = console_save(&mut store, None, None, None, None, None, None, None, &cvars)
        .expect("console save C after the failure");
    assert!(line.contains("save: slot 'quick' ->"), "{line}");
    let revision = store.slot_revision(QUICK_SLOT);
    assert!(!revision.newest_failed(), "{revision:?}");
    assert!(revision.newest_committed(), "{revision:?}");
    set_weather(&cvars, "weather_live", "2");
    let mut t = targets(&cvars);
    load_slot(&mut store, QUICK_SLOT, &mut t).expect("load C");
    assert_eq!(weather(&cvars), ("weather_c".to_owned(), 11));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn console_host_save_and_load_commands_use_the_ordered_writer() {
    let root = fake_level_root("q3-host");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let mut console = crate::console_app::ConsoleApp::new(cvars.clone());
    let mut cam: Option<[f32; 5]> = None;
    let last = |console: &crate::console_app::ConsoleApp| -> String {
        console
            .log()
            .last()
            .map(|l| l.text.clone())
            .unwrap_or_default()
    };
    let run = |console: &mut crate::console_app::ConsoleApp,
               store: &mut SaveStore,
               cvars: &gwe_core::SharedCVars,
               cam: &mut Option<[f32; 5]>,
               line: &str|
     -> String {
        let mut host = crate::console_host::AppConsoleHost {
            props: None,
            lua: None,
            camera: cam,
            cvars: cvars.clone(),
            stats: crate::stats_app::shared_summary(),
            echo: false,
            net: None,
            sim: None,
            player: None,
            items: None,
            cull: None,
            weather_owner: None,
            save_renderer: None,
            save_store: Some(store),
            registries: None,
            mandatory_failure: None,
        };
        console.execute_line(line, &mut host);
        console
            .log()
            .last()
            .map(|l| l.text.clone())
            .unwrap_or_default()
    };

    set_weather(&cvars, "weather_a", "4");
    let out = run(&mut console, &mut store, &cvars, &mut cam, "save quick");
    assert!(out.contains("save: slot 'quick' ->"), "{out}");
    assert!(store.slot_manager().exists(QUICK_SLOT).unwrap());
    assert_eq!(store.slot_revision(QUICK_SLOT).committed, 1);

    let out = run(
        &mut console,
        &mut store,
        &cvars,
        &mut cam,
        "saves delete quick",
    );
    assert!(out.contains("deleted slot 'quick'"), "{out}");
    assert!(!store.slot_manager().exists(QUICK_SLOT).unwrap());

    set_weather(&cvars, "weather_b", "21");
    let out = run(&mut console, &mut store, &cvars, &mut cam, "save quick");
    assert!(out.contains("save: slot 'quick' ->"), "{out}");
    assert!(store.slot_manager().exists(QUICK_SLOT).unwrap());
    assert_eq!(
        store.slot_revision(QUICK_SLOT).committed,
        3,
        "save (1), delete (2), save (3)"
    );

    set_weather(&cvars, "weather_live", "1");
    let out = run(&mut console, &mut store, &cvars, &mut cam, "load quick");
    assert!(out.contains("load: slot 'quick' restored"), "{out}");
    assert_eq!(weather(&cvars), ("weather_b".to_owned(), 21));
    let _ = last(&console);
    let _ = std::fs::remove_dir_all(&root);
}
