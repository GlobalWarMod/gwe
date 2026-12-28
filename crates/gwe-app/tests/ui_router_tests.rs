//! Plan 54 UI1: window input routing through `src/ui_router.rs`.
//!
//! Drives the real router with a real Lua UI screen (`LuaApi`, temp VFS):
//! `--play`-like state and without it, with Lua handlers and without them.
//! Covers: click field → type/Enter, Escape while editing (no exit, cancel),
//! open ComboBox → Escape, modal close, explicit exit, one physical gesture =
//! one action, release after a click on a field never resumes the game.

#[path = "../src/ui_router.rs"]
mod ui_router;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{LuaApi, LuaApiConfig, UiActionResult};
use gwe_ui::{FontBook, PointerButton, TextInput, TextShaper, UiAction, UiEvent, UiKey};
use ui_router::{
    NoUiScreen, RouteDecision, RouteState, UiScreenInput, WindowInputRouter,
};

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
            "gwe-router-ui1-test-{}-{}-{}",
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
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn screen_script(with_handlers: bool) -> String {
    let cancel = if with_handlers {
        "on_cancel = function() mod.cancels = mod.cancels + 1 end,"
    } else {
        ""
    };
    let submit = if with_handlers {
        "on_submit = function() mod.submits = mod.submits + 1 end,"
    } else {
        ""
    };
    let click = if with_handlers {
        "on_click = function() mod.clicks = mod.clicks + 1 end,"
    } else {
        ""
    };
    let open = if with_handlers {
        "on_open = function(screen, id, open) mod.opens = mod.opens + 1 end,"
    } else {
        ""
    };
    let dismiss = if with_handlers {
        "on_dismiss = function(screen, id) mod.dismiss = mod.dismiss + 1; gwe.ui.set_modal_open(screen, \"dlg\", false) end,"
    } else {
        ""
    };
    format!(
        r##"
local mod = {{ cancels = 0, submits = 0, clicks = 0, opens = 0, dismiss = 0 }}
local handle = gwe.ui.screen("{SCREEN}", function(v)
    v:view({{ direction = "column", gap = 8, padding = 12, width = "100%", height = "100%" }}, function(root)
        root:edit_box({{
            id = "name_edit", text = "hero", width = 240, height = 32,
            {cancel}
            {submit}
        }})
        root:button("Go", {{ id = "go_button", width = 100, height = 28, {click} }})
        root:combo_box({{
            id = "mode_combo", items = {{ "Easy", "Normal" }}, selected = 0,
            row_height = 24, width = 240, height = 24,
            {open}
        }})
        root:modal({{
            id = "dlg", open = false, close_on_backdrop = true, animated = false,
            anchor = "top_left", width = "100%", height = "100%",
            {dismiss}
        }}, function(m)
            m:button("Ok", {{ id = "ok_button", width = 100, height = 28, {click} }})
        end)
    end)
end)
mod.handle = handle
return mod
"##,
        SCREEN = SCREEN,
        cancel = cancel,
        submit = submit,
        click = click,
        open = open,
        dismiss = dismiss,
    )
}

/// A real Lua UI screen behind the router's [`UiScreenInput`].
struct LuaScreen {
    _vfs: TempVfs,
    api: LuaApi,
    shaper: TextShaper,
    last: Option<UiActionResult>,
    events: usize,
    callbacks_total: usize,
}

impl LuaScreen {
    fn new(tag: &str, with_handlers: bool) -> Self {
        let vfs = TempVfs::new(tag);
        vfs.write_script("scripts/router_mod/main.lua", &screen_script(with_handlers));
        let api = LuaApi::open(&vfs.root, LuaApiConfig::new()).expect("open LuaApi");
        api.load_module_vfs("router_mod", "scripts/router_mod/main.lua")
            .expect("load module");
        let mut book = FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        let mut screen = Self {
            _vfs: vfs,
            api,
            shaper: TextShaper::new(book),
            last: None,
            events: 0,
            callbacks_total: 0,
        };
        let _ = screen.layout();
        screen
    }

    fn layout(&mut self) -> gwe_ui::UiLayout {
        self.api
            .ui()
            .layout(SCREEN, VIEWPORT, 1.0, &mut self.shaper)
            .expect("layout")
    }

    fn node_center(&mut self, name: &str) -> [f32; 2] {
        let layout = self.layout();
        let id = self.api.ui().node_id(SCREEN, name).expect("node id");
        layout.rect(id).center()
    }

    fn combo_open(&mut self, name: &str) -> Option<bool> {
        let id = self.api.ui().node_id(SCREEN, name).expect("node id");
        self.api.ui().tree(SCREEN).expect("tree").combo_open(id)
    }

