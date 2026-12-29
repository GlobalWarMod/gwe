use super::*;
use gwe_save::{SlotInfo, SlotSource};
use gwe_ui::{FontBook, TextShaper};

const FONT_BYTES: &[u8] = include_bytes!("../../../gwe-ui/tests/fixtures/DroidSans.ttf");

fn test_shaper() -> TextShaper {
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    TextShaper::new(book)
}

fn test_theme() -> Theme {
    let mut t = Theme::default();
    t.tokens.font_family = "DroidSans".to_string();
    t
}

fn view(slot: &str, valid: bool) -> SlotView {
    let meta = valid.then(|| gwe_save::SaveMetadata {
        slot: slot.to_owned(),
        display_name: slot.to_owned(),
        level: "factory".to_owned(),
        fingerprint: [1u8; 16],
        tick: 120,
        game_time_ms: 2000,
        hours: 2000.0 / 3_600_000.0,
        saved_at_ms: 1_700_000_000_000,
        engine_version: "0.1.0".to_owned(),
    });
    SlotView {
        info: SlotInfo {
            slot: slot.to_owned(),
            path: std::path::PathBuf::from(format!("appdata/saves/{slot}.gwesave")),
            size: 4425,
            metadata: meta,
            error: (!valid).then(|| "checksum mismatch".to_owned()),
            source: SlotSource::Own,
        },
        preview: None,
        pending: false,
        recovery_tick: None,
    }
}

/// A slot with an accepted, not yet finished write: its name is reserved.
fn pending_view(slot: &str) -> SlotView {
    SlotView {
        info: SlotInfo {
            slot: slot.to_owned(),
            path: std::path::PathBuf::from(format!("appdata/saves/{slot}.gwesave")),
            size: 0,
            metadata: None,
            error: None,
            source: SlotSource::Own,
        },
        preview: None,
        pending: true,
        recovery_tick: None,
    }
}

/// A slot that exists only as an inherited legacy save (plan 70 S2).
fn legacy_view(slot: &str) -> SlotView {
    let mut view = view(slot, true);
    view.info.source = SlotSource::Legacy;
    view.info.path = std::path::PathBuf::from(format!("appdata/saves/{slot}.gwesave"));
    view.info.metadata.as_mut().unwrap().tick = 4;
    view
}

fn app() -> SaveMenuApp {
    SaveMenuApp::from_theme(test_theme())
}

#[test]
fn open_builds_rows_and_draws_only_while_open() {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    assert!(!app.sync(vp, 1.0 / 60.0, &mut shaper));
    assert!(app.draw().vertices.is_empty());
    app.open_with(&[view("quick", true), view("broken", false)], "ready");
    assert!(app.is_open());
    let model = app.model();
    assert_eq!(model.rows.len(), 3);
    assert_eq!(model.rows[0].slot, "save1");
    assert!(!model.rows[0].existing);
    assert_eq!(model.rows[1].slot, "quick");
    assert!(model.rows[1].is_quick && model.rows[1].valid);
    assert_eq!(model.rows[2].slot, "broken");
    assert!(model.rows[2].existing && !model.rows[2].valid);
    assert_eq!(model.selected, 1, "first existing slot selected");
    assert!(app.sync(vp, 1.0 / 60.0, &mut shaper), "open sync builds");
    assert!(!app.draw().vertices.is_empty());
    assert!(app.draw().glyph_quads > 0);
    let rev = app.revision();
    assert!(!app.sync(vp, 1.0 / 60.0, &mut shaper), "steady state cached");
    assert_eq!(app.revision(), rev);
    app.close();
    assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
    assert!(app.draw().vertices.is_empty());
    assert!(!app.is_open());
    assert!(app.report_line().starts_with("save-menu:"));
}

#[test]
fn new_slot_name_skips_existing_slots() {
    let views = vec![view("save1", true), view("save3", true), view("quick", true)];
    assert_eq!(next_slot_name(&views), "save2");
    assert_eq!(next_slot_name(&[]), "save1");
    let all = vec![view("save1", true), view("save2", true)];
    assert_eq!(next_slot_name(&all), "save3");
}

