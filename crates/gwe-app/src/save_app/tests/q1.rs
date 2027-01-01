//! Plan 62 Q1/Q2 tests: per-slot operation order (autosave / manual / autosave,
//! delete vs write), version-bound load after a failed write, reserved
//! new-save names and the single-read slot view cache.

use super::super::*;
use super::fake_level_root;
use crate::cvars_app;
use gwe_save::{IoHooks, SaveKind};
use std::time::Duration;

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

fn slow(ms: u64) -> IoHooks {
    IoHooks {
        write_delay: Duration::from_millis(ms),
        fail_before_rename: false,
    }
}

fn failing(delay_ms: u64) -> IoHooks {
    IoHooks {
        write_delay: Duration::from_millis(delay_ms),
        fail_before_rename: true,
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

#[test]
fn autosave_manual_autosave_of_one_slot_ends_with_the_newest_content() {
    // Plan 62 Q1: autosave A -> manual B -> autosave C of one slot while the
    // writer is busy with another slot. Before the fix C replaced A in place,
    // so B was written last and the slot ended up with the older manual save.
    let root = fake_level_root("q1-abc");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    store.slot_io().set_hooks(slow(80));
    let busy = submit_save(&mut store, "other", &ins, SaveKind::Mandatory).expect("busy job");
    set_weather(&cvars, "weather_a", "1");
    let a = submit_save(&mut store, "auto", &ins, SaveKind::Autosave).expect("autosave A");
    std::thread::sleep(Duration::from_millis(5));
    set_weather(&cvars, "weather_b", "2");
    let b = submit_save(&mut store, "auto", &ins, SaveKind::Mandatory).expect("manual B");
    std::thread::sleep(Duration::from_millis(5));
    set_weather(&cvars, "weather_c", "3");
    let c = submit_save(&mut store, "auto", &ins, SaveKind::Autosave).expect("autosave C");
    assert_ne!(a.id, c.id, "C must be appended after the manual barrier B");
    assert_ne!(b.id, c.id);
    let stats = store.save_io_stats().expect("stats");
    assert_eq!(stats.coalesced, 0, "no autosave was replaced before B");
    // A keeps its own result: a waiter of A gets A's save, not C's.
    let report_a = a.wait(&store).expect("A outcome");
    let report_b = b.wait(&store).expect("B outcome");
    assert!(
        report_a.metadata.saved_at_ms < report_b.metadata.saved_at_ms,
        "A was built before B: {} vs {}",
        report_a.metadata.saved_at_ms,
        report_b.metadata.saved_at_ms
    );
    let report_c = c.wait(&store).expect("C outcome");
    assert!(
        report_b.metadata.saved_at_ms < report_c.metadata.saved_at_ms,
        "B was built before C"
    );
    assert!(busy.wait(&store).is_ok());
    store.flush_saves();
    // The file on disk is C (the newest autosave), not the older manual B.
    let loaded = store.slot_manager().load("auto").expect("auto on disk");
    assert_eq!(
        loaded.metadata.saved_at_ms, report_c.metadata.saved_at_ms,
        "the newest autosave C is the final file"
    );
    let mut t = targets(&cvars);
    load_slot(&mut store, "auto", &mut t).expect("load auto");
    assert_eq!(
        weather(&cvars),
        ("weather_c".to_owned(), 3),
        "the loaded world is C's state"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_quick_save_is_reported_and_the_previous_version_loads_on_request() {
    // Plan 62 Q1: F5 accepted, F9 pressed, the write fails before the rename.
    // The load must report the failure instead of silently loading the older
    // valid version; a second (explicit) load takes the last successful one.
    let root = fake_level_root("q1-fail");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    set_weather(&cvars, "weather_ok", "3");
    save_to_slot(&mut store, QUICK_SLOT, &ins).expect("good save");
    let good_bytes = store
        .slot_manager()
        .load_bytes(QUICK_SLOT)
        .expect("good bytes");
    // F5: the write fails after the temp file is synced, before the rename.
    store.slot_io().set_hooks(failing(80));
    set_weather(&cvars, "weather_lost", "9");
    let f5 = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("submit F5");
    // The live state changes again before F9.
    set_weather(&cvars, "weather_live", "1");
    let mut t = targets(&cvars);
    let error = load_slot(&mut store, QUICK_SLOT, &mut t)
        .expect_err("a failed newest save must not be loaded silently");
    assert!(error.contains("failed"), "{error}");
    assert!(error.contains("NOT loaded"), "{error}");
    assert_eq!(
        weather(&cvars),
        ("weather_live".to_owned(), 1),
        "the world was not replaced by the older version"
    );
    assert_eq!(
        store.slot_manager().load_bytes(QUICK_SLOT).unwrap(),
        good_bytes,
        "the previous slot file stayed intact"
    );
    let error = f5.wait(&store).expect_err("F5 failed");
    assert!(error.contains("write slot"), "{error}");
    // The explicit second load takes the last successful version.
    let summary = load_slot(&mut store, QUICK_SLOT, &mut t)
        .expect("the last successful version loads on request");
    assert!(summary.bytes > 0);
    assert_eq!(
        weather(&cvars),
        ("weather_ok".to_owned(), 3),
        "the last successful version was restored"
    );
    // After a successful save the strict behaviour is back: no stale offer.
    store.slot_io().set_hooks(IoHooks::default());
    set_weather(&cvars, "weather_new", "5");
    let job = submit_save(&mut store, QUICK_SLOT, &ins, SaveKind::Mandatory).expect("submit");
    assert!(job.wait(&store).is_ok());
    set_weather(&cvars, "weather_live", "1");
    load_slot(&mut store, QUICK_SLOT, &mut t).expect("load the new save");
    assert_eq!(weather(&cvars), ("weather_new".to_owned(), 5));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn delete_is_ordered_with_a_pending_write_of_the_same_slot() {
    // Plan 62 Q1: a confirmed delete must not be undone by a write that was
    // already accepted for the slot (the delete used to remove the file
    // out-of-band and the pending rename resurrected it).
    let root = fake_level_root("q1-delete");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    store.slot_io().set_hooks(slow(120));
    set_weather(&cvars, "weather_a", "4");
    let job = submit_save(&mut store, "slot1", &ins, SaveKind::Mandatory).expect("pending write");
    assert_eq!(store.pending_saves_for("slot1"), 1);
    store
        .delete_slot("slot1")
        .expect("the delete is queued behind the write");
    assert!(
        !store.slot_manager().exists("slot1").unwrap(),
        "the slot stays deleted after the pending write landed"
    );
    assert!(
        job.wait(&store).is_ok(),
        "the pending write itself still succeeded"
    );
    store.flush_saves();
    assert!(!store.slot_manager().exists("slot1").unwrap());
    // The other order: a write accepted after the delete publishes the slot.
    let job = submit_save(&mut store, "slot1", &ins, SaveKind::Mandatory).expect("new write");
    assert!(job.wait(&store).is_ok());
    assert!(store.slot_manager().exists("slot1").unwrap());
    // A delete of a slot that does not exist is reported, not ignored.
    store.delete_slot("slot1").expect("delete");
    assert!(store.delete_slot("slot1").is_err());
    // Without a background writer the delete is a plain file removal.
    let mut fresh = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    assert!(fresh.delete_slot("slot1").is_err());
    set_weather(&cvars, "weather_b", "6");
    save_to_slot(&mut fresh, "slot2", &ins).expect("sync save");
    fresh.delete_slot("slot2").expect("plain delete");
    assert!(!fresh.slot_manager().exists("slot2").unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_new_save_name_is_reserved_until_the_write_finishes() {
    // Plan 62 Q1: two saves of the "new save" row before the first write
    // landed got the same name because the list only looked at the disk.
    let root = fake_level_root("q1-reserve");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    store.slot_io().set_hooks(failing(120));
    set_weather(&cvars, "weather_a", "4");
    let job = submit_save(&mut store, "save1", &ins, SaveKind::Mandatory).expect("first save");
    let views = list_save_views(&store).expect("views");
    let pending: Vec<&str> = views
        .iter()
        .filter(|view| view.pending)
        .map(|view| view.info.slot.as_str())
        .collect();
    assert_eq!(pending, vec!["save1"], "the accepted write reserves its name");
    assert_eq!(
        crate::save_menu_app::next_slot_name(&views),
        "save2",
        "the reserved name is not offered to a second save"
    );
    assert!(!views[0].can_load(), "a slot being written cannot be loaded");
    assert!(views[0].info.metadata.is_none());
    // The write fails: no file, the reservation is released.
    assert!(job.wait(&store).is_err(), "the write fails");
    let views = list_save_views(&store).expect("views");
    assert!(views.is_empty(), "{views:?}");
    assert_eq!(crate::save_menu_app::next_slot_name(&views), "save1");
    // A successful write frees the name too and shows up with its metadata.
    store.slot_io().set_hooks(IoHooks::default());
    let job = submit_save(&mut store, "save1", &ins, SaveKind::Mandatory).expect("second save");
    assert!(job.wait(&store).is_ok());
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 1);
    assert!(!views[0].pending);
    assert!(views[0].can_load());
    assert_eq!(crate::save_menu_app::next_slot_name(&views), "save2");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn slot_views_are_read_once_per_revision_and_metadata_matches_the_preview() {
    // Plan 62 Q1: the menu used to read a slot twice per refresh (metadata via
    // `list`, preview via a second `load`), so the two could come from
    // different versions. Every slot is now read and parsed once and cached
    // per revision.
    let root = fake_level_root("q1-views");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    set_weather(&cvars, "weather_a", "3");
    save_to_slot(&mut store, "a", &ins).expect("save a");
    set_weather(&cvars, "weather_b", "4");
    save_to_slot(&mut store, "b", &ins).expect("save b");
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 2);
    assert_eq!(
        store.view_cache_stats(),
        (2, 0),
        "each slot is read and parsed exactly once"
    );
    assert_eq!(views[0].info.slot, "a");
    assert_eq!(
        views[0].preview.as_ref().expect("preview").weather,
        "weather_a"
    );
    assert_eq!(views[1].info.slot, "b");
    assert_eq!(
        views[1].preview.as_ref().expect("preview").weather,
        "weather_b"
    );
    // An unchanged refresh reuses the cached views without reading the files.
    let again = list_save_views(&store).expect("views");
    assert_eq!(store.view_cache_stats(), (2, 2));
    assert_eq!(again[1].preview, views[1].preview);
    // A new save of `a` changes its metadata and its preview together.
    set_weather(&cvars, "weather_c", "7");
    save_to_slot(&mut store, "a", &ins).expect("re-save a");
    let views = list_save_views(&store).expect("views");
    assert_eq!(
        store.view_cache_stats(),
        (3, 3),
        "only the changed slot is read again (one new read, the other slot from cache)"
    );
    let a = &views[0];
    assert_eq!(a.info.slot, "a");
    let meta = a.info.metadata.as_ref().expect("metadata");
    assert!(meta.saved_at_ms > 0);
    assert_eq!(
        a.preview.as_ref().expect("preview").weather,
        "weather_c",
        "metadata and preview come from the same (new) version"
    );
    // A finished background write drops the cached view of its slot.
    store.slot_io().set_hooks(IoHooks::default());
    set_weather(&cvars, "weather_d", "8");
    let job = submit_save(&mut store, "b", &ins, SaveKind::Mandatory).expect("submit b");
    assert!(job.wait(&store).is_ok());
    let events = store.take_save_events();
    assert_eq!(events.len(), 1);
    let views = list_save_views(&store).expect("views");
    assert_eq!(views[1].info.slot, "b");
    assert_eq!(
        views[1].preview.as_ref().expect("preview").weather,
        "weather_d"
    );
    assert_eq!(store.view_cache_stats().0, 4, "b was read once more");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_slot_revision_reports_the_committed_bytes_of_its_newest_write() {
    // The reader binds to the revision it asked for: the writer records the
    // size and container CRC32 of the bytes it committed.
    let root = fake_level_root("q1-revision");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    assert_eq!(store.slot_revision("quick").accepted, 0);
    set_weather(&cvars, "weather_a", "2");
    let job = submit_save(&mut store, "quick", &ins, SaveKind::Mandatory).expect("submit");
    assert!(job.wait(&store).is_ok());
    let revision = store.slot_revision("quick");
    assert_eq!(revision.accepted, 1);
    assert_eq!(revision.settled, 1);
    assert_eq!(revision.committed, 1);
    assert!(revision.newest_committed());
    assert!(!revision.has_pending());
    let bytes = store.slot_manager().load_bytes("quick").expect("bytes");
    assert_eq!(revision.committed_bytes, bytes.len() as u64);
    assert_eq!(
        revision.committed_digest,
        gwe_save::io::container_digest(&bytes)
    );
    let settled = store
        .wait_slot_revision("quick", 1, Duration::from_secs(1))
        .expect("settle");
    assert_eq!(settled.kind, gwe_save::io::SlotOutcomeKind::Written);
    let id = settled.bytes.expect("committed bytes id");
    assert_eq!(id.bytes, bytes.len() as u64);
    assert_eq!(id.digest, gwe_save::io::container_digest(&bytes));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn menu_refresh_reads_each_slot_once_for_1_10_and_100_slots() {
    // Plan 62 Q1: "Измерить число чтений" — every slot file is read and
    // parsed once per revision, a repeated refresh reads nothing.
    let root = fake_level_root("q1-scale");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let mut created = 0usize;
    for count in [1usize, 10, 100] {
        while created < count {
            set_weather(&cvars, "weather_scale", "5");
            save_to_slot(&mut store, &format!("slot{created}"), &ins).expect("save");
            created += 1;
        }
        let (reads_before, hits_before) = store.view_cache_stats();
        let started = std::time::Instant::now();
        let views = list_save_views(&store).expect("views");
        let first_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(views.len(), count);
        let (reads, hits) = store.view_cache_stats();
        let new_reads = reads - reads_before;
        let cached = hits - hits_before;
        assert_eq!(
            new_reads + cached,
            count as u64,
            "every slot is either read once or served from the cache"
        );
        let started = std::time::Instant::now();
        let again = list_save_views(&store).expect("views");
        let cached_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(again.len(), count);
        let (reads2, hits2) = store.view_cache_stats();
        assert_eq!(reads2, reads, "a repeated refresh reads no slot file");
        assert_eq!(hits2 - hits, count as u64, "every slot came from the cache");
        println!(
            "save menu refresh: {count} slot(s) -> first {first_ms:.2} ms ({new_reads} read(s), {cached} cached), repeated {cached_ms:.2} ms ({count} cached)"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_slot_name_that_differs_only_in_letter_case_is_refused(/* plan 75 M2 */) {
    // Windows file names ignore case: `save1.gwesave` and `SAVE1.gwesave` are
    // the same file. Before the fix `next_slot_name` offered `save1` next to
    // an existing `Save1`, and a save under the other spelling could overwrite
    // an existing slot or a write that was still pending.
    let root = fake_level_root("q1-case");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    save_to_slot(&mut store, "save1", &ins).expect("save save1");
    let before = store.slot_manager().load_bytes("save1").expect("bytes");
    // Existing `save1`: saving to `SAVE1` is refused with a readable error and
    // no write is queued; the existing file is untouched.
    let error = submit_save(&mut store, "SAVE1", &ins, SaveKind::Mandatory)
        .expect_err("a name that differs only in case from an existing slot is refused");
    let text = error.to_string();
    assert!(
        text.contains("SAVE1") && text.contains("save1"),
        "error names both spellings: {text}"
    );
    assert_eq!(store.pending_saves_for("SAVE1"), 0, "no write was queued");
    assert_eq!(
        store.slot_manager().load_bytes("save1").unwrap(),
        before,
        "the existing slot file is untouched"
    );
    // A shared prefix is not a collision: `save10` is a different slot.
    let job = submit_save(&mut store, "save10", &ins, SaveKind::Mandatory).expect("save10");
    assert!(job.wait(&store).is_ok());
    assert!(store.slot_manager().exists("save10").unwrap());
    // Pending write of `save2`: another spelling `SAVE2` is refused too, so
    // the two spellings never create two files (or race on one).
    store.slot_io().set_hooks(slow(150));
    set_weather(&cvars, "weather_pending", "7");
    let pending =
        submit_save(&mut store, "save2", &ins, SaveKind::Mandatory).expect("pending save2");
    assert_eq!(store.pending_saves_for("save2"), 1);
    let error = submit_save(&mut store, "SAVE2", &ins, SaveKind::Mandatory)
        .expect_err("a name that differs only in case from a pending write is refused");
    let text = error.to_string();
    assert!(
        text.contains("SAVE2") && text.contains("save2"),
        "error names both spellings: {text}"
    );
    assert!(pending.wait(&store).is_ok());
    store.flush_saves();
    let files: Vec<String> = store
        .slot_manager()
        .slot_files()
        .expect("slot files")
        .into_iter()
        .map(|(slot, _)| slot)
        .collect();
    let save2_files = files
        .iter()
        .filter(|slot| slot.eq_ignore_ascii_case("save2"))
        .count();
    assert_eq!(save2_files, 1, "exactly one save2 file: {files:?}");
    // The exact spelling of an existing slot still overwrites it (explicit
    // re-save of the row the user selected).
    let job = submit_save(&mut store, "save1", &ins, SaveKind::Mandatory).expect("re-save save1");
    assert!(job.wait(&store).is_ok());
    let _ = std::fs::remove_dir_all(&root);
}


#[test]
fn menu_create_reserves_occupied_names_and_never_replaces_a_new_arrival() {
    let root = fake_level_root("q2-menu-create");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let manager = store.slot_manager();
    manager.ensure_dir().unwrap();
    let occupied = manager.path_for("Save1").unwrap();
    std::fs::create_dir(&occupied).unwrap();
    let views = list_save_views(&store).unwrap();
    let name = crate::save_menu_app::next_slot_name(&views);
    assert_eq!(name, "save2");
    assert!(submit_interactive_save(&mut store, "save1", &ins, true).is_err());
    set_weather(&cvars, "original", "5");
    save_to_slot(&mut store, &name, &ins).unwrap();
    let before = manager.load_bytes(&name).unwrap();
    set_weather(&cvars, "late", "7");
    assert!(submit_interactive_save(&mut store, &name, &ins, true).is_err());
    assert_eq!(manager.load_bytes(&name).unwrap(), before);
    let next = crate::save_menu_app::next_slot_name(&list_save_views(&store).unwrap());
    assert_eq!(next, "save3");
    let job = submit_interactive_save(&mut store, &next, &ins, true).unwrap();
    job.wait(&store).unwrap();
    assert!(occupied.is_dir());
    assert_eq!(manager.load_bytes(&name).unwrap(), before);
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn menu_delete_during_a_write_reports_one_result_and_does_not_remove_the_next_write() {
    let root = fake_level_root("q5-menu-delete");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    set_weather(&cvars, "before", "5");
    let a = submit_interactive_save(&mut store, "quick", &ins, false).unwrap();
    let deletion = store.queue_menu_delete("Quick").unwrap();
    set_weather(&cvars, "after", "9");
    let b = submit_interactive_save(&mut store, "quick", &ins, false).unwrap();
    assert_eq!(store.queue_menu_delete("quick").unwrap(), deletion);
    assert!(a.id < deletion && deletion < b.id);
    a.wait(&store).unwrap();
    b.wait(&store).unwrap();
    let receipts = store.take_delete_results();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].1.result(), Some(Ok(())));
    assert!(store.take_delete_results().is_empty());
    assert_eq!(store.slot_revision("QUICK").committed, 3);
    set_weather(&cvars, "live", "0");
    load_slot(&mut store, "QUICK", &mut targets(&cvars)).unwrap();
    assert_eq!(weather(&cvars), ("after".into(), 9));
    // A failed deletion must not be reported as a failed write or consume
    // a second F9 confirmation when the original file becomes readable.
    let path = store.slot_manager().path_for("quick").unwrap();
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    store.queue_menu_delete("quick").unwrap();
    store.flush_saves();
    let failure = store.take_delete_results();
    assert!(failure[0].1.result().unwrap().is_err());
    std::fs::write(&path, saved).unwrap();
    load_slot(&mut store, "Quick", &mut targets(&cvars)).unwrap();
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_new_file_between_failed_save_and_second_f9_requires_fresh_confirmation() {
    let root = fake_level_root("q5-confirm");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    set_weather(&cvars, "first", "1");
    save_to_slot(&mut store, QUICK_SLOT, &ins).unwrap();
    store.slot_io().set_hooks(failing(0));
    set_weather(&cvars, "lost", "2");
    let failed = submit_interactive_save(&mut store, QUICK_SLOT, &ins, false).unwrap();
    assert!(failed.wait(&store).is_err());
    assert!(load_slot(&mut store, "Quick", &mut targets(&cvars)).is_err());
    let mut other = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    set_weather(&cvars, "third", "3");
    save_to_slot(&mut other, QUICK_SLOT, &ins).unwrap();
    set_weather(&cvars, "live", "4");
    let error = load_slot(&mut store, QUICK_SLOT, &mut targets(&cvars)).unwrap_err();
    assert!(error.contains("NOT loaded"), "{error}");
    assert_eq!(weather(&cvars), ("live".into(), 4));
    load_slot(&mut store, QUICK_SLOT, &mut targets(&cvars)).unwrap();
    assert_eq!(weather(&cvars), ("third".into(), 3));
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn only_successful_world_installations_restart_the_autosave_deadline() {
    let root = fake_level_root("q7-autosave");
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    save_to_slot(&mut store, QUICK_SLOT, &ins).unwrap();
    let mut timer = AutosaveTimer::new();
    let poll = |timer: &mut AutosaveTimer, store: &mut SaveStore, ms: u64| {
        timer.set_now_ms(Some(ms));
        autosave_if_due(store, timer, 10.0, 0, false, &ins)
    };
    assert!(matches!(poll(&mut timer, &mut store, 0), AutosaveOutcome::Idle));
    store.slot_io().set_hooks(failing(0));
    let AutosaveOutcome::Queued(old) = poll(&mut timer, &mut store, 10_000) else { panic!() };
    assert!(old.wait(&store).is_err());
    load_slot(&mut store, QUICK_SLOT, &mut targets(&cvars)).unwrap();
    assert!(!store.is_current_job(old.id));
    assert!(matches!(poll(&mut timer, &mut store, 20_000), AutosaveOutcome::Idle));
    assert!(!timer.retry_pending());
    assert_eq!(timer.counts(), (1, 1, 0, 0, 0));
    assert!(load_slot(&mut store, "missing", &mut targets(&cvars)).is_err());
    assert!(matches!(poll(&mut timer, &mut store, 29_999), AutosaveOutcome::Idle));
    let AutosaveOutcome::Queued(failed) = poll(&mut timer, &mut store, 30_000) else { panic!() };
    assert!(failed.wait(&store).is_err());
    assert!(matches!(poll(&mut timer, &mut store, 30_001), AutosaveOutcome::Idle));
    assert_eq!(timer.counts(), (2, 2, 0, 0, 1));
    assert!(timer.retry_pending());
    store.slot_io().set_hooks(IoHooks::default());
    assert!(matches!(poll(&mut timer, &mut store, 30_250), AutosaveOutcome::Idle));
    let AutosaveOutcome::Queued(retry) = poll(&mut timer, &mut store, 30_251) else { panic!() };
    retry.wait(&store).unwrap();
    assert!(matches!(poll(&mut timer, &mut store, 30_252), AutosaveOutcome::Idle));
    assert_eq!(timer.counts(), (3, 3, 0, 1, 1));
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn generation_recovery_requires_confirmation_of_both_exact_files() {
    let root = fake_level_root("2c-recovery");
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    for (name, hour) in [("first", "1"), ("second", "2")] {
        set_weather(&cvars, name, hour);
        save_to_slot(&mut store, QUICK_SLOT, &inputs(&cvars)).unwrap();
    }
    let manager = store.slot_manager();
    let path = manager.path_for(QUICK_SLOT).unwrap();
    let previous = manager.previous_generation(QUICK_SLOT).unwrap();
    let mut t = targets(&cvars);
    set_weather(&cvars, "live", "3");
    for damage in [b"damage-1", b"damage-2"] {
        std::fs::write(&path, damage).unwrap();
        let views = list_save_views(&store).unwrap();
        assert_eq!(views.len(), 1);
        assert!(views[0].can_load());
        assert_eq!(views[0].recovery_tick, Some(previous.metadata.tick));
        assert!(super::super::meta::slot_row_label(&views[0]).contains("backup tick"));
        let error = load_slot(&mut store, QUICK_SLOT, &mut t).unwrap_err();
        assert!(error.contains("previous generation tick"), "{error}");
        assert_eq!(weather(&cvars), ("live".to_owned(), 3));
    }
    let mut replacement = gwe_save::SaveFile::parse(&previous.bytes).unwrap();
    replacement.metadata.display_name.push('X');
    std::fs::write(&previous.path, replacement.encode().unwrap()).unwrap();
    assert!(load_slot(&mut store, QUICK_SLOT, &mut t).unwrap_err().contains("NOT loaded"));
    load_slot(&mut store, QUICK_SLOT, &mut t).unwrap();
    assert_eq!(weather(&cvars), ("first".to_owned(), 1));
    assert_eq!(std::fs::read(&path).unwrap(), b"damage-2");
    assert!(load_slot(&mut store, QUICK_SLOT, &mut t).is_err());
    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

fn await_scan(scan: &mut MenuScan, store: &SaveStore) -> Vec<SlotView> {
    let start = std::time::Instant::now();
    loop {
        if let Some(result) = scan.poll(store) {
            return result.unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn menu_scan_discards_superseded_and_invalidated_results() {
    let root = fake_level_root("menu-revision");
    let store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let manager = store.slot_manager();
    std::fs::create_dir_all(manager.dir()).unwrap();
    let mut scan = MenuScan::default();
    scan.request();
    assert!(scan.poll(&store).is_none());
    scan.cancel();
    assert!(scan.poll(&store).is_none());
    scan.request();
    assert!(scan.poll(&store).is_none());
    std::fs::write(manager.path_for("added").unwrap(), b"broken").unwrap();
    store.invalidate_view("added");
    let views = await_scan(&mut scan, &store);
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].info.slot, "added");
    assert!(!views[0].info.is_valid());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "manual slot menu latency measurement"]
fn measure_large_slot_menu() {
    use crate::save_menu_app::SaveMenuApp;
    use std::time::Instant;
    let root = fake_level_root("menu-1024");
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    let cvars = cvars_app::new_registry();
    set_weather(&cvars, "weather_a", "4");
    save_to_slot(&mut store, "save1", &inputs(&cvars)).unwrap();
    let manager = store.slot_manager();
    let bytes = std::fs::read(manager.path_for("save1").unwrap()).unwrap();
    for n in 2..=1024 {
        std::fs::write(manager.path_for(&format!("save{n}")).unwrap(), &bytes).unwrap();
    }
    let mut menu = SaveMenuApp::new();
    let mut scan = MenuScan::default();
    for pass in 1..=2 {
        let start = Instant::now();
        menu.open_with(&[], "reading");
        scan.request();
        assert!(scan.poll(&store).is_none());
        let submit = start.elapsed();
        let views = await_scan(&mut scan, &store);
        let ready = start.elapsed();
        assert_eq!(views.len(), 1024);
        assert!(views.iter().all(|v| v.info.is_valid()));
        let apply = Instant::now();
        menu.refresh(&views);
        println!("slots=1024 pass={pass} bytes_per_slot={} open_submit={submit:?} ready={ready:?} apply={:?}", bytes.len(), apply.elapsed());
        assert_eq!(menu.model().rows[0].slot, "save1025");
        menu.close();
    }
    std::fs::remove_dir_all(root).unwrap();
}