    fn callbacks(&self) -> usize {
        self.last.as_ref().map_or(0, |result| result.callbacks)
    }

    fn total_callbacks(&self) -> usize {
        self.callbacks_total
    }

    fn last_actions(&self) -> Vec<UiAction> {
        self.last
            .as_ref()
            .map(|result| result.actions.iter().map(|e| e.action).collect())
            .unwrap_or_default()
    }

    fn move_to(&mut self, point: [f32; 2]) {
        let _ = self.ui_event(UiEvent::PointerMove {
            x: point[0],
            y: point[1],
        });
    }
}

impl UiScreenInput for LuaScreen {
    fn ui_event(&mut self, event: UiEvent) -> Option<UiActionResult> {
        self.events += 1;
        let _ = self.api.ui().layout(SCREEN, VIEWPORT, 1.0, &mut self.shaper);
        let result = self.api.ui().send_event(SCREEN, event).ok();
        if let Some(result) = result.as_ref() {
            self.callbacks_total += result.callbacks;
        }
        self.last = result.clone();
        result
    }
    fn has_open_modal(&self) -> bool {
        self.api.ui().has_open_modal(SCREEN).unwrap_or(false)
    }
    fn focus_holds_capture(&self) -> bool {
        self.api.ui().focus_holds_capture(SCREEN).unwrap_or(false)
    }
}

fn state(play: bool) -> RouteState {
    RouteState {
        play,
        captured: false,
        ui_present: true,
    }
}

fn left_down(router: &mut WindowInputRouter, state: RouteState, ui: &mut LuaScreen) -> RouteDecision {
    router.route_pointer(state, PointerButton::Left, true, ui)
}

fn left_up(router: &mut WindowInputRouter, state: RouteState, ui: &mut LuaScreen) -> RouteDecision {
    router.route_pointer(state, PointerButton::Left, false, ui)
}

fn key(router: &mut WindowInputRouter, state: RouteState, key: UiKey, ui: &mut LuaScreen) -> RouteDecision {
    router.route_key(state, key, true, ui)
}

fn click(router: &mut WindowInputRouter, state: RouteState, ui: &mut LuaScreen, name: &str) -> (RouteDecision, RouteDecision) {
    let center = ui.node_center(name);
    ui.move_to(center);
    let down = left_down(router, state, ui);
    let up = left_up(router, state, ui);
    (down, up)
}

fn has_click(ui: &LuaScreen) -> bool {
    ui.last_actions()
        .iter()
        .any(|action| matches!(action, UiAction::Click(_)))
}

fn has_dismiss(ui: &LuaScreen) -> bool {
    ui.last_actions()
        .iter()
        .any(|action| matches!(action, UiAction::Dismiss(_)))
}

/// Click field → type → Enter: consumed by the screen in `--play` mode, never
/// exits and never captures the cursor — with and without Lua handlers.
fn assert_field_flow(play: bool, with_handlers: bool, tag: &str) {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new(tag, with_handlers);
    let st = state(play);

    let (down, up) = click(&mut router, st, &mut ui, "name_edit");
    assert!(down.consumed, "{tag}: press on a field is consumed");
    assert!(!down.capture && !down.exit, "{tag}: press changes nothing");
    assert!(up.consumed, "{tag}: release after a click on a field is consumed");
    assert!(
        !up.capture,
        "{tag}: release after a click on a field must not resume the game"
    );
    assert!(up.hold_capture, "{tag}: the focused field holds the pointer");
    assert!(!has_click(&ui), "{tag}: a field is not a button");

    // Typing: consumed by the field.
    let typed = router.route_key(st, UiKey::Left, true, &mut ui);
    assert!(typed.consumed, "{tag}: focused field keeps the keyboard");

    // Enter: submits, consumed, no capture and no exit.
    let enter = key(&mut router, st, UiKey::Enter, &mut ui);
    assert!(enter.consumed, "{tag}: Enter in a field is consumed");
    assert!(!enter.capture, "{tag}: Enter submits instead of entering the game");
    assert!(!enter.exit, "{tag}: Enter never exits");
    if with_handlers {
        assert_eq!(ui.callbacks(), 1, "{tag}: on_submit ran");
    } else {
        assert_eq!(ui.callbacks(), 0, "{tag}: no listener, still consumed");
    }

    // Escape while editing: cancels, consumed, never exits.
    let escape = key(&mut router, st, UiKey::Escape, &mut ui);
    assert!(escape.consumed, "{tag}: Escape in a field is consumed");
    assert!(!escape.exit, "{tag}: Escape in a field never exits the app");
    assert!(!has_dismiss(&ui), "{tag}: an edit cancel never dismisses");
    if with_handlers {
        assert_eq!(ui.callbacks(), 1, "{tag}: on_cancel ran");
    } else {
        assert_eq!(ui.callbacks(), 0);
    }
}

