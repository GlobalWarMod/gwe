//! Integration tests for the `gwe.ui` form-field bindings (`EditBox`,
//! `ComboBox`, `ProgressBar`).
//!
//! Coverage:
//! * creation of all three node kinds from Lua with props and defaults;
//! * runtime setters/getters (`gwe.ui.set_edit_text`, `gwe.ui.set_progress`,
//!   ...) and the screen-handle shortcuts;
//! * widget-event callbacks (`on_change`/`on_submit`/`on_cancel` for an edit
//!   box, `on_select`/`on_open` for a combo box) driven through
//!   `UiEvent::Text` / `UiEvent::Key` / pointer input;
//! * progress clamping, 0-based `selected` convention, `fill` colour;
//! * manual `gwe.ui.on` registration for the new callback kinds and errors;
//! * regression: an existing button node + `on_click` keep working.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{GweCommand, LuaApi, LuaApiConfig, ScriptValue, UiActionResult};
use gwe_ui::{
    Color, FontBook, NodeKind, PointerButton, TextInput, TextShaper, UiEvent, UiKey, UiLayout,
    EDITBOX_BLINK_PERIOD,
};

const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Temporary VFS root with `gamedata/` and automatic cleanup.
struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-ui-fields-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn write_script(&self, virtual_path: &str, source: &str) {
        let path = self.root.join("gamedata").join(virtual_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, source).unwrap();
    }

    fn open(&self) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new()).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn shaper() -> TextShaper {
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    TextShaper::new(book)
}

fn layout_of(api: &LuaApi, screen: &str, viewport: [f32; 2], shaper: &mut TextShaper) -> UiLayout {
    api.ui()
        .layout(screen, viewport, 1.0, shaper)
        .expect("layout")
}

fn merge(dst: &mut UiActionResult, src: UiActionResult) {
    dst.actions.extend(src.actions);
    dst.callbacks += src.callbacks;
    dst.callback_errors += src.callback_errors;
    dst.consumed |= src.consumed;
}

/// Pointer move + left down + left up at `point`, merging all results.
fn click_at(api: &LuaApi, screen: &str, point: [f32; 2]) -> UiActionResult {
    let ui = api.ui();
    let mut result = UiActionResult::default();
    merge(
        &mut result,
        ui.send_event(
            screen,
            UiEvent::PointerMove {
                x: point[0],
                y: point[1],
            },
        )
        .expect("pointer move"),
    );
    merge(
        &mut result,
        ui.send_event(
            screen,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        )
        .expect("pointer down"),
    );
    merge(
        &mut result,
        ui.send_event(
            screen,
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        )
        .expect("pointer up"),
    );
    result
}

fn eval_bool(api: &LuaApi, source: &str) -> bool {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_bool()
        .unwrap_or_else(|| panic!("eval `{source}`: expected boolean"))
}

