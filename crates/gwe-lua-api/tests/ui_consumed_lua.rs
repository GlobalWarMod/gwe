//! Plan 54 UI1: `UiActionResult::consumed` through the Lua UI bridge.
//!
//! `consumed` is decided by the UI tree from its own input state and must be
//! identical with a Lua listener registered, without any listener, and when
//! the listener fails. `LuaUi::focus_holds_capture` exposes the temporary
//! "field/list holds the pointer" hold of UI1.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{LuaApi, LuaApiConfig, ScriptValue, UiActionResult};
use gwe_ui::{FontBook, PointerButton, TextInput, TextShaper, UiAction, UiEvent, UiKey};

const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");
const SCREEN: &str = "scr";
const VIEWPORT: [f32; 2] = [1280.0, 720.0];

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-ui-consumed-test-{}-{}-{}",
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

/// Handler flavour of the test screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handlers {
    /// No Lua callback props at all.
    None,
    /// All callbacks registered and counting into `mod`.
    Counting,
    /// Callbacks that raise a Lua error (`gwe.ui callback ... failed`).
    Failing,
}

fn script(handlers: Handlers) -> String {
    let body = |name: &str| -> String {
        match handlers {
            Handlers::None => String::new(),
            Handlers::Counting => format!(
                "on_{name} = function(screen, id, value)\n                mod.{name} = (mod.{name} or 0) + 1\n            end,"
            ),
            Handlers::Failing => format!(
                "on_{name} = function(screen, id, value)\n                error(\"boom {name}\")\n            end,"
            ),
        }
    };
    let dismiss = match handlers {
        Handlers::None => String::new(),
        Handlers::Counting => {
            "on_dismiss = function(screen, id, value)\n                mod.dismiss = (mod.dismiss or 0) + 1\n                gwe.ui.set_modal_open(screen, \"dlg\", false)\n            end,"
                .to_owned()
        }
        Handlers::Failing => {
            "on_dismiss = function(screen, id, value)\n                error(\"boom dismiss\")\n            end,"
                .to_owned()
        }
    };
    format!(
        r##"
local mod = {{}}
local handle = gwe.ui.screen("{SCREEN}", function(v)
    v:view({{ direction = "column", gap = 8, padding = 12, width = "100%", height = "100%" }}, function(root)
        root:edit_box({{
            id = "name_edit",
            text = "hero",
            {change}
            width = 240,
            height = 32,
            {cancel}
            {submit}
        }})
        root:button("Go", {{
            id = "go_button",
            width = 100,
            height = 28,
            {click}
        }})
        root:combo_box({{
            id = "mode_combo",
            items = {{ "Easy", "Normal" }},
            selected = 0,
            row_height = 24,
            width = 240,
            height = 24,
            {select}
            {open}
        }})
        root:modal({{
            id = "dlg",
            open = false,
            close_on_backdrop = true,
            animated = false,
            anchor = "top_left",
            width = "100%",
            height = "100%",
            {dismiss}
        }}, function(m)
            m:button("Ok", {{
                id = "ok_button",
                width = 100,
                height = 28,
                {ok_click}
            }})
        end)
    end)
end)
mod.handle = handle
return mod
"##,
        SCREEN = SCREEN,
        change = body("change"),
        cancel = body("cancel"),
        submit = body("submit"),
        click = body("click"),
        select = body("select"),
        open = body("open"),
        dismiss = dismiss,
        ok_click = body("click"),
    )
}

fn load(tag: &str, handlers: Handlers) -> (TempVfs, LuaApi, TextShaper) {
    let vfs = TempVfs::new(tag);
    vfs.write_script("scripts/consumed_mod/main.lua", &script(handlers));
    let api = vfs.open();
    api.load_module_vfs("consumed_mod", "scripts/consumed_mod/main.lua")
        .unwrap();
    let mut shaper = shaper();
    api.ui()
        .layout(SCREEN, VIEWPORT, 1.0, &mut shaper)
        .expect("layout");
    (vfs, api, shaper)
}

fn send(api: &LuaApi, shaper: &mut TextShaper, event: UiEvent) -> UiActionResult {
    api.ui()
        .layout(SCREEN, VIEWPORT, 1.0, shaper)
        .expect("layout");
    api.ui().send_event(SCREEN, event).expect("send_event")
}

fn key(api: &LuaApi, shaper: &mut TextShaper, key: UiKey) -> UiActionResult {
    send(
        api,
        shaper,
        UiEvent::Key {
            key,
            pressed: true,
        },
    )
}