#[test]
fn field_flow_play_with_handlers() {
    assert_field_flow(true, true, "play+handlers");
}

#[test]
fn field_flow_play_without_handlers() {
    assert_field_flow(true, false, "play+none");
}

#[test]
fn field_flow_no_play_with_handlers() {
    assert_field_flow(false, true, "menu+handlers");
}

#[test]
fn field_flow_no_play_without_handlers() {
    assert_field_flow(false, false, "menu+none");
}

#[test]
fn unpaired_release_after_a_field_press_still_does_not_resume() {
    // Even if the widget loses its pressed state between press and release
    // (focus loss), the router pairs the release with its press: the gesture
    // stays consumed and never resumes the game.
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("pair", true);
    let st = state(true);
    let center = ui.node_center("name_edit");
    ui.move_to(center);
    let down = left_down(&mut router, st, &mut ui);
    assert!(down.consumed);
    let _ = ui.ui_event(UiEvent::FocusLost);
    let up = left_up(&mut router, st, &mut ui);
    assert!(up.consumed, "release stays paired with the consumed press");
    assert!(!up.capture, "paired release never resumes the game");
    assert!(!up.exit);
}

#[test]
fn open_combo_escape_closes_the_list_without_exit() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("combo", true);
    let st = state(true);

    let (down, up) = click(&mut router, st, &mut ui, "mode_combo");
    assert!(down.consumed && up.consumed, "click on a combo is consumed");
    assert!(!up.capture, "clicking a list does not enter the game");
    assert_eq!(ui.combo_open("mode_combo"), Some(true));
    assert_eq!(ui.total_callbacks(), 1, "on_open(true) ran");

    let before = ui.total_callbacks();
    let escape = key(&mut router, st, UiKey::Escape, &mut ui);
    assert!(escape.consumed, "Escape on an open list is consumed");
    assert!(!escape.exit, "Escape on an open list never exits");
    assert_eq!(ui.combo_open("mode_combo"), Some(false));
    assert!(!has_dismiss(&ui), "the open list owns Escape");
    assert_eq!(ui.total_callbacks() - before, 1, "on_open(false) ran");
}

#[test]
fn modal_close_is_consumed_and_next_escape_is_the_explicit_exit() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("modal", true);
    let st = state(true);

    ui.api
        .eval("gwe.ui.set_modal_open('scr', 'dlg', true)")
        .expect("open modal");
    assert!(ui.has_open_modal());

    // Enter with a modal open does nothing: no capture.
    let enter = key(&mut router, st, UiKey::Enter, &mut ui);
    assert!(!enter.capture, "a modal keeps the pointer with the UI");
    assert!(enter.hold_capture);

    let escape = key(&mut router, st, UiKey::Escape, &mut ui);
    assert!(escape.consumed, "modal dismiss is consumed");
    assert!(!escape.exit, "dismissing a modal never exits the app");
    assert!(has_dismiss(&ui), "modal dismiss action");
    assert_eq!(ui.callbacks(), 1, "on_dismiss ran");
    assert!(!ui.has_open_modal(), "on_dismiss closed the modal");

    // Nothing open, nothing focused: Escape is the explicit exit path.
    let exit = key(&mut router, st, UiKey::Escape, &mut ui);
    assert!(!exit.consumed, "plain Escape is not UI input");
    assert!(exit.exit, "explicit exit path");
}

#[test]
fn explicit_exit_without_focus_or_modal() {
    for play in [false, true] {
        let mut router = WindowInputRouter::new();
        let mut ui = LuaScreen::new(&format!("exit-{play}"), false);
        let st = state(play);
        let escape = key(&mut router, st, UiKey::Escape, &mut ui);
        assert!(!escape.consumed, "play={play}: nothing claims Escape");
        assert!(escape.exit, "play={play}: Escape exits");
    }
}

#[test]
fn enter_with_nothing_focused_enters_the_game_in_play_mode() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("enter", false);
    let enter = key(&mut router, state(true), UiKey::Enter, &mut ui);
    assert!(!enter.consumed);
    assert!(enter.capture, "play mode: Enter with no focus enters the game");
    assert!(!enter.exit);

    // Without `--play` Enter does nothing.
    let enter = key(&mut router, state(false), UiKey::Enter, &mut ui);
    assert!(!enter.consumed && !enter.capture && !enter.exit);
}