fn eval_f64(api: &LuaApi, source: &str) -> f64 {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_f64()
        .unwrap_or_else(|| panic!("eval `{source}`: expected number"))
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}`: expected string"))
        .to_owned()
}

fn eval_nil(api: &LuaApi, source: &str) -> bool {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        == ScriptValue::Nil
}

const FIELDS_SCRIPT: &str = r##"
local mod = {
    edit_changes = 0,
    last_text = "",
    submitted = "",
    cancels = 0,
    combo_index = -1,
    opens = 0,
    closes = 0,
    clicks = 0,
}

local handle = gwe.ui.screen("fields", function(v)
    v:view({
        direction = "column",
        gap = 8,
        padding = 12,
        width = "100%",
        height = "100%",
        background = "#101418",
    }, function(root)
        root:text({ id = "status_text", text = "idle", font_size = 16 })

        root:edit_box({
            id = "name_edit",
            text = "hero",
            placeholder = "enter name",
            max_chars = 10,
            allowed = "abcdefghijklmnopqrstuvwxyz",
            blink_period = 0.5,
            width = 240,
            height = 32,
            on_change = function(screen, id, text)
                mod.edit_changes = mod.edit_changes + 1
                mod.last_text = text
                gwe.command("log", "edit " .. text)
            end,
            on_submit = function(screen, id, text)
                mod.submitted = text
                gwe.command("log", "submit " .. text)
            end,
            on_cancel = function(screen, id)
                mod.cancels = mod.cancels + 1
                gwe.command("log", "cancel " .. id)
            end,
        })

        root:edit_box({ id = "bare_edit", width = 200, height = 28 })

        root:combo_box({ id = "empty_combo", width = 200, height = 24 })

        root:progress_bar({
            id = "load_bar",
            min = 0,
            max = 200,
            value = 50,
            thickness = 12,
            label = "loading",
            fill = "#ff8800",
            width = 200,
            height = 12,
        })

        root:progress_bar({ id = "frac_bar", value = 1.5, width = 100, height = 8 })

        root:button("Go", {
            id = "go_button",
            width = 100,
            height = 28,
            on_click = function(screen, id)
                mod.clicks = mod.clicks + 1
                gwe.ui.set_text(screen, "status_text", "go " .. mod.clicks)
            end,
        })

        -- The combo box is the last child so its popup does not overlap any
        -- sibling (pointer hit-testing prefers later nodes).
        root:combo_box({
            id = "mode_combo",
            items = { "Easy", "Normal", "Hard" },
            selected = 1,
            row_height = 24,
            max_visible_rows = 2,
            font_size = 16,
            width = 240,
            height = 24,
            on_select = function(screen, id, index)
                mod.combo_index = index
                gwe.command("log", "select " .. tostring(index))
            end,
            on_open = function(screen, id, open)
                if open then
                    mod.opens = mod.opens + 1
                else
                    mod.closes = mod.closes + 1
                end
                gwe.command("log", "open " .. tostring(open))
            end,
        })
    end)
end)

mod.handle = handle
return mod
"##;

fn load_fields(tag: &str) -> (TempVfs, LuaApi) {
    let vfs = TempVfs::new(tag);
    vfs.write_script("scripts/fields_mod/main.lua", FIELDS_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("fields_mod", "scripts/fields_mod/main.lua")
        .unwrap();
    (vfs, api)
}

#[test]
fn form_fields_creation_props_and_defaults() {
    let (_vfs, api) = load_fields("create");
    let ui = api.ui();
    let tree = ui.tree("fields").unwrap();

    // ---- EditBox: props -------------------------------------------------
    let name = ui.node_id("fields", "name_edit").unwrap();
    assert!(matches!(tree.node(name).kind, NodeKind::EditBox(_)));
    let edit = tree.node(name).edit_box().expect("edit box data");
    assert_eq!(edit.text, "hero");
    assert_eq!(edit.placeholder, "enter name");
    assert_eq!(edit.max_chars, 10);
    assert_eq!(edit.allowed.as_deref(), Some("abcdefghijklmnopqrstuvwxyz"));
    assert!((edit.blink_period - 0.5).abs() <= f32::EPSILON);
    assert_eq!(edit.cursor, 4, "caret starts at the end of the initial text");

    // ---- EditBox: defaults ---------------------------------------------
    let bare = ui.node_id("fields", "bare_edit").unwrap();
    let bare_edit = tree.node(bare).edit_box().expect("bare edit box data");
    assert_eq!(bare_edit.text, "");
    assert_eq!(bare_edit.placeholder, "");
    assert_eq!(bare_edit.max_chars, 0);
    assert_eq!(bare_edit.allowed, None);
    assert_eq!(bare_edit.blink_period, EDITBOX_BLINK_PERIOD);
    assert_eq!(bare_edit.cursor, 0);

    // ---- ComboBox: props ------------------------------------------------
    let combo = ui.node_id("fields", "mode_combo").unwrap();
    assert!(matches!(tree.node(combo).kind, NodeKind::ComboBox(_)));
    let data = tree.node(combo).combo_box().expect("combo box data");
    assert_eq!(data.items, vec!["Easy", "Normal", "Hard"]);
    assert_eq!(data.selected, Some(1), "`selected` is a 0-based item index");
    assert!((data.row_height - 24.0).abs() <= f32::EPSILON);
    assert_eq!(data.max_visible_rows, 2);
    assert!((data.font_size - 16.0).abs() <= f32::EPSILON);
    assert!(!data.open);
    assert_eq!(data.visible_count(), 2);
    assert_eq!(data.selected_text(), Some("Normal"));
    assert_eq!(tree.combo_selected(combo), Some(1));
    assert_eq!(tree.combo_selected_text(combo), Some("Normal"));
    assert_eq!(tree.combo_open(combo), Some(false));

    // ---- ComboBox: defaults ---------------------------------------------
    let empty = ui.node_id("fields", "empty_combo").unwrap();
    let empty_data = tree.node(empty).combo_box().expect("empty combo box data");
    assert!(empty_data.items.is_empty());
    assert_eq!(empty_data.selected, None);
    assert!((empty_data.row_height - 28.0).abs() <= f32::EPSILON);
    assert_eq!(empty_data.max_visible_rows, 8);
    assert!((empty_data.font_size - 14.0).abs() <= f32::EPSILON);
    assert_eq!(empty_data.visible_count(), 0);

    // ---- ProgressBar: props ---------------------------------------------
    let bar = ui.node_id("fields", "load_bar").unwrap();
    assert!(matches!(tree.node(bar).kind, NodeKind::ProgressBar(_)));
    let progress = tree.node(bar).progress_bar().expect("progress bar data");
    assert!((progress.min - 0.0).abs() <= f32::EPSILON);
    assert!((progress.max - 200.0).abs() <= f32::EPSILON);
    assert!((progress.value - 50.0).abs() <= f32::EPSILON);
    assert!((progress.thickness - 12.0).abs() <= f32::EPSILON);
    assert_eq!(progress.label, "loading");
    assert_eq!(progress.fill, Some(Color::from_rgb8(0xff, 0x88, 0x00)));
    assert!((progress.fraction() - 0.25).abs() <= 1e-6);
    assert!((progress.percent() - 25.0).abs() <= 1e-4);
    assert_eq!(tree.progress(bar), Some(50.0));

    // ---- ProgressBar: defaults and clamping ------------------------------
    // No `min`/`max` → range `0..=1`; `value = 1.5` is clamped to the range.
    let frac = ui.node_id("fields", "frac_bar").unwrap();
    let frac_data = tree.node(frac).progress_bar().expect("fraction bar data");
    assert!((frac_data.min - 0.0).abs() <= f32::EPSILON);
    assert!((frac_data.max - 1.0).abs() <= f32::EPSILON);
    assert!((frac_data.value - 1.0).abs() <= f32::EPSILON);
    assert!((frac_data.thickness - 8.0).abs() <= f32::EPSILON);
    assert_eq!(frac_data.label, "");
    assert_eq!(frac_data.fill, None);
    assert!((frac_data.percent() - 100.0).abs() <= 1e-4);

    // Nodes still lay out and draw (draw list builds without panicking).
    let mut shaper = shaper();
    let _draw = api
        .ui()
        .draw_list("fields", [1920.0, 1080.0], 1.0, &mut shaper)
        .expect("draw list");
}

#[test]
fn form_fields_setters_and_getters_roundtrip() {
    let (_vfs, api) = load_fields("setters");
    let ui = api.ui();

    // ---- EditBox ---------------------------------------------------------
    // `max_chars = 10` truncates `set_edit_text`; the returned flag is `true`
    // only when the text actually changed.
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_edit_text('fields', 'name_edit', 'abcdefghijklmno')"
    ));
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_edit_text('fields', 'name_edit')"),
        "abcdefghij"
    );
    assert!(eval_eq_tree_text(&api, "fields", "name_edit", "abcdefghij"));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_edit_text('fields', 'name_edit', 'abcdefghij')"
    ));
    // The caret stays where it was, clamped into the new text (byte offset 4).
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_edit_cursor('fields', 'name_edit')"),
        4.0
    );
    // `UiTree::set_edit_cursor` returns `true` exactly when the caret moved
    // (clamped/snapped into the text); repeating the same offset is a no-op.
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_edit_cursor('fields', 'name_edit', 6)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_edit_cursor('fields', 'name_edit')"),
        6.0
    );
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_edit_cursor('fields', 'name_edit', 6)"
    ));
    // An out-of-range caret is clamped to the text length (byte offset 10).
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_edit_cursor('fields', 'name_edit', 999)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_edit_cursor('fields', 'name_edit')"),
        10.0
    );

    // `edit_insert` inserts at the caret through `allowed`/`max_chars`.
    assert!(!eval_bool(
        &api,
        "return gwe.ui.edit_insert('fields', 'name_edit', 'ZZ')"
    ));
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_edit_text('fields', 'name_edit')"),
        "abcdefghij",
        "characters outside `allowed` are rejected"
    );
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_edit_text('fields', 'name_edit', '')"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_edit_cursor('fields', 'name_edit')"),
        0.0
    );
    assert!(eval_bool(
        &api,
        "return gwe.ui.edit_insert('fields', 'name_edit', 'lua')"
    ));
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_edit_text('fields', 'name_edit')"),
        "lua"
    );
    // Lua setters never invoke callbacks (`on_change` stays silent).
    assert_eq!(eval_f64(&api, "return fields_mod.edit_changes"), 0.0);
    assert!(api.take_commands().is_empty());

    // `get_text` keeps its old meaning (text/button/checkbox/tooltip only).
    assert!(eval_nil(&api, "return gwe.ui.get_text('fields', 'name_edit')"));
    // Wrong node kind / missing node / missing screen → `false`, no error.
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_edit_text('fields', 'load_bar', 'x')"
    ));
    assert!(eval_nil(
        &api,
        "return gwe.ui.get_edit_text('fields', 'missing')"
    ));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_edit_text('no_screen', 'name_edit', 'x')"
    ));

    // ---- ComboBox --------------------------------------------------------
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_items('fields', 'mode_combo', { 'One', 'Two' })"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_combo_selected('fields', 'mode_combo')"),
        1.0
    );
    assert_eq!(
        eval_str(
            &api,
            "return gwe.ui.get_combo_selected_text('fields', 'mode_combo')"
        ),
        "Two"
    );
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_combo_items('fields', 'mode_combo', { 'One', 'Two' })"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_selected('fields', 'mode_combo', 0)"
    ));
    assert_eq!(
        eval_str(
            &api,
            "return gwe.ui.get_combo_selected_text('fields', 'mode_combo')"
        ),
        "One"
    );
    // Out of range clears the selection; `nil` keeps it cleared.
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_selected('fields', 'mode_combo', 9)"
    ));
    assert!(eval_nil(
        &api,
        "return gwe.ui.get_combo_selected('fields', 'mode_combo')"
    ));
    assert!(eval_nil(
        &api,
        "return gwe.ui.get_combo_selected_text('fields', 'mode_combo')"
    ));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_combo_selected('fields', 'mode_combo', nil)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_selected('fields', 'mode_combo', 1)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_open('fields', 'mode_combo', true)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.get_combo_open('fields', 'mode_combo')"
    ));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_combo_open('fields', 'mode_combo', true)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_combo_open('fields', 'mode_combo', false)"
    ));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.get_combo_open('fields', 'mode_combo')"
    ));
    // A negative index is a type error, not a silent clear.
    assert!(api
        .eval("return gwe.ui.set_combo_selected('fields', 'mode_combo', -1)")
        .is_err());

    // ---- ProgressBar -----------------------------------------------------
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_progress('fields', 'load_bar', 999)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_progress('fields', 'load_bar')"),
        200.0,
        "values above `max` are clamped"
    );
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_progress('fields', 'load_bar', -5)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_progress('fields', 'load_bar')"),
        0.0
    );
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_progress('fields', 'load_bar', 0)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_progress('fields', 'frac_bar', 0.25)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_progress('fields', 'frac_bar')"),
        0.25
    );
    assert!(eval_nil(
        &api,
        "return gwe.ui.get_progress('fields', 'name_edit')"
    ));
    assert!(!eval_bool(
        &api,
        "return gwe.ui.set_progress('fields', 'name_edit', 1)"
    ));

    // ---- Screen handle shortcuts ----------------------------------------
    assert!(eval_bool(
        &api,
        "return fields_mod.handle:set_edit_text('name_edit', 'эди')"
    ));
    // `get_edit_text` / `get_edit_cursor` on the handle: the caret is a byte
    // offset: the old caret (3) fell inside the second Cyrillic character, so
    // it snapped down to the char boundary (2).
    assert_eq!(
        eval_str(&api, "return fields_mod.handle:get_edit_text('name_edit')"),
        "эди"
    );
    assert_eq!(
        eval_f64(&api, "return fields_mod.handle:get_edit_cursor('name_edit')"),
        2.0
    );
    assert!(eval_bool(
        &api,
        "return fields_mod.handle:set_progress('load_bar', 150)"
    ));
    assert_eq!(
        eval_f64(&api, "return fields_mod.handle:get_progress('load_bar')"),
        150.0
    );
    assert!(eval_bool(
        &api,
        "return fields_mod.handle:set_combo_open('mode_combo', true)"
    ));
    assert!(eval_bool(
        &api,
        "return fields_mod.handle:get_combo_open('mode_combo')"
    ));

    // Tree reflects the Lua-side state.
    let bar = ui.node_id("fields", "load_bar").unwrap();
    assert_eq!(ui.tree("fields").unwrap().progress(bar), Some(150.0));
}

/// Helper: compares the tree text of an edit box against `expected`.
fn eval_eq_tree_text(api: &LuaApi, screen: &str, node: &str, expected: &str) -> bool {
    let ui = api.ui();
    let id = ui.node_id(screen, node).unwrap();
    let tree = ui.tree(screen).unwrap();
    tree.edit_text(id) == Some(expected)
}

#[test]
fn form_fields_events_drive_lua_callbacks() {
    let (_vfs, api) = load_fields("events");
    let ui = api.ui();
    let mut shaper = shaper();
    let layout = layout_of(&api, "fields", [1920.0, 1080.0], &mut shaper);

    // ---- EditBox: focus by click, then typed text -----------------------
    let name = ui.node_id("fields", "name_edit").unwrap();
    let result = click_at(&api, "fields", layout.rect(name).center());
    assert_eq!(result.callbacks, 0, "focusing the box emits no callback");
    assert!(api.take_commands().is_empty());

    // A press puts the caret at the end, so 'q' is appended.
    let result = ui
        .send_event("fields", UiEvent::Text(TextInput::Insert('q')))
        .unwrap();
    assert_eq!(result.callbacks, 1, "on_change on text edit");
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "edit heroq".to_owned()
        }]
    );
    assert_eq!(eval_f64(&api, "return fields_mod.edit_changes"), 1.0);

    // '9' is outside `allowed` → no change, no callback.
    let result = ui
        .send_event("fields", UiEvent::Text(TextInput::Insert('9')))
        .unwrap();
    assert_eq!(result.callbacks, 0);
    assert!(api.take_commands().is_empty());
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_edit_text('fields', 'name_edit')"),
        "heroq"
    );

    // Backspace / Home + Delete edit the text and notify `on_change`.
    let result = ui
        .send_event("fields", UiEvent::Text(TextInput::Backspace))
        .unwrap();
    assert_eq!(result.callbacks, 1);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "edit hero".to_owned()
        }]
    );
    let result = ui
        .send_event("fields", UiEvent::Text(TextInput::Home))
        .unwrap();
    assert_eq!(result.callbacks, 0, "caret moves do not notify on_change");
    let result = ui
        .send_event("fields", UiEvent::Text(TextInput::Delete))
        .unwrap();
    assert_eq!(result.callbacks, 1);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "edit ero".to_owned()
        }]
    );

    // Enter submits, Escape cancels.
    let result = ui
        .send_event(
            "fields",
            UiEvent::Key {
                key: UiKey::Enter,
                pressed: true,
            },
        )
        .unwrap();
    assert_eq!(result.callbacks, 1, "on_submit on Enter");
    assert_eq!(eval_str(&api, "return fields_mod.submitted"), "ero");
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "submit ero".to_owned()
        }]
    );
    let result = ui
        .send_event(
            "fields",
            UiEvent::Key {
                key: UiKey::Escape,
                pressed: true,
            },
        )
        .unwrap();
    assert_eq!(result.callbacks, 1, "on_cancel on Escape");
    assert_eq!(eval_f64(&api, "return fields_mod.cancels"), 1.0);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "cancel name_edit".to_owned()
        }]
    );

    // ---- ComboBox: open, then select a popup row ------------------------
    let combo = ui.node_id("fields", "mode_combo").unwrap();
    let combo_rect = layout.rect(combo);
    let result = click_at(&api, "fields", combo_rect.center());
    assert_eq!(result.callbacks, 1, "on_open when the popup opens");
    assert_eq!(eval_f64(&api, "return fields_mod.opens"), 1.0);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "open true".to_owned()
        }]
    );
    assert!(eval_bool(
        &api,
        "return gwe.ui.get_combo_open('fields', 'mode_combo')"
    ));

    // Popup row 0 sits right below the closed box; `selected` is 1, so
    // picking row 0 changes the selection (index 0 → "Easy").
    let scale = layout.scale.scale;
    let row_point = [
        combo_rect.x + combo_rect.w * 0.5,
        combo_rect.y + combo_rect.h + 0.5 * 24.0 * scale,
    ];
    ui.send_event(
        "fields",
        UiEvent::PointerMove {
            x: row_point[0],
            y: row_point[1],
        },
    )
    .unwrap();
    let result = ui
        .send_event(
            "fields",
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        )
        .unwrap();
    assert_eq!(result.callbacks, 2, "on_select + on_open(false)");
    assert_eq!(eval_f64(&api, "return fields_mod.combo_index"), 0.0);
    assert_eq!(eval_f64(&api, "return fields_mod.closes"), 1.0);
    assert_eq!(
        api.take_commands(),
        vec![
            GweCommand::Log {
                msg: "select 0".to_owned()
            },
            GweCommand::Log {
                msg: "open false".to_owned()
            },
        ]
    );
    assert_eq!(
        eval_str(
            &api,
            "return gwe.ui.get_combo_selected_text('fields', 'mode_combo')"
        ),
        "Easy"
    );
    assert!(!eval_bool(
        &api,
        "return gwe.ui.get_combo_open('fields', 'mode_combo')"
    ));

    // Enter on the focused combo opens the popup again.
    let result = ui
        .send_event(
            "fields",
            UiEvent::Key {
                key: UiKey::Enter,
                pressed: true,
            },
        )
        .unwrap();
    assert_eq!(result.callbacks, 1, "on_open on Enter");
    assert_eq!(eval_f64(&api, "return fields_mod.opens"), 2.0);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "open true".to_owned()
        }]
    );

    // ---- ProgressBar: pointer input does nothing --------------------------
    // The combo popup is still open; a press on another node closes it first
    // (`on_open(false)`), so press a node that sits clear of the popup.
    let layout = layout_of(&api, "fields", [1920.0, 1080.0], &mut shaper);
    let frac = ui.node_id("fields", "frac_bar").unwrap();
    let result = click_at(&api, "fields", layout.rect(frac).center());
    assert_eq!(result.callbacks, 1, "on_open(false) when the popup closes");
    assert!(result.actions.is_empty());
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "open false".to_owned()
        }]
    );
    assert_eq!(eval_f64(&api, "return fields_mod.closes"), 2.0);
    // With the popup closed a press on the bar does nothing at all.
    let layout = layout_of(&api, "fields", [1920.0, 1080.0], &mut shaper);
    let bar = ui.node_id("fields", "load_bar").unwrap();
    let result = click_at(&api, "fields", layout.rect(bar).center());
    assert_eq!(result.callbacks, 0);
    assert!(result.actions.is_empty());
    assert!(api.take_commands().is_empty());

    // ---- Regression: the plain button still clicks ------------------------
    let layout = layout_of(&api, "fields", [1920.0, 1080.0], &mut shaper);
    let go = ui.node_id("fields", "go_button").unwrap();
    let result = click_at(&api, "fields", layout.rect(go).center());
    assert_eq!(result.callbacks, 1, "on_click on the button");
    assert_eq!(eval_f64(&api, "return fields_mod.clicks"), 1.0);
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_text('fields', 'status_text')"),
        "go 1"
    );
}

#[test]
fn form_fields_manual_callbacks_kinds_and_errors() {
    let (_vfs, api) = load_fields("manual");
    let ui = api.ui();
    let mut shaper = shaper();
    let layout = layout_of(&api, "fields", [1920.0, 1080.0], &mut shaper);

    // Manual registration replaces the declared `on_open` (one callback per
    // node and kind).
    assert!(eval_bool(
        &api,
        "return gwe.ui.on('fields', 'mode_combo', 'open', function(screen, id, open) \
         fields_mod.manual_open = tostring(open) \
         gwe.command('log', 'manual open ' .. tostring(open)) end)"
    ));
    let combo = ui.node_id("fields", "mode_combo").unwrap();
    let result = click_at(&api, "fields", layout.rect(combo).center());
    assert_eq!(result.callbacks, 1);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "manual open true".to_owned()
        }]
    );
    assert_eq!(eval_str(&api, "return fields_mod.manual_open"), "true");

    // Screen-handle shorthands for the new callback kinds exist.
    for kind in ["on_submit", "on_cancel", "on_open"] {
        assert!(
            eval_bool(
                &api,
                &format!("return type(fields_mod.handle.{kind}) == 'function'")
            ),
            "handle.{kind} must exist"
        );
    }
    // Unknown callback kind is rejected by `gwe.ui.on`.
    assert!(api
        .eval("return gwe.ui.on('fields', 'name_edit', 'bogus', function() end)")
        .is_err());
    // Unknown callback prop is rejected while building props.
    assert!(api
        .eval("return gwe.ui._node_add(0, 'edit_box', { id = 'x', on_bogus = function() end })")
        .is_err());

    // Type errors of the new natives.
    assert!(api
        .eval("return gwe.ui.set_edit_cursor('fields', 'name_edit', -1)")
        .is_err());
    assert!(api
        .eval("return gwe.ui.set_edit_text('fields', 'name_edit', 5)")
        .is_err());
    assert!(api
        .eval("return gwe.ui.set_progress('fields', 'load_bar', 'high')")
        .is_err());
    assert!(api
        .eval("return gwe.ui.set_combo_items('fields', 'mode_combo', { 1, 2 })")
        .is_err());
}

#[test]
fn form_fields_invalid_props_abort_the_build() {
    let vfs = TempVfs::new("badfields");

    // `selected` must be a non-negative integer.
    vfs.write_script(
        "scripts/bad_combo/main.lua",
        r##"
gwe.ui.screen("bad_combo", function(v)
    v:view({ width = "100%" }, function(root)
        root:combo_box({ id = "c", items = { "a" }, selected = -1 })
    end)
end)
return {}
"##,
    );
    let api = vfs.open();
    let error = api
        .load_module_vfs("bad_combo", "scripts/bad_combo/main.lua")
        .unwrap_err();
    assert!(matches!(error, gwe_lua_api::LuaApiError::Script(_)), "{error:?}");
    assert!(!api.ui().has_screen("bad_combo"));

    // `fill` must be a colour.
    vfs.write_script(
        "scripts/bad_fill/main.lua",
        r##"
gwe.ui.screen("bad_fill", function(v)
    v:view({ width = "100%" }, function(root)
        root:progress_bar({ id = "p", fill = "not-a-color" })
    end)
end)
return {}
"##,
    );
    let error = api
        .load_module_vfs("bad_fill", "scripts/bad_fill/main.lua")
        .unwrap_err();
    assert!(matches!(error, gwe_lua_api::LuaApiError::Script(_)), "{error:?}");
    assert!(!api.ui().has_screen("bad_fill"));
}