#[test]
fn keyboard_selection_activation_and_confirmation() {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("quick", true), view("broken", false)], "ready");
    app.sync(vp, 1.0 / 60.0, &mut shaper);
    // Selection starts on quick; Enter loads it.
    assert_eq!(app.selected_slot().as_deref(), Some("quick"));
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Load("quick".to_owned()))
    );
    // Down to the invalid slot: Enter reports the error, no action.
    assert_eq!(app.handle_key(UiKey::Down, true, false), None);
    assert_eq!(app.selected_slot().as_deref(), Some("broken"));
    assert_eq!(app.handle_key(UiKey::Enter, true, false), None);
    assert!(app.model().status.contains("invalid"));
    assert!(app.selected_is_invalid());
    // Up to the new-save row (index 0): Enter returns Create("save1").
    assert_eq!(app.handle_key(UiKey::Up, true, false), None);
    assert_eq!(app.handle_key(UiKey::Up, true, false), None);
    assert_eq!(app.selected_slot().as_deref(), Some("save1"));
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Create("save1".to_owned()))
    );
    // Down through the list; Tab focus cycling is consumed without an action.
    assert_eq!(app.handle_key(UiKey::Down, true, false), None);
    assert_eq!(app.handle_key(UiKey::Down, true, false), None);
    assert_eq!(app.selected_slot().as_deref(), Some("broken"));
    assert_eq!(app.handle_key(UiKey::Up, true, false), None);
    assert_eq!(app.selected_slot().as_deref(), Some("quick"));
    assert_eq!(app.handle_key(UiKey::Tab, true, false), None);
    // Escape closes the menu.
    assert_eq!(app.handle_key(UiKey::Escape, true, false), None);
    assert!(!app.is_open());
    // Repeats of Enter are ignored while open.
    app.open_with(&[view("quick", true)], "ready");
    assert_eq!(app.handle_key(UiKey::Enter, true, true), None);
}

#[test]
fn delete_requires_confirmation_and_escape_cancels_it() {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("quick", true)], "ready");
    app.sync(vp, 1.0 / 60.0, &mut shaper);
    // First activation of Delete enters the confirmation state.
    let action = app.apply_button_action("delete");
    assert_eq!(action, None);
    assert_eq!(app.model().confirm_delete.as_deref(), Some("quick"));
    assert_eq!(app.stats().confirmations, 1);
    // Save / Load are ignored while confirming; Escape cancels.
    assert_eq!(app.apply_button_action("save"), None);
    assert_eq!(app.apply_button_action("load"), None);
    assert_eq!(app.handle_key(UiKey::Escape, true, false), None);
    assert_eq!(app.model().confirm_delete, None);
    assert_eq!(app.stats().cancelled, 1);
    assert!(app.is_open(), "Escape cancels the confirmation, not the menu");
    // Confirm again and confirm via Enter.
    assert_eq!(app.apply_button_action("delete"), None);
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Delete("quick".to_owned()))
    );
    assert_eq!(app.model().confirm_delete, None);
}

#[test]
fn refresh_keeps_the_selection_by_slot_name() {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("alpha", true), view("quick", true)], "ready");
    app.sync(vp, 1.0 / 60.0, &mut shaper);
    assert_eq!(app.selected_slot().as_deref(), Some("alpha"));
    app.handle_key(UiKey::Down, true, false);
    assert_eq!(app.selected_slot().as_deref(), Some("quick"));
    // A new slot appears before `quick`; selection follows the name.
    app.refresh(&[view("alpha", true), view("beta", true), view("quick", true)]);
    assert_eq!(app.selected_slot().as_deref(), Some("quick"));
    // The selected slot disappears: selection clamps to a valid row.
    app.refresh(&[view("alpha", true)]);
    assert_eq!(app.selected_slot().as_deref(), Some("alpha"));
    assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
    assert!(!app.draw().vertices.is_empty());
}