fn node_center(api: &LuaApi, shaper: &mut TextShaper, name: &str) -> [f32; 2] {
    let layout = api
        .ui()
        .layout(SCREEN, VIEWPORT, 1.0, shaper)
        .expect("layout");
    let id = api.ui().node_id(SCREEN, name).expect("node id");
    layout.rect(id).center()
}

/// Pointer move + left down + left up on `name`, merged into one gesture.
fn click(api: &LuaApi, shaper: &mut TextShaper, name: &str) -> UiActionResult {
    let point = node_center(api, shaper, name);
    let _ = send(
        api,
        shaper,
        UiEvent::PointerMove {
            x: point[0],
            y: point[1],
        },
    );
    let down = send(
        api,
        shaper,
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
    );
    let up = send(
        api,
        shaper,
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
    );
    UiActionResult {
        consumed: down.consumed && up.consumed,
        actions: down.actions.into_iter().chain(up.actions).collect(),
        callbacks: down.callbacks + up.callbacks,
        callback_errors: down.callback_errors + up.callback_errors,
    }
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    match api.eval(source) {
        Ok(ScriptValue::Str(text)) => text,
        Ok(other) => panic!("eval `{source}`: unexpected {other:?}"),
        Err(error) => panic!("eval `{source}`: {error}"),
    }
}

fn has_click(result: &UiActionResult) -> bool {
    result
        .actions
        .iter()
        .any(|event| matches!(event.action, UiAction::Click(_)))
}

fn has_dismiss(result: &UiActionResult) -> bool {
    result
        .actions
        .iter()
        .any(|event| matches!(event.action, UiAction::Dismiss(_)))
}

/// Click → type → Enter/Escape on an `EditBox` is consumed in every handler
/// flavour: with no listener, with counting listeners and with failing ones.
fn assert_edit_flow(handlers: Handlers, tag: &str) {
    let (_vfs, api, mut shaper) = load(tag, handlers);

    // Click the field: press and release are both consumed, no click action.
    let clicked = click(&api, &mut shaper, "name_edit");
    assert!(clicked.consumed, "{handlers:?}: click on a field is consumed");
    assert!(
        !has_click(&clicked),
        "{handlers:?}: a field is not a button: {:?}",
        clicked.actions
    );
    assert!(
        api.ui().focus_holds_capture(SCREEN).unwrap(),
        "{handlers:?}: focused field holds the pointer"
    );

    // Typing is consumed (EditText widget event, no action).
    let typed = send(&api, &mut shaper, UiEvent::Text(TextInput::Insert('x')));
    assert!(typed.consumed, "{handlers:?}: typing in a field is consumed");
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_edit_text('scr', 'name_edit')"),
        "herox"
    );

    // Enter submits: consumed; the callback runs only when registered and
    // the consumed flag does not depend on it.
    let enter = key(&api, &mut shaper, UiKey::Enter);
    assert!(enter.consumed, "{handlers:?}: Enter in a field is consumed");
    match handlers {
        Handlers::None => assert_eq!(enter.callbacks, 0, "no listener: no callback"),
        Handlers::Counting => assert_eq!(enter.callbacks, 1, "on_submit ran"),
        Handlers::Failing => {
            assert_eq!(enter.callbacks, 0);
            assert_eq!(enter.callback_errors, 1, "failing callback is counted");
            assert!(enter.consumed, "a failed callback does not change consumed");
        }
    }

    // Escape cancels the edit: consumed, no Dismiss action, never the exit.
    let escape = key(&api, &mut shaper, UiKey::Escape);
    assert!(escape.consumed, "{handlers:?}: Escape in a field is consumed");
    assert!(
        !has_dismiss(&escape),
        "{handlers:?}: an edit cancel never dismisses"
    );
    match handlers {
        Handlers::None => assert_eq!(escape.callbacks, 0),
        Handlers::Counting => assert_eq!(escape.callbacks, 1, "on_cancel ran"),
        Handlers::Failing => {
            assert_eq!(escape.callback_errors, 1);
            assert!(escape.consumed, "a failed callback does not change consumed");
        }
    }
}

#[test]
fn edit_flow_consumed_without_handlers() {
    assert_edit_flow(Handlers::None, "none");
}

#[test]
fn edit_flow_consumed_with_handlers() {
    assert_edit_flow(Handlers::Counting, "counting");
}

#[test]
fn edit_flow_consumed_with_failing_handlers() {
    assert_edit_flow(Handlers::Failing, "failing");
}