#[test]
fn click_on_button_is_one_action_and_enters_the_game_once() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("button", true);
    let st = state(true);

    let center = ui.node_center("go_button");
    ui.move_to(center);
    let down = left_down(&mut router, st, &mut ui);
    assert!(down.consumed);
    assert!(!down.capture, "press does not enter the game yet");
    assert!(!has_click(&ui), "no click on press");

    let up = left_up(&mut router, st, &mut ui);
    assert!(up.capture, "click on a widget enters the game");
    assert!(has_click(&ui), "one Click action");
    assert_eq!(ui.callbacks(), 1, "on_click ran exactly once");
    assert!(!up.exit);
}

#[test]
fn empty_click_enters_the_game_only_in_play_mode() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("empty", true);

    // Click the plain screen background (no widget there).
    let point = [2.0, 2.0];
    ui.move_to(point);

    let down = left_down(&mut router, state(true), &mut ui);
    assert!(!down.consumed, "background press is not consumed");
    let up = left_up(&mut router, state(true), &mut ui);
    assert!(!up.consumed, "background release is not consumed");
    assert!(up.capture, "play mode: empty click enters the game");

    let down = left_down(&mut router, state(false), &mut ui);
    let up = left_up(&mut router, state(false), &mut ui);
    assert!(!down.consumed && !up.consumed);
    assert!(!up.capture, "no --play: nothing to capture");
    assert!(!up.exit);
}

#[test]
fn menu_without_a_ui_screen_exits_on_escape_and_clicks_into_play() {
    let mut router = WindowInputRouter::new();
    let mut ui = NoUiScreen;
    let menu = RouteState {
        play: true,
        captured: false,
        ui_present: false,
    };

    let escape = router.route_key(menu, UiKey::Escape, true, &mut ui);
    assert!(!escape.consumed);
    assert!(escape.exit, "menu without UI: Escape exits");

    let press = router.route_pointer(menu, PointerButton::Left, true, &mut ui);
    assert!(press.capture, "play menu without UI: a click enters the game");
    let release = router.route_pointer(menu, PointerButton::Left, false, &mut ui);
    assert!(!release.capture, "only the press enters the game once");

    // Without `--play` a click does nothing.
    let plain = RouteState {
        play: false,
        captured: false,
        ui_present: false,
    };
    let press = router.route_pointer(plain, PointerButton::Left, true, &mut ui);
    assert!(!press.capture && !press.consumed);
}

#[test]
fn captured_in_game_bypasses_the_ui_layer() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("captured", true);
    let st = RouteState {
        play: true,
        captured: true,
        ui_present: true,
    };
    let events_before = ui.events;
    let enter = router.route_key(st, UiKey::Enter, true, &mut ui);
    let escape = router.route_key(st, UiKey::Escape, true, &mut ui);
    let down = left_down(&mut router, st, &mut ui);
    let up = left_up(&mut router, st, &mut ui);
    for decision in [enter, escape, down, up] {
        assert!(!decision.consumed && !decision.exit && !decision.capture);
    }
    assert_eq!(ui.events, events_before, "the screen is not fed while captured");
}

#[test]
fn typed_text_and_space_do_not_leak_in_play_mode() {
    let mut router = WindowInputRouter::new();
    let mut ui = LuaScreen::new("typed", true);
    let st = state(true);
    let (_, _) = click(&mut router, st, &mut ui, "name_edit");

    // `UiEvent::Text` goes straight to the screen (host text path, UI2); the
    // router keeps key edges consumed and never captures.
    let result = ui.ui_event(UiEvent::Text(TextInput::Insert('x')));
    assert!(result.expect("text result").consumed);
    let space = router.route_key(st, UiKey::Left, true, &mut ui);
    assert!(space.consumed, "Space in a focused field is UI input");
    assert!(!space.capture && !space.exit);
    let tab = router.route_key(st, UiKey::Tab, true, &mut ui);
    assert!(tab.consumed, "Tab moves the focus inside the screen");
    assert!(!tab.capture && !tab.exit);
}

#[test]
fn detached_gesture_never_reenters_play_on_a_lone_release() {
    let mut ui = LuaScreen::new("dropped_press", true);
    let st = state(true);
    ui.move_to([2., 2.]);
    let mut router = WindowInputRouter::new();
    left_down(&mut router, st, &mut ui);
    let mut after_focus_loss = WindowInputRouter::new();
    let up = left_up(&mut after_focus_loss, st, &mut ui);
    assert!(!up.capture && !up.exit);
}
