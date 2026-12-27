//! Plan 70 S2 tests: one slot with several revision sources.
//!
//! * Run A: an inherited legacy save of the same client kind is listed as its
//!   own entry after the own version was deleted, the default load reports the
//!   deleted own revision instead of silently loading the legacy file, the
//!   explicit legacy source imports it, the old file stays byte-identical and
//!   a restarted store loads the legacy save by the plain slot name.
//! * Run B (Windows, case-insensitive file system): `casea`, delete `casea`,
//!   create `CaseA` — one file, the delete is reported, `CaseA` loads and after
//!   a restart `casea` resolves to the same file again.
//! * Case-only name conflicts (own and legacy) are detected before any write.
//! * The "load the previous revision" offer is invalidated by a source change
//!   (`Own` <-> `Legacy`).

use super::super::*;
use super::fake_level_root;
use crate::cvars_app;
use gwe_save::{SaveFile, SaveKind, SlotManager, SlotSource};

fn inputs<'a>(cvars: &'a gwe_core::SharedCVars) -> SaveInputs<'a> {
    SaveInputs {
        sim: None,
        player: None,
        items: None,
        ui_lua: None,
        cvars,
    }
}

fn targets<'a>(cvars: &'a gwe_core::SharedCVars) -> LoadTargets<'a> {
    LoadTargets {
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

/// Stages a valid inherited legacy save `slot` with metadata `tick` in the
/// shared directory `<root>/appdata/saves` (the source of old client saves).
/// The sections and the level fingerprint come from the real save pipeline
/// (a temporary own slot is staged and removed), so the file loads through
/// the normal `load_slot` validation.
fn stage_legacy_save(
    store: &mut SaveStore,
    root: &std::path::Path,
    cvars: &gwe_core::SharedCVars,
    slot: &str,
    tick: u64,
) -> (std::path::PathBuf, Vec<u8>) {
    let stage = format!("stage_{slot}");
    let ins = inputs(cvars);
    save_to_slot(store, &stage, &ins).expect("stage save");
    let raw = store.slot_manager().load_bytes(&stage).expect("stage bytes");
    std::fs::remove_file(
        store
            .slot_manager()
            .dir()
            .join(format!("{stage}.gwesave")),
    )
    .expect("remove the staged own slot");
    let mut file = SaveFile::parse(&raw).expect("parse the staged save");
    file.metadata.slot = slot.to_owned();
    file.metadata.tick = tick;
    let bytes = file.encode().expect("encode the legacy save");
    let shared = SlotManager::for_appdata(root);
    std::fs::create_dir_all(shared.dir()).expect("shared saves directory");
    let path = shared.dir().join(format!("{slot}.gwesave"));
    std::fs::write(&path, &bytes).expect("write the legacy save");
    (path, bytes)
}

#[test]
fn inherited_legacy_save_is_listed_and_imported_after_the_own_version_is_deleted() {
    // Plan 70 S2, run A.
    let root = fake_level_root("s2-legacy-a");
    let root_text = root.to_string_lossy().to_string();
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root_text, Some("testlevel"));

    // The old client save `anchor` from tick 4 lies in the shared directory.
    set_weather(&cvars, "weather_legacy", "4");
    let (legacy_path, legacy_bytes) = stage_legacy_save(&mut store, &root, &cvars, "anchor", 4);

    // Before any own version the slot lists as one legacy entry with its
    // source marker.
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0].info.slot, "anchor");
    assert_eq!(views[0].info.source, SlotSource::Legacy);
    assert_eq!(views[0].info.path, legacy_path);
    assert_eq!(views[0].info.metadata.as_ref().unwrap().tick, 4);
    let label = slot_row_label(&views[0]);
    assert!(label.starts_with("[legacy] "), "{label}");
    assert!(label.contains("tick 4"), "{label}");
    assert!(slot_detail_text(&views[0]).contains("source: legacy shared save"));
    let listing = console_saves(&store, &[]).expect("saves list");
    assert!(listing.contains("[legacy] anchor"), "{listing}");

    // A new own version of the same name (revision 1 of this process).
    set_weather(&cvars, "weather_own", "7");
    let job = submit_save(&mut store, "anchor", &ins, SaveKind::Mandatory).expect("own save");
    job.wait(&store).expect("own save written");
    assert_eq!(
        std::fs::read(&legacy_path).unwrap(),
        legacy_bytes,
        "the inherited file is never touched by an own save"
    );
    // Both sources are listed as separate entries, own first.
    let views = list_save_views(&store).expect("views");
    let anchors: Vec<&SlotView> = views
        .iter()
        .filter(|view| view.info.slot == "anchor")
        .collect();
    assert_eq!(anchors.len(), 2, "{views:?}");
    assert_eq!(anchors[0].info.source, SlotSource::Own);
    assert_eq!(anchors[1].info.source, SlotSource::Legacy);
    assert_eq!(anchors[1].info.metadata.as_ref().unwrap().tick, 4);

    // Delete the own version (revision 2): the list shows the slot from tick 4
    // again, now as the legacy source.
    store.delete_slot("anchor").expect("delete own anchor");
    assert_eq!(
        std::fs::read(&legacy_path).unwrap(),
        legacy_bytes,
        "the old file stays byte-identical"
    );
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0].info.slot, "anchor");
    assert_eq!(views[0].info.source, SlotSource::Legacy);
    assert_eq!(views[0].info.metadata.as_ref().unwrap().tick, 4);

    // The default load reports the deletion of the own revision instead of
    // silently loading the inherited file.
    let mut t = targets(&cvars);
    let error = load_slot(&mut store, "anchor", &mut t).expect_err("deleted own revision");
    assert!(
        error.contains("the slot was deleted (revision 2)"),
        "{error}"
    );
    assert_eq!(
        weather(&cvars),
        ("weather_own".to_owned(), 7),
        "the live world was not replaced"
    );

    // The explicit legacy source imports the inherited save.
    let summary = load_slot_source(&mut store, "anchor", SlotSource::Legacy, &mut t)
        .expect("explicit legacy import");
    assert_eq!(summary.slot, "anchor");
    assert_eq!(weather(&cvars), ("weather_legacy".to_owned(), 4));
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    // The next process (a fresh store without a revision journal) loads tick 4
    // by the plain slot name.
    set_weather(&cvars, "weather_live", "1");
    let mut fresh = SaveStore::new(&root_text, Some("testlevel"));
    let summary = load_slot(&mut fresh, "anchor", &mut t).expect("next process loads tick 4");
    assert_eq!(summary.slot, "anchor");
    assert_eq!(weather(&cvars), ("weather_legacy".to_owned(), 4));
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    // A repeated delete without an explicit source is refused; the inherited
    // file stays intact.
    let error = fresh
        .delete_slot("anchor")
        .expect_err("a legacy-only delete needs the explicit source");
    assert!(error.contains("explicit source choice"), "{error}");
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);
    let error = console_saves(&fresh, &["delete".to_owned(), "anchor".to_owned()])
        .expect_err("`saves delete` without a source is refused");
    assert!(error.contains("explicit source choice"), "{error}");
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    // The explicit console source removes it.
    let out = console_saves(
        &fresh,
        &[
            "delete".to_owned(),
            "anchor".to_owned(),
            "legacy".to_owned(),
        ],
    )
    .expect("explicit legacy delete");
    assert!(out.contains("(legacy)"), "{out}");
    assert!(!legacy_path.exists());
    assert!(list_save_views(&fresh).expect("views").is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(windows)]