#[test]
fn pointer_click_selects_a_row_and_outside_click_closes() {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("quick", true), view("second", true)], "ready");
    app.sync(vp, 1.0 / 60.0, &mut shaper);
    // Panel is centred: 860x600 on a 1920x1080 viewport. The slot list starts
    // under the 16 dp padding + 28 dp header + 10 dp gap.
    let panel_x = (vp[0] - gwe_ui::save_menu::SAVE_PANEL_WIDTH) * 0.5;
    let panel_y = (vp[1] - gwe_ui::save_menu::SAVE_PANEL_HEIGHT) * 0.5;
    let list_y = panel_y + 16.0 + 28.0 + 10.0;
    let row_y = list_y + SaveMenuApp::row_height() * 2.5; // row 2 = "second"
    let x = panel_x + 60.0;
    app.send_event(vp, UiEvent::PointerMove { x, y: row_y });
    app.send_event(
        vp,
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
    );
    app.send_event(
        vp,
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
    );
    assert_eq!(app.selected_slot().as_deref(), Some("second"));
    assert!(app.is_open());
    assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
    // Outside click closes the menu.
    app.send_event(vp, UiEvent::PointerMove { x: 4.0, y: 4.0 });
    app.send_event(
        vp,
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
    );
    assert!(!app.is_open());
    assert_eq!(SaveMenuApp::invalid_mark(), "[invalid]");
}

#[test]
fn a_reserved_new_slot_name_is_not_handed_out_twice(/* plan 62 Q1 */) {
    // Two saves of the "new save" row before the first write landed used to
    // get the same name: the list only looked at the disk. A slot with an
    // accepted, unfinished write is listed as pending and reserves its name.
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("quick", true)], "ready");
    assert_eq!(app.model().rows[0].slot, "save1");
    // First save accepted: `save1` is now pending (no file on disk yet).
    app.refresh(&[pending_view("save1"), view("quick", true)]);
    assert_eq!(
        app.model().rows[0].slot,
        "save2",
        "the reserved name must not be offered again before the first write lands"
    );
    let pending_row = app
        .model()
        .rows
        .iter()
        .find(|row| row.slot == "save1")
        .expect("the pending slot is listed");
    assert!(pending_row.existing);
    assert!(!pending_row.valid, "a slot being written cannot be loaded");
    assert!(
        pending_row.label.contains("saving..."),
        "{}",
        pending_row.label
    );
    // The write failed: the reservation is released and the name is free again.
    app.refresh(&[view("quick", true)]);
    assert_eq!(app.model().rows[0].slot, "save1");
    // A pending slot that also has a file keeps its metadata row but cannot be
    // loaded until the write finishes.
    let mut pending_quick = view("quick", true);
    pending_quick.pending = true;
    app.refresh(&[pending_quick]);
    let row = app
        .model()
        .rows
        .iter()
        .find(|row| row.slot == "quick")
        .expect("quick row");
    assert!(!row.valid);
    assert!(row.label.contains("saving..."), "{}", row.label);
    assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
}

/// Tabs until `target` owns the keyboard focus (the panel is open and built).
fn focus_button(app: &mut SaveMenuApp, target: gwe_ui::NodeId) {
    for _ in 0..12 {
        if app.tree.focused() == Some(target) {
            return;
        }
        app.handle_key(UiKey::Tab, true, false);
    }
    assert_eq!(app.tree.focused(), Some(target), "Tab reached the button");
}

/// Key that activates the focused widget (`Enter` or `Space`).
const ACTIVATE_KEYS: [UiKey; 2] = [UiKey::Enter, UiKey::Space];