#[test]
fn combo_popup_and_modal_escape_are_consumed() {
    let (_vfs, api, mut shaper) = load("combo", Handlers::Counting);

    // Open the list: the click is consumed, the popup opens (on_open(true)).
    let opened = click(&api, &mut shaper, "mode_combo");
    assert!(opened.consumed, "click on a combo is consumed");
    assert_eq!(opened.callbacks, 1, "on_open(true) ran");
    assert!(api.ui().focus_holds_capture(SCREEN).unwrap());

    // Escape closes the open list: consumed, no Dismiss, on_open(false) ran.
    let close = key(&api, &mut shaper, UiKey::Escape);
    assert!(close.consumed, "Escape on an open list is consumed");
    assert!(
        !has_dismiss(&close),
        "the open list owns Escape: {:?}",
        close.actions
    );
    assert_eq!(close.callbacks, 1, "on_open(false) ran");

    // A second Escape with the (closed) combo still focused is not consumed:
    // nothing in the screen claims it (the host decides the explicit exit).
    let next = key(&api, &mut shaper, UiKey::Escape);
    assert!(!next.consumed, "closed list does not claim Escape");
    assert!(!has_dismiss(&next));

    // Modal: opened from Lua; Escape dismisses it and is consumed (the
    // on_dismiss callback closes the modal).
    api.eval("gwe.ui.set_modal_open('scr', 'dlg', true)").unwrap();
    assert!(api.ui().has_open_modal(SCREEN).unwrap());
    let dismiss = key(&api, &mut shaper, UiKey::Escape);
    assert!(dismiss.consumed, "modal dismiss is consumed");
    assert!(
        has_dismiss(&dismiss),
        "modal dismiss action: {:?}",
        dismiss.actions
    );
    assert_eq!(dismiss.callbacks, 1, "on_dismiss ran");
    assert!(
        !api.ui().has_open_modal(SCREEN).unwrap(),
        "on_dismiss closed the modal"
    );

    // Nothing open, nothing focused: Escape is not consumed (explicit exit).
    let exit = key(&api, &mut shaper, UiKey::Escape);
    assert!(!exit.consumed, "Escape with nothing to claim is not UI input");
}

#[test]
fn click_on_button_is_consumed_and_one_click_one_action() {
    let (_vfs, api, mut shaper) = load("button", Handlers::Counting);
    let clicked = click(&api, &mut shaper, "go_button");
    assert!(clicked.consumed);
    let clicks = clicked
        .actions
        .iter()
        .filter(|event| matches!(event.action, UiAction::Click(_)))
        .count();
    assert_eq!(clicks, 1, "one physical click is one action");
    assert_eq!(clicked.callbacks, 1, "on_click ran once");
    assert!(
        !api.ui().focus_holds_capture(SCREEN).unwrap(),
        "a plain button does not hold the pointer"
    );
}

#[test]
fn pointer_move_over_widget_is_consumed() {
    let (_vfs, api, mut shaper) = load("move", Handlers::None);
    let center = node_center(&api, &mut shaper, "go_button");
    let over = send(
        &api,
        &mut shaper,
        UiEvent::PointerMove {
            x: center[0],
            y: center[1],
        },
    );
    assert!(over.consumed, "pointer over a widget");
    // The screen background is a plain view: hovering it is not UI input.
    let empty = send(&api, &mut shaper, UiEvent::PointerMove { x: 2.0, y: 2.0 });
    assert!(!empty.consumed, "pointer over the plain background");
    // A click on the plain background is not consumed either (empty click).
    let press = send(
        &api,
        &mut shaper,
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
    );
    let release = send(
        &api,
        &mut shaper,
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
    );
    assert!(!press.consumed, "background press is not consumed");
    assert!(!release.consumed, "background release is not consumed");
}

#[test]
fn platform_paste_uses_one_callback_and_never_targets_a_hidden_field() {
    let (_vfs, api, mut shaper) = load("paste", Handlers::Counting);
    click(&api, &mut shaper, "name_edit");
    let batch = "Ж".repeat(16_384);
    let result = api.ui().send_text(SCREEN, &batch).unwrap();
    assert!(result.consumed);
    assert_eq!(result.callbacks, 1);
    let full = eval_str(&api, "return gwe.ui.get_edit_text('scr', 'name_edit')");
    assert_eq!(full, format!("hero{batch}"));
    eval_str(&api, "gwe.ui.set_modal_open('scr', 'dlg', true) return 'opened'");
    assert_eq!(api.ui().send_text(SCREEN, "x").unwrap().callbacks, 0);
    assert_eq!(eval_str(&api, "return gwe.ui.get_edit_text('scr', 'name_edit')"), full);
}
