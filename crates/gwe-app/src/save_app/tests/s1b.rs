//! Plan 53 S1b tests: exit / CLI save helper, completion mailbox and the
//! bounded frame-side mandatory submit (no window needed).

use super::super::*;
use super::fake_level_root;
use crate::cvars_app;
use std::time::{Duration, Instant};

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

fn slow_hooks(delay_ms: u64) -> gwe_save::IoHooks {
    gwe_save::IoHooks {
        write_delay: Duration::from_millis(delay_ms),
        fail_before_rename: false,
    }
}

fn failing_hooks() -> gwe_save::IoHooks {
    gwe_save::IoHooks {
        write_delay: Duration::ZERO,
        fail_before_rename: true,
    }
}

#[test]
fn save_mandatory_and_wait_writes_before_returning_and_flushes_the_queue() {
    let root = fake_level_root("exit-save");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    // Slow disk (150 ms per write) through the IO test hook.
    store.slot_io().set_hooks(slow_hooks(150));
    // A queued background autosave is already waiting when the exit save runs.
    cvars_app::lock(&cvars).set("r_weather_hour", "7").unwrap();
    let pending = submit_save(&mut store, AUTOSAVE_SLOT, &inputs, gwe_save::SaveKind::Autosave)
        .expect("queued autosave");
    assert_eq!(store.pending_saves(), 1);
    cvars_app::lock(&cvars).set("r_weather_hour", "13").unwrap();
    let started = Instant::now();
    let report = save_mandatory_and_wait(&mut store, "quicksave", &inputs)
        .expect("--save must write the slot before returning");
    let waited_ms = started.elapsed().as_secs_f64() * 1000.0;
    // Two 150 ms writes: the queued autosave, then the exit save itself.
    assert!(
        waited_ms >= 280.0,
        "save_mandatory_and_wait must wait for the disk (took {waited_ms:.2} ms)"
    );
    assert_eq!(report.slot, "quicksave");
    assert_eq!(store.pending_saves(), 0, "everything queued was flushed");
    // Both slot files exist and are complete the moment the call returns.
    let manager = store.slot_manager();
    assert_eq!(
        manager.load("quicksave").expect("quicksave on disk").metadata.slot,
        "quicksave"
    );
    assert!(manager.load(AUTOSAVE_SLOT).expect("autosave on disk").metadata.tick == 0);
    assert_eq!(
        report.bytes,
        manager.load_bytes("quicksave").unwrap().len() as u64,
        "the report size is the file on disk"
    );
    assert!(report.save_ms >= 150.0, "write time {}", report.save_ms);
    // The exit save's own event was consumed by the helper; the autosave
    // completion stays in the mailbox for the host to print.
    let events = store.take_save_events();
    assert!(
        events.iter().all(|e| e.slot == AUTOSAVE_SLOT),
        "the --save event must not be reported twice: {events:?}"
    );
    assert!(events.iter().any(|e| e.id == pending.id && e.is_written()));
    assert!(store.take_save_events().is_empty(), "mailbox drained");
    println!(
        "exit save: save_mandatory_and_wait {waited_ms:.2} ms (2 writes x 150 ms injected), {} bytes, write {:.2} ms",
        report.bytes, report.save_ms
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_mandatory_and_wait_reports_a_failed_write_and_keeps_the_previous_slot() {
    let root = fake_level_root("exit-save-fail");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    cvars_app::lock(&cvars).set("r_weather_hour", "21").unwrap();
    save_to_slot(&mut store, "quicksave", &inputs).expect("good save");
    let before = store.slot_manager().load_bytes("quicksave").unwrap();
    store.slot_io().set_hooks(failing_hooks());
    cvars_app::lock(&cvars).set("r_weather_hour", "4").unwrap();
    let error = save_mandatory_and_wait(&mut store, "quicksave", &inputs)
        .expect_err("a failing disk must be reported");
    assert!(error.contains("write slot 'quicksave'"), "{error}");
    assert_eq!(
        store.slot_manager().load_bytes("quicksave").unwrap(),
        before,
        "the previous slot file stays intact"
    );
    assert_eq!(store.save_io_stats().expect("stats").failed, 1);
    let events = store.take_save_events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(!events[0].is_written());
    assert!(events[0]
        .error
        .as_deref()
        .unwrap()
        .contains("injected write failure"));
    assert!(events[0].menu_status().starts_with("Save failed: "));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_events_report_background_completions_to_the_host() {
    let root = fake_level_root("save-events");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    assert!(store.take_save_events().is_empty());
    assert_eq!(store.pending_save_events(), 0);
    // Success: the completion sink pushes one event when the job finishes
    // (before `wait` returns).
    let job = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("submit");
    let report = job.wait(&store).expect("written");
    let events = store.take_save_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(event.id, job.id);
    assert_eq!(event.slot, "quick");
    assert_eq!(event.kind, gwe_save::SaveKind::Mandatory);
    assert_eq!(event.bytes, report.bytes);
    assert!(event.is_written());
    assert!(event.error.is_none());
    assert!(event
        .path
        .as_ref()
        .is_some_and(|p| p.ends_with("quick.gwesave")));
    assert!(event
        .line()
        .contains("save: slot 'quick' written in background"));
    assert!(event.line().contains("bytes"));
    assert_eq!(
        event.menu_status(),
        format!("Saved slot 'quick' ({} B)", report.bytes)
    );
    assert!(store.take_save_events().is_empty(), "drain empties the mailbox");
    // Failure: the event carries the error and the "Save failed" status.
    store.slot_io().set_hooks(failing_hooks());
    let job = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Autosave)
        .expect("submit");
    let error = job.wait(&store).expect_err("write fails");
    assert!(error.contains("write slot 'quick'"), "{error}");
    let events = store.take_save_events();
    assert_eq!(events.len(), 1, "{events:?}");
    let failed = &events[0];
    assert_eq!(failed.id, job.id);
    assert_eq!(failed.kind, gwe_save::SaveKind::Autosave);
    assert!(!failed.is_written());
    assert!(failed.path.is_none());
    assert!(failed.line().contains("save: slot 'quick' failed:"));
    assert!(failed.line().contains("previous slot file is unchanged"));
    assert!(failed.menu_status().starts_with("Save failed: "));
    // The mailbox keeps at most MAX_SAVE_EVENTS entries when never drained.
    store.slot_io().set_hooks(gwe_save::IoHooks::default());
    for _ in 0..(MAX_SAVE_EVENTS + 4) {
        let job = submit_save(&mut store, "quick", &inputs, gwe_save::SaveKind::Autosave)
            .expect("submit");
        job.wait(&store).expect("written");
    }
    assert_eq!(store.pending_save_events(), MAX_SAVE_EVENTS);
    assert_eq!(store.take_save_events().len(), MAX_SAVE_EVENTS);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn frame_side_mandatory_submit_is_bounded_when_the_queue_is_full() {
    let root = fake_level_root("bounded-submit");
    let cvars = cvars_app::new_registry();
    let inputs = simple_inputs(&cvars);
    let mut store = SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
    assert!(
        store.set_io_capacity(1),
        "capacity set before the writer exists"
    );
    // 400 ms per write: the running job holds the queue for longer than the
    // 250 ms mandatory wait budget.
    store.slot_io().set_hooks(slow_hooks(400));
    let running = submit_save(&mut store, "a", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("first save starts");
    std::thread::sleep(Duration::from_millis(30));
    let queued = submit_save(&mut store, "b", &inputs, gwe_save::SaveKind::Mandatory)
        .expect("second save occupies the single queue slot");
    let started = Instant::now();
    let rejected = submit_save(&mut store, "c", &inputs, gwe_save::SaveKind::Mandatory);
    let waited_ms = started.elapsed().as_secs_f64() * 1000.0;
    match rejected {
        Err(SubmitSaveError::QueueFull) => {}
        other => panic!("expected a bounded QueueFull error, got {other:?}"),
    }
    assert!(
        waited_ms >= MANDATORY_QUEUE_WAIT_MS as f64 - 20.0,
        "must wait the bounded budget, waited {waited_ms:.1} ms"
    );
    assert!(
        waited_ms < 380.0,
        "the frame-side wait must stay bounded (waited {waited_ms:.1} ms)"
    );
    // The previous saves still complete and the rejected one wrote nothing.
    assert!(running.wait(&store).is_ok());
    assert!(queued.wait(&store).is_ok());
    store.flush_saves();
    assert!(!store.slot_manager().exists("c").unwrap());
    assert_eq!(store.save_io_stats().expect("stats").written, 2);
    assert_eq!(store.save_io_stats().expect("stats").rejected_full, 1);
    println!(
        "bounded mandatory submit: QueueFull after {waited_ms:.1} ms (budget {MANDATORY_QUEUE_WAIT_MS} ms)"
    );
    let _ = std::fs::remove_dir_all(&root);
}