#[test]
fn a_focused_button_is_the_only_action_of_one_key_press(/* plan 75 M1 */) {
    // Reproduced the review scenario: with the focus on the Close button the
    // tree consumed Enter (`Click(close_button)`, no external command) and the
    // handler fell through to `activate_selected` — the panel closed and the
    // selected row was loaded / saved in the same key press.
    let vp = [1920.0, 1080.0];
    let mut shaper = test_shaper();
    for key in ACTIVATE_KEYS {
        // Close with a valid slot selected: close only, never Load.
        let mut app = app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.close_button);
        assert_eq!(
            app.handle_key(key, true, false),
            None,
            "{key:?} on Close must not load/save the selected row"
        );
        assert!(!app.is_open(), "the Close button closed the panel");
        assert_eq!(app.stats().closes, 1);

        // Close with the new-save row selected: close only, never Save.
        let mut app = self::app();
        app.open_with(&[], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        assert_eq!(app.selected_slot().as_deref(), Some("save1"));
        focus_button(&mut app, nodes.close_button);
        assert_eq!(app.handle_key(key, true, false), None);
        assert!(!app.is_open());
        assert_eq!(app.stats().closes, 1);

        // Save button: exactly one Save of the selected row.
        let mut app = self::app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.save_button);
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Save("quick".to_owned()))
        );
        assert!(app.is_open(), "Save keeps the panel open");
        assert_eq!(app.stats().closes, 0);

        // Load button on a valid slot: exactly one Load.
        let mut app = self::app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.load_button);
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Load("quick".to_owned()))
        );
        assert!(app.is_open());
        assert_eq!(app.stats().closes, 0);

        // Load button with the new-save row selected: the refused Load must
        // not fall through to Save of the same row.
        let mut app = self::app();
        app.open_with(&[], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.load_button);
        assert_eq!(app.handle_key(key, true, false), None);
        assert!(app.is_open(), "a refused Load never turns into a Save");
        assert!(
            app.model().status.contains("new save"),
            "{}",
            app.model().status
        );

        // Delete button: the first press asks for confirmation only.
        let mut app = self::app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.delete_button);
        assert_eq!(app.handle_key(key, true, false), None);
        assert_eq!(app.model().confirm_delete.as_deref(), Some("quick"));
        assert!(app.is_open());

        // Delete button in confirmation state: one Delete, no extra action.
        let mut app = self::app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        focus_button(&mut app, nodes.delete_button);
        assert_eq!(app.handle_key(key, true, false), None);
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Delete("quick".to_owned()))
        );
        assert!(app.is_open());
        assert_eq!(app.model().confirm_delete, None);
    }
    }

#[test]
fn without_button_focus_enter_and_space_activate_the_row_once(/* plan 75 M1 */) {
    let vp = [1920.0, 1080.0];
    let mut shaper = test_shaper();
    for key in ACTIVATE_KEYS {
        // No focus at all: one Load of the selected valid slot.
        let mut app = app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        assert_eq!(app.tree.focused(), None);
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Load("quick".to_owned()))
        );
        // Auto-repeat of the same key adds nothing.
        assert_eq!(app.handle_key(key, true, true), None);

        // Focus on the slot list (first Tab): Enter/Space still activate the
        // selected row once (the list row activation is the same command).
        let mut app = self::app();
        app.open_with(&[view("quick", true)], "ready");
        app.sync(vp, 0.0, &mut shaper);
        let nodes = app.nodes.clone().expect("menu built");
        app.handle_key(UiKey::Tab, true, false);
        assert_eq!(app.tree.focused(), Some(nodes.list), "Tab focuses the list");
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Load("quick".to_owned()))
        );

        // The new-save row: one Save of the reserved name.
        let mut app = self::app();
        app.open_with(&[], "ready");
        app.sync(vp, 0.0, &mut shaper);
        assert_eq!(
            app.handle_key(key, true, false),
            Some(SaveMenuAction::Create("save1".to_owned()))
        );
    }
}

#[test]
fn a_mouse_click_on_a_button_does_not_activate_the_row(/* plan 75 M1 */) {
    let vp = [1920.0, 1080.0];
    let mut shaper = test_shaper();
    // Close button clicked with a valid slot selected: close only.
    let mut app = app();
    app.open_with(&[view("quick", true)], "ready");
    app.sync(vp, 0.0, &mut shaper);
    let nodes = app.nodes.clone().expect("menu built");
    let rect = app.layout.as_ref().expect("layout").rect(nodes.close_button);
    let action = app.click_point(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    assert_eq!(action, None, "Close must not load or save the selected row");
    assert!(!app.is_open());
    assert_eq!(app.stats().closes, 1);

    // Load button clicked with the new-save row selected: refused, no Save.
    let mut app = self::app();
    app.open_with(&[], "ready");
    app.sync(vp, 0.0, &mut shaper);
    let nodes = app.nodes.clone().expect("menu built");
    let rect = app.layout.as_ref().expect("layout").rect(nodes.load_button);
    let action = app.click_point(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    assert_eq!(action, None, "Load on the new-save row must not Save");
    assert!(app.is_open());
    assert!(
        app.model().status.contains("new save"),
        "{}",
        app.model().status
    );
}

#[test]
fn new_slot_names_are_reserved_case_insensitively_on_windows(/* plan 75 M2 */) {
    // Windows file names ignore case: a `Save1.gwesave` file is the same file
    // as `save1.gwesave`, so the new-save row must not offer `save1`.
    assert_eq!(next_slot_name(&[view("Save1", true)]), "save2");
    assert_eq!(next_slot_name(&[view("SAVE1", true)]), "save2");
    assert_eq!(
        next_slot_name(&[view("save1", true), view("Save10", true)]),
        "save2"
    );
    // A pending write reserves its name in any spelling too.
    assert_eq!(
        next_slot_name(&[view("save1", true), pending_view("SAVE2")]),
        "save3"
    );
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    app.open_with(&[view("Save1", true)], "ready");
    assert_eq!(app.model().rows[0].slot, "save2");
    app.sync(vp, 0.0, &mut shaper);
    // Up to the new-save row: Enter saves the reserved `save2`, not `save1`.
    app.handle_key(UiKey::Up, true, false);
    assert_eq!(app.selected_slot().as_deref(), Some("save2"));
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Create("save2".to_owned()))
    );
}