fn case_only_spellings_address_one_file_and_survive_a_restart() {
    // Plan 70 S2, run B on a case-insensitive file system.
    let root = fake_level_root("s2-case-b");
    let root_text = root.to_string_lossy().to_string();
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root_text, Some("testlevel"));

    // Written `casea` (revision 1), then deleted `casea` (revision 2).
    set_weather(&cvars, "weather_first", "1");
    let job = submit_save(&mut store, "casea", &ins, SaveKind::Mandatory).expect("write casea");
    job.wait(&store).expect("casea written");
    store.delete_slot("casea").expect("delete casea");
    let mut t = targets(&cvars);
    let error = load_slot(&mut store, "casea", &mut t).expect_err("the delete is reported");
    assert!(
        error.contains("the slot was deleted (revision 2)"),
        "{error}"
    );

    // `CaseA` is created as a new file; on Windows that is the same file name.
    set_weather(&cvars, "weather_second", "2");
    let job = submit_save(&mut store, "CaseA", &ins, SaveKind::Mandatory).expect("write CaseA");
    job.wait(&store).expect("CaseA written");

    // One physical file: the store resolves both spellings to the on-disk name.
    let resolved = store.resolve_slot("casea").expect("resolve casea");
    assert_eq!(resolved.key, "casea");
    assert_eq!(resolved.name, "CaseA");
    assert_eq!(resolved.source, SlotSource::Own);
    let resolved = store.resolve_slot("CASEA").expect("resolve CASEA");
    assert_eq!(resolved.key, "casea");
    assert_eq!(resolved.name, "CaseA");

    // `CaseA` is loadable in this process; the journal still reports the
    // delete under the other spelling.
    let summary = load_slot(&mut store, "CaseA", &mut t).expect("CaseA loads");
    assert_eq!(summary.slot, "CaseA");
    assert_eq!(weather(&cvars), ("weather_second".to_owned(), 2));
    let error = load_slot(&mut store, "casea", &mut t).expect_err("deleted spelling reported");
    assert!(
        error.contains("the slot was deleted (revision 2)"),
        "{error}"
    );

    // Restart: the fresh store has no journal and `casea` loads the same file.
    set_weather(&cvars, "weather_live", "0");
    let mut fresh = SaveStore::new(&root_text, Some("testlevel"));
    let summary = load_slot(&mut fresh, "casea", &mut t).expect("casea loads after restart");
    assert_eq!(summary.slot, "casea");
    assert_eq!(weather(&cvars), ("weather_second".to_owned(), 2));
    let views = list_save_views(&fresh).expect("views");
    assert_eq!(views.len(), 1, "one physical file is one entry: {views:?}");
    assert_eq!(views[0].info.slot, "CaseA");
    assert_eq!(views[0].info.source, SlotSource::Own);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn case_only_slot_conflicts_are_refused_before_any_write() {
    // Plan 70 S2: a name differing only in letter case from an existing own or
    // legacy slot file is detected before capture/encode/write; nothing is
    // lost and the exact spelling stays allowed.
    let root = fake_level_root("s2-case-conflict");
    let root_text = root.to_string_lossy().to_string();
    let cvars = cvars_app::new_registry();
    let ins = inputs(&cvars);
    let mut store = SaveStore::new(&root_text, Some("testlevel"));

    set_weather(&cvars, "weather_legacy", "4");
    let (legacy_path, legacy_bytes) = stage_legacy_save(&mut store, &root, &cvars, "Anchor", 4);
    let own_path = store.slot_manager().dir().join("anchor.gwesave");

    // Own `anchor` differs only in case from the legacy `Anchor`: refused
    // through the background writer and through the synchronous path.
    set_weather(&cvars, "weather_own", "7");
    let error = submit_save(&mut store, "anchor", &ins, SaveKind::Mandatory)
        .expect_err("case-only conflict with the legacy save");
    let message = error.to_string();
    assert!(
        message.contains("collides with existing slot 'Anchor'"),
        "{message}"
    );
    let error = save_to_slot(&mut store, "anchor", &ins)
        .expect_err("the synchronous path refuses the same conflict");
    assert!(
        error.contains("collides with existing slot 'Anchor'"),
        "{error}"
    );
    assert!(!own_path.exists(), "nothing was written into the own namespace");
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);
    assert_eq!(store.pending_saves(), 0, "no job was queued");

    // The exact spelling of the legacy save is allowed: the own version is
    // written beside the untouched legacy file.
    let job = submit_save(&mut store, "Anchor", &ins, SaveKind::Mandatory).expect("exact spelling");
    job.wait(&store).expect("own Anchor written");
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);
    let views = list_save_views(&store).expect("views");
    assert_eq!(views.len(), 2, "{views:?}");
    assert_eq!(views[0].info.source, SlotSource::Own);
    assert_eq!(views[1].info.source, SlotSource::Legacy);

    // A third spelling is refused again (own `Anchor` now exists).
    let error = submit_save(&mut store, "ANCHOR", &ins, SaveKind::Mandatory)
        .expect_err("case-only conflict with the own save");
    let message = error.to_string();
    assert!(
        message.contains("collides with existing slot 'Anchor'"),
        "{message}"
    );
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_previous_revision_offer_is_invalidated_by_a_source_change() {
    // Plan 70 S2: the "load the previous revision" offer remembers the source
    // it was made for and is dropped when the slot resolves to the other one.
    let root = fake_level_root("s2-offer-source");
    let root_text = root.to_string_lossy().to_string();
    let cvars = cvars_app::new_registry();
    let mut store = SaveStore::new(&root_text, Some("testlevel"));
    let (legacy_path, legacy_bytes) = stage_legacy_save(&mut store, &root, &cvars, "anchor", 4);
    let own_path = store.slot_manager().dir().join("anchor.gwesave");

    // Only the legacy save exists: an offer is made for the legacy source and
    // stays valid while the slot keeps resolving to it.
    assert_eq!(
        store.resolve_slot("anchor").expect("resolve").source,
        SlotSource::Legacy
    );
    store.offer_previous_version("anchor");
    assert!(store.take_previous_version_offer("anchor"));
    store.offer_previous_version("anchor");
    // An own version appears (another process wrote the client namespace): the
    // offer made for `Legacy` must not load the own file.
    std::fs::create_dir_all(store.slot_manager().dir()).expect("client directory");
    std::fs::write(&own_path, &legacy_bytes).expect("write own version");
    assert_eq!(
        store.resolve_slot("anchor").expect("resolve").source,
        SlotSource::Own
    );
    assert!(
        !store.take_previous_version_offer("anchor"),
        "a Legacy offer is dropped when Own resolves"
    );

    // The reverse: an offer made for `Own` is dropped when only the legacy
    // save remains.
    store.offer_previous_version("anchor");
    assert!(store.take_previous_version_offer("anchor"));
    store.offer_previous_version("anchor");
    std::fs::remove_file(&own_path).expect("remove own version");
    assert_eq!(
        store.resolve_slot("anchor").expect("resolve").source,
        SlotSource::Legacy
    );
    assert!(
        !store.take_previous_version_offer("anchor"),
        "an Own offer is dropped when Legacy resolves"
    );
    assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_bytes);

    // Offers are keyed by the canonical case-insensitive slot key.
    store.offer_previous_version("anchor");
    assert!(store.take_previous_version_offer("ANCHOR"));
    assert!(
        !store.take_previous_version_offer("anchor"),
        "the offer was taken once"
    );

    let _ = std::fs::remove_dir_all(&root);
}