#[test]
fn a_legacy_row_loads_and_deletes_only_through_its_explicit_source(/* plan 70 S2 */) {
    let mut app = app();
    let mut shaper = test_shaper();
    let vp = [1920.0, 1080.0];
    // The same slot name from both sources: own first, then the inherited
    // legacy save as its own row with the source marker.
    app.open_with(&[view("anchor", true), legacy_view("anchor")], "ready");
    app.sync(vp, 1.0 / 60.0, &mut shaper);
    assert_eq!(app.model().rows.len(), 3, "new-save row + own + legacy");
    assert!(
        !app.model().rows[1].label.starts_with("[legacy] "),
        "{}",
        app.model().rows[1].label
    );
    // The own row is selected first: Enter loads it as before.
    assert_eq!(app.selected_slot().as_deref(), Some("anchor"));
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Load("anchor".to_owned()))
    );
    // Down reaches the legacy row: Enter imports it from the explicit source.
    assert_eq!(app.handle_key(UiKey::Down, true, false), None);
    assert_eq!(app.selected_slot().as_deref(), Some("anchor"));
    assert!(app.model().rows[2].label.starts_with("[legacy] "), "{}", app.model().rows[2].label);
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::LoadSource {
            slot: "anchor".to_owned(),
            source: SlotSource::Legacy,
        })
    );
    assert_eq!(app.apply_button_action("save"), None, "legacy cannot replace own");
    // Delete needs confirmation; the confirmed action carries the legacy
    // source of the selected row.
    assert_eq!(app.apply_button_action("delete"), None);
    assert_eq!(app.model().confirm_delete.as_deref(), Some("anchor"));
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::DeleteSource {
            slot: "anchor".to_owned(),
            source: SlotSource::Legacy,
        })
    );
    assert_eq!(app.model().confirm_delete, None);
    // A refresh that removes the confirmed legacy row (the own row of the same
    // name stays) drops the confirmation instead of deleting another source.
    assert_eq!(app.apply_button_action("delete"), None);
    assert_eq!(app.model().confirm_delete.as_deref(), Some("anchor"));
    app.refresh(&[view("anchor", true)]);
    assert_eq!(app.model().confirm_delete, None);
    // The own row is selected again by the slot name; it deletes without a
    // source.
    assert_eq!(app.model().selected, 1);
    assert_eq!(app.selected_slot().as_deref(), Some("anchor"));
    assert_eq!(app.apply_button_action("delete"), None);
    assert_eq!(
        app.handle_key(UiKey::Enter, true, false),
        Some(SaveMenuAction::Delete("anchor".to_owned()))
    );
}

#[test]
fn focus_loss_breaks_a_pending_save_menu_click() {
    let mut panel = app();
    let mut shaper = test_shaper();
    let vp = [1920., 1080.];
    panel.open_with(&[view("quick", true)], "ready");
    panel.sync(vp, 1.0 / 60.0, &mut shaper);
    let load = panel.nodes.as_ref().unwrap().load_button;
    let [x, y] = panel.layout.as_ref().unwrap().rect(load).center();
    let button = PointerButton::Left;
    for event in [
        UiEvent::PointerMove {x, y}, UiEvent::PointerDown {button},
        UiEvent::FocusLost, UiEvent::PointerMove {x, y}, UiEvent::PointerUp {button},
    ] {
        assert_eq!(panel.send_event(vp, event), None);
    }
    assert_eq!(panel.tree.focused(), None);
    assert_eq!(panel.click_point(x,y), Some(SaveMenuAction::Load("quick".into())));
}

#[test]
fn pending_slot_scan_blocks_file_actions_but_allows_close() {
    let mut menu = SaveMenuApp::from_theme(test_theme());
    menu.open_with(&[], "reading");
    menu.request_scan(true);
    assert!(menu.activate_selected().is_none());
    menu.close();
    menu.open_with(&[view("save1", true)], "ready");
    assert_eq!(menu.request_load(), Some(SaveMenuAction::Load("save1".into())));
    menu.request_scan(false);
    assert!(menu.request_save().is_none());
    assert!(menu.request_load().is_none());
    assert!(menu.request_delete().is_none());
    menu.request_close();
    assert!(!menu.is_open());
}

#[test]
fn resize_before_redraw_retains_focus_and_updates_hit_layout() {
    let mut menu = app();
    let mut shaper = test_shaper();
    menu.open_with(&[view("quick", true)], "ready");
    menu.sync([1920., 1080.], 0.0, &mut shaper);
    let close = menu.nodes.clone().unwrap().close_button;
    focus_button(&mut menu, close);
    let builds = menu.stats().rebuilds;
    let vp = [1280., 720.];
    menu.send_event(vp, UiEvent::PointerMove { x: 1., y: 1. });
    assert!(menu.sync(vp, 0.0, &mut shaper));
    assert_eq!(menu.layout.as_ref().unwrap().scale.viewport, vp);
    menu.set_user_scale(1.25);
    assert!(menu.sync(vp, 0.0, &mut shaper));
    assert_eq!(menu.layout.as_ref().unwrap().scale.user_scale, 1.25);
    assert_eq!(menu.stats().rebuilds, builds);
    assert_eq!(menu.tree.focused(), Some(close));
    assert!(!menu.sync(vp, 0.0, &mut shaper));
    menu.handle_key(UiKey::Enter, true, false);
    assert!(!menu.is_open());
}

#[test]
fn localized_delete_modal_keeps_keyboard_cancel_across_rebuild() {
    let mut shaper = test_shaper();
    for (lang, cancel) in [
        ("eng", "Cancel"), ("rus", "Отмена"), ("deu", "Abbrechen"), ("fra", "Annuler"),
    ] {
        let mut table = gwe_ui_xray::StringTable::empty(lang);
        table.insert("ui_mm_cancel", cancel);
        let mut app = app();
        app.strings = Some(std::sync::Arc::new(table));
        app.open_with(&[view("quick", true)], "ready");
        let vp = [1280., 720.];
        app.sync(vp, 0., &mut shaper);
        assert_eq!(app.request_delete(), None);
        app.handle_key(UiKey::BackTab, true, false);
        app.sync(vp, 0., &mut shaper);
        let nodes = app.nodes.clone().unwrap();
        assert_eq!(app.tree.node(nodes.close_button).text(), Some(cancel));
        assert_eq!(app.tree.node(nodes.delete_button).text(), Some("Confirm"));
        assert_eq!(app.tree.focused(), Some(nodes.close_button));
        app.handle_key(UiKey::Right, true, false);
        assert_eq!(app.tree.focused(), Some(nodes.delete_button));
        app.handle_key(UiKey::Tab, true, false);
        assert_eq!(app.handle_key(UiKey::Enter, true, false), None);
        assert!(app.model().confirm_delete.is_none());
        assert!(app.is_open());
    }
}

#[test]
fn localized_slot_prompt_keeps_cancel_focus_on_monitor_change() {
    let mut table = gwe_ui_xray::StringTable::empty("deu");
    for (key, label) in [
        ("ui_mm_save_game", "Speichern"),
        ("ui_mm_load_game", "Laden"),
        ("ui_mm_load", "Fortsetzen"),
        ("ui_mm_delete", "Löschen"),
        ("ui_mm_delete_existing_file_q", "Datei löschen?"),
        ("gw_evo_ui_confirm", "Bestätigen"),
        ("ui_mm_cancel", "Abbrechen"),
    ] {
        table.insert(key, label);
    }
    let mut menu = app();
    let mut shaper = test_shaper();
    menu.strings = Some(std::sync::Arc::new(table));
    menu.open_with(&[view("quick", true)], "ready");
    let vp = [1920., 1080.];
    menu.sync(vp, 0., &mut shaper);
    let nodes = menu.nodes.clone().unwrap();
    assert_eq!(menu.tree.node(nodes.load_button).text(), Some("Laden"));
    assert!(menu.model.rows[0].detail.contains("Speichern"));
    menu.request_delete();
    menu.sync(vp, 0., &mut shaper);
    menu.handle_key(UiKey::Tab, true, false);
    let nodes = menu.nodes.clone().unwrap();
    let builds = menu.stats().rebuilds;
    for (viewport, dpi) in [(vp, 1.5), ([2880., 1620.], 1.5), (vp, 1.)] {
        menu.set_user_scale(crate::ui_lua_app::monitor_scale(viewport, 1., dpi));
        menu.sync(viewport, 0., &mut shaper);
        assert_eq!(menu.stats().rebuilds, builds);
        assert_eq!(menu.layout.as_ref().unwrap().scale.viewport, viewport);
        assert_eq!(menu.tree.focused(), Some(nodes.close_button));
        assert!(menu.tree.node(nodes.detail).text().unwrap().contains("Datei löschen?"));
        assert_eq!(menu.tree.node(nodes.status).text(), Some("Bestätigen — quick"));
    }
    assert_eq!(menu.handle_key(UiKey::Enter, true, false), None);
    assert_eq!(menu.model.status, "Löschen — Abbrechen");
    assert!(menu.is_open());
}

#[test]
fn localized_slot_metadata_preserves_payload_and_recovery() {
    for (lang, level, failed) in [
        ("ger", "Gebiet", "Laden fehlgeschlagen"),
        ("pol", "Lokacja", "Nie udało się wczytać"),
        ("rus", "Локация", "Не удалось загрузить"),
    ] {
        let table = gwe_ui_xray::StringTable::empty(lang);
        let (_, detail) = locale::row(Some(&table), &view("quick", true));
        assert!(detail.contains(level));
        assert!(detail.contains("factory"));
        let mut damaged = view("quick", false);
        damaged.recovery_tick = Some(417);
        let (label, _) = locale::row(Some(&table), &damaged);
        assert!(label.contains("417"));
        assert_eq!(locale::status(Some(&table), "Load failed: 'Saving slot'".into()),
            format!("{failed}: 'Saving slot'"));
    }
}

#[test]
#[ignore = "requires GWE_TEST_ROOT with eng/rus/ger/pol game catalogs"]
fn real_save_menu_catalogs() {
    let root = std::path::PathBuf::from(std::env::var_os("GWE_TEST_ROOT").unwrap());
    for lang in ["eng", "rus", "ger", "pol"] {
        let table = gwe_ui_xray::StringTable::load_ui(&root, lang);
        eprintln!("{lang}: {} files, {} entries, {} fallback, {} warnings",
            table.files_loaded, table.len(), table.fallback_added, table.warnings.len());
        assert!(table.files_loaded > 0);
        for id in ["ui_mm_save_game", "ui_mm_load_game", "ui_mm_save", "ui_mm_delete",
            "ui_mm_cancel", "gw_evo_ui_close", "gw_evo_ui_confirm", "ui_mm_delete_existing_file_q"] {
            assert!(table.resolve(id).is_some_and(|s| !s.trim().is_empty()), "{lang} {id}");
        }
        let mut menu = app();
        menu.strings = Some(std::sync::Arc::new(table));
        menu.open_with(&[view("quick", true)], "ready");
        menu.sync([1920., 1080.], 0., &mut test_shaper());
        let nodes = menu.nodes.as_ref().unwrap();
        assert_eq!(menu.tree.node(nodes.load_button).text(),
            menu.strings.as_ref().unwrap().resolve("ui_mm_load_game"));
    }
}
