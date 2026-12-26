//! Integration tests for the UI-4 Lua bindings (`gwe.ui.*` in `gwe-lua-api`).
//!
//! Coverage:
//! * declarative tree build from Lua (all widget kinds, props, styles);
//! * layout at 1280x720 and 1920x1080, draw list build, cached frame path;
//! * input → actions → Lua callbacks (click, slider, checkbox, tabs, row
//!   select, modal dismiss) with `name -> NodeId` resolution;
//! * runtime setters/getters from Lua (`gwe.ui.set_text`, ...), theme tokens;
//! * virtual list (1000 rows → only visible rows drawn), scroll, modal
//!   interception, tooltip;
//! * hot reload with rollback (syntax/runtime errors restore tree and
//!   callbacks), `reload_module_vfs` screen rollback;
//! * failing callbacks are counted and never panic;
//! * the `ui_demo` sample from `samples/mods/ui_demo/main.lua` and the real
//!   `D:\Games\GlobalWarRust` asset root (skipped when absent).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{
    DrainBudget, GweCommand, GweEvent, LuaApi, LuaApiConfig, LuaApiError, UiActionResult,
};
use gwe_ui::{
    Color, FontBook, NodeKind, PointerButton, TextShaper, UiAction, UiEvent, UiKey, UiLayout,
    UiTree, MODE_TEXT,
};

const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");
const SAMPLE_SOURCE: &str = include_str!("../../../samples/mods/ui_demo/main.lua");
const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Temporary VFS root with `gamedata/` and automatic cleanup.
struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-ui-test-{}-{}-{}",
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

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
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

/// Pointer move + left down + left up at `point`, merging all actions.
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

fn has_click(result: &UiActionResult, node: &str) -> bool {
    result.actions.iter().any(|event| {
        event.name.as_deref() == Some(node) && matches!(event.action, UiAction::Click(_))
    })
}

fn has_action(result: &UiActionResult, node: &str, pred: impl Fn(&UiAction) -> bool) -> bool {
    result
        .actions
        .iter()
        .any(|event| event.name.as_deref() == Some(node) && pred(&event.action))
}

fn texts(tree: &UiTree) -> Vec<String> {
    tree.nodes()
        .iter()
        .filter_map(|node| match &node.kind {
            NodeKind::Text(text) | NodeKind::Button(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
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

const MENU_SCRIPT: &str = r##"
local mod = { version = 1 }

gwe.ui.screen("menu", function(v)
    v:view({
        direction = "column",
        gap = 8,
        padding = 12,
        background = "#101418",
        width = "100%",
        height = "100%",
    }, function(root)
        root:text({ id = "title", text = "Menu", font_size = 24, color = "#e6eaf0" })
        root:button("Start", {
            id = "start_button",
            width = 160,
            height = 40,
            on_click = function(screen, id)
                mod.version = mod.version + 1
                gwe.command("log", "start clicked " .. mod.version)
                gwe.ui.set_text(screen, "title", "Started v" .. mod.version)
            end,
        })
        root:image("ui/panel", { id = "logo", width = 64, height = 64 })
    end)
end)

return mod
"##;

#[test]
fn builds_tree_layout_and_draw_for_two_resolutions() {
    let vfs = TempVfs::new("build");
    vfs.write_script("scripts/menu_mod/main.lua", MENU_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("menu_mod", "scripts/menu_mod/main.lua")
        .expect("load module");

    let ui = api.ui();
    assert_eq!(ui.screen_names(), vec!["menu".to_owned()]);
    assert!(ui.has_screen("menu"));
    let info = ui.screen_info("menu").expect("screen info");
    assert_eq!(info.script.as_deref(), Some("scripts/menu_mod/main.lua"));
    assert_eq!(info.nodes, 5, "root + view + text + button + image");
    assert_eq!(info.named_nodes, 3);

    let tree = ui.tree("menu").expect("tree");
    assert_eq!(texts(&tree), vec!["Menu".to_owned(), "Start".to_owned()]);
    let names = ui.names("menu").expect("names");
    let title = names["title"];
    let button = names["start_button"];
    let logo = names["logo"];
    assert!(matches!(&tree.node(logo).kind, NodeKind::Image(img) if img.texture == "ui/panel"));
    assert!(matches!(&tree.node(title).kind, NodeKind::Text(t) if t == "Menu"));
    assert!(matches!(&tree.node(button).kind, NodeKind::Button(t) if t == "Start"));

    let mut shaper = shaper();

    // 1920x1080: scale 1.0.
    let layout_hd = layout_of(&api, "menu", [1920.0, 1080.0], &mut shaper);
    assert!(approx(layout_hd.scale.scale, 1.0, 1e-4));
    let root_rect = layout_hd.viewport_rect();
    assert!(approx(root_rect.w, 1920.0, 0.01));
    let view_rect = layout_hd.rect(title);
    let button_rect = layout_hd.rect(button);
    assert!(approx(button_rect.w, 160.0, 0.5), "button width {}", button_rect.w);
    assert!(approx(button_rect.h, 40.0, 0.5), "button height {}", button_rect.h);
    assert!(view_rect.w > 0.0 && view_rect.h > 0.0);
    // Content fits inside the viewport.
    assert!(button_rect.x >= -0.01 && button_rect.right() <= 1920.01);
    assert!(button_rect.y >= -0.01 && button_rect.bottom() <= 1080.01);

    // 1280x720: scale 2/3, button shrinks proportionally.
    let layout_720 = layout_of(&api, "menu", [1280.0, 720.0], &mut shaper);
    assert!(approx(layout_720.scale.scale, 2.0 / 3.0, 1e-4));
    let button_720 = layout_720.rect(button);
    assert!(
        approx(button_720.w, 160.0 * 2.0 / 3.0, 0.5),
        "button width at 720p: {}",
        button_720.w
    );
    assert!(button_720.right() <= 1280.01 && button_720.bottom() <= 720.01);

    // First layout on a fresh viewport recomputed once, then cached.
    let info = ui.screen_info("menu").unwrap();
    assert_eq!(info.layout_count, 2, "hd + 720p recomputes");
    let info = ui.screen_info("menu").unwrap();
    let _ = layout_of(&api, "menu", [1280.0, 720.0], &mut shaper);
    let info2 = ui.screen_info("menu").unwrap();
    assert_eq!(info2.layout_count, info.layout_count, "same viewport = cache hit");
    assert!(info2.layout_cache_hits > info.layout_cache_hits);

    // Draw list: non-empty geometry with text glyphs and 2 batches at least.
    let draw = ui
        .draw_list("menu", [1920.0, 1080.0], 1.0, &mut shaper)
        .expect("draw");
    assert!(draw.vertex_count() > 0);
    assert!(draw.index_count() > 0);
    assert!(draw.glyph_quads > 0, "text glyphs drawn");

    // Cached frame path via access(): second draw hits the cache.
    {
        let mut screen = ui.access("menu").expect("access");
        let list = screen.draw([1920.0, 1080.0], 1.0, &mut shaper);
        assert!(list.vertex_count() > 0);
    }
    let (builds_before, hits_before) = ui.access("menu").unwrap().draw_counters();
    for _ in 0..3 {
        let mut screen = ui.access("menu").unwrap();
        let list = screen.draw([1920.0, 1080.0], 1.0, &mut shaper);
        assert!(list.vertex_count() > 0);
    }
    let (builds_after, hits_after) = ui.access("menu").unwrap().draw_counters();
    assert_eq!(builds_after, builds_before, "no rebuild on cached frames");
    assert_eq!(hits_after, hits_before + 3);

    // Unknown screen is a clean error.
    assert!(matches!(
        ui.tree("nope"),
        Err(gwe_lua_api::LuaUiError::ScreenNotFound(_))
    ));
    assert!(matches!(
        ui.access("nope"),
        Err(gwe_lua_api::LuaUiError::ScreenNotFound(_))
    ));
}

#[test]
fn click_button_invokes_callback_and_emits_named_action() {
    let vfs = TempVfs::new("click");
    vfs.write_script("scripts/menu_mod/main.lua", MENU_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("menu_mod", "scripts/menu_mod/main.lua")
        .unwrap();
    let mut shaper = shaper();
    let layout = layout_of(&api, "menu", [1920.0, 1080.0], &mut shaper);
    let button = api.ui().node_id("menu", "start_button").expect("button id");
    let center = layout.rect(button).center();

    let result = click_at(&api, "menu", center);
    assert!(has_click(&result, "start_button"), "{:?}", result.actions);
    assert_eq!(result.callbacks, 1, "on_click callback invoked");
    assert_eq!(result.callback_errors, 0);

    // Callback side effects: command + runtime set_text.
    let commands = api.take_commands();
    assert_eq!(
        commands,
        vec![GweCommand::Log {
            msg: "start clicked 2".to_owned()
        }]
    );
    assert_eq!(eval_f64(&api, "return menu_mod.version"), 2.0);
    let tree = api.ui().tree("menu").unwrap();
    let title = api.ui().node_id("menu", "title").unwrap();
    assert!(matches!(
        &tree.node(title).kind,
        NodeKind::Text(t) if t == "Started v2"
    ));
    let stats = api.ui().stats();
    assert_eq!(stats.callbacks, 1);
    assert_eq!(stats.callback_errors, 0);
    assert_eq!(stats.events, 3, "move + down + up");
    assert!(stats.actions >= 1);

    // Clicking empty space emits no click on the button.
    let empty = click_at(&api, "menu", [1900.0, 1060.0]);
    assert!(!has_click(&empty, "start_button"));
}

const WIDGETS_SCRIPT: &str = r##"
local mod = { volume = 50, flag = false, tab = 0, clicks = 0 }

gwe.ui.screen("widgets", function(v)
    v:view({ direction = "column", gap = 8, width = "100%", height = "100%" }, function(root)
        root:button("Go", {
            id = "go",
            width = 120,
            height = 36,
            on_click = function(screen, id)
                mod.clicks = mod.clicks + 1
                gwe.command("log", "go clicked " .. mod.clicks)
            end,
        })
        root:text({ id = "status_text", text = "init", font_size = 14 })
        root:slider({
            id = "vol",
            min = 0,
            max = 100,
            value = 50,
            step = 5,
            width = 240,
            height = 24,
            on_change = function(screen, id, value)
                mod.volume = value
                gwe.ui.set_text(screen, "status_text", "vol " .. tostring(value))
            end,
        })
        root:checkbox({
            id = "flag",
            text = "Flag",
            checked = false,
            width = 200,
            height = 24,
            on_change = function(screen, id, checked)
                mod.flag = checked
                gwe.command("log", "flag " .. tostring(checked))
            end,
        })
        root:tabs({
            id = "tabs",
            tabs = { "Alpha", "Beta", "Gamma" },
            active = 0,
            height = 36,
            on_tab = function(screen, id, index)
                mod.tab = index
                gwe.command("log", "tab " .. tostring(index))
            end,
        })
    end)
end)

return mod
"##;

#[test]
fn slider_checkbox_tabs_events_and_runtime_setters() {
    let vfs = TempVfs::new("widgets");
    vfs.write_script("scripts/widgets_mod/main.lua", WIDGETS_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("widgets_mod", "scripts/widgets_mod/main.lua")
        .unwrap();
    let mut shaper = shaper();
    let layout = layout_of(&api, "widgets", [1920.0, 1080.0], &mut shaper);
    let ui = api.ui();

    // ---- slider drag: press at 75% of the track → quantised value 75 -----
    let vol = ui.node_id("widgets", "vol").unwrap();
    let vol_rect = layout.rect(vol);
    let x = vol_rect.x + vol_rect.w * 0.75;
    let y = vol_rect.center()[1];
    ui.send_event(
        "widgets",
        UiEvent::PointerMove { x, y },
    )
    .unwrap();
    let down = ui
        .send_event(
            "widgets",
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        )
        .unwrap();
    assert!(
        has_action(&down, "vol", |a| matches!(a, UiAction::ValueChanged(_, v) if approx(*v, 75.0, 1.0))),
        "slider down should emit ValueChanged ~75: {:?}",
        down.actions
    );
    assert_eq!(down.callbacks, 1, "on_change invoked on drag start");
    assert!(approx(eval_f64(&api, "return widgets_mod.volume") as f32, 75.0, 1.0));
    let up = ui
        .send_event(
            "widgets",
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        )
        .unwrap();
    assert_eq!(up.callbacks, 0);
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_text('widgets', 'status_text')"),
        "vol 75".to_owned()
    );
    assert!((eval_f64(&api, "return gwe.ui.get_value('widgets', 'vol')") as f32 - 75.0).abs() <= 1.0);

    // Runtime slider setter from Lua.
    assert!(eval_bool(&api, "return gwe.ui.set_value('widgets', 'vol', 20)"));
    assert_eq!(eval_f64(&api, "return gwe.ui.get_value('widgets', 'vol')"), 20.0);
    let tree = ui.tree("widgets").unwrap();
    assert_eq!(tree.slider_value(vol), Some(20.0));
    assert!(!eval_bool(&api, "return gwe.ui.set_value('widgets', 'vol', 20)"));

    // ---- checkbox click toggles and falls back to on_change ---------------
    let layout = layout_of(&api, "widgets", [1920.0, 1080.0], &mut shaper);
    let flag = ui.node_id("widgets", "flag").unwrap();
    let flag_center = layout.rect(flag).center();
    let result = click_at(&api, "widgets", flag_center);
    assert!(
        has_action(&result, "flag", |a| matches!(a, UiAction::Checked(_, true))),
        "{:?}",
        result.actions
    );
    assert_eq!(result.callbacks, 1, "checkbox on_change callback");
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "flag true".to_owned()
        }]
    );
    assert!(eval_bool(&api, "return widgets_mod.flag"));
    assert!(eval_bool(&api, "return gwe.ui.get_checked('widgets', 'flag')"));
    // set_checked from Lua.
    assert!(eval_bool(&api, "return gwe.ui.set_checked('widgets', 'flag', false)"));
    assert!(!eval_bool(&api, "return gwe.ui.get_checked('widgets', 'flag')"));

    // ---- tabs: click the third tab (index 2) -------------------------------
    let layout = layout_of(&api, "widgets", [1920.0, 1080.0], &mut shaper);
    let tabs = ui.node_id("widgets", "tabs").unwrap();
    let tabs_rect = layout.rect(tabs);
    let third = [
        tabs_rect.x + tabs_rect.w * (2.5 / 3.0),
        tabs_rect.center()[1],
    ];
    let result = click_at(&api, "widgets", third);
    assert!(
        has_action(&result, "tabs", |a| matches!(a, UiAction::TabChanged(_, 2))),
        "{:?}",
        result.actions
    );
    assert_eq!(result.callbacks, 1, "on_tab callback");
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "tab 2".to_owned()
        }]
    );
    assert_eq!(eval_f64(&api, "return widgets_mod.tab"), 2.0);
    assert_eq!(eval_f64(&api, "return gwe.ui.get_tabs_active('widgets', 'tabs')"), 2.0);
    assert!(eval_bool(&api, "return gwe.ui.set_tabs_active('widgets', 'tabs', 1)"));
    assert_eq!(eval_f64(&api, "return gwe.ui.get_tabs_active('widgets', 'tabs')"), 1.0);

    // ---- set_text / set_enabled / set_visible / get_* -----------------------
    assert!(eval_bool(&api, "return gwe.ui.set_text('widgets', 'status_text', 'changed')"));
    assert_eq!(
        eval_str(&api, "return gwe.ui.get_text('widgets', 'status_text')"),
        "changed".to_owned()
    );
    assert!(eval_bool(&api, "return gwe.ui.get_enabled('widgets', 'go')"));
    assert!(eval_bool(&api, "return gwe.ui.set_enabled('widgets', 'go', false)"));
    assert!(!eval_bool(&api, "return gwe.ui.get_enabled('widgets', 'go')"));
    // Disabled button ignores clicks.
    let go = ui.node_id("widgets", "go").unwrap();
    let result = click_at(&api, "widgets", layout.rect(go).center());
    assert!(!has_click(&result, "go"), "disabled button must not click");
    assert_eq!(result.callbacks, 0);
    assert!(eval_bool(&api, "return gwe.ui.set_enabled('widgets', 'go', true)"));
    let result = click_at(&api, "widgets", layout.rect(go).center());
    assert!(has_click(&result, "go"));
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "go clicked 1".to_owned()
        }]
    );

    // set_visible hides the node from layout/hit-testing.
    assert!(eval_bool(&api, "return gwe.ui.set_visible('widgets', 'go', false)"));
    assert!(!eval_bool(&api, "return gwe.ui.get_visible('widgets', 'go')"));
    let layout2 = layout_of(&api, "widgets", [1920.0, 1080.0], &mut shaper);
    assert!(!layout2.is_visible(go));
    let result = click_at(&api, "widgets", layout2.rect(go).center());
    assert!(!has_click(&result, "go"));
    assert_eq!(
        api.eval("return gwe.ui.get_text('widgets', 'missing')").unwrap(),
        gwe_lua_api::ScriptValue::Nil
    );
    // Unknown node/screen setters return false, not errors.
    assert!(!eval_bool(&api, "return gwe.ui.set_text('widgets', 'missing', 'x')"));
    assert!(!eval_bool(&api, "return gwe.ui.set_text('no_screen', 'go', 'x')"));
    assert!(eval_bool(&api, "return gwe.ui.set_visible('widgets', 'go', true)"));
}

const LLIST_SCRIPT: &str = r##"
local mod = { selected = -1, dismissals = 0, ok = 0, under = 0 }

gwe.ui.screen("list_screen", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:button("Under", {
            id = "under_button",
            anchor = "top_left",
            offset_x = 20,
            offset_y = 20,
            width = 140,
            height = 36,
            on_click = function(screen, id)
                mod.under = mod.under + 1
                gwe.command("log", "under clicked")
            end,
        })
        local items = {}
        for i = 1, 1000 do
            items[i] = "row " .. i
        end
        root:virtual_list({
            id = "list",
            anchor = "top_left",
            offset_x = 20,
            offset_y = 80,
            width = 400,
            height = 260,
            row_height = 20,
            items = items,
            on_select = function(screen, id, row)
                mod.selected = row
                gwe.command("log", "row " .. tostring(row))
            end,
        })
        root:scroll({
            id = "sc",
            anchor = "top_left",
            offset_x = 20,
            offset_y = 360,
            width = 400,
            height = 100,
        }, function(sc)
            for i = 1, 30 do
                sc:text("line " .. i, { font_size = 14 })
            end
        end)
        root:tooltip({
            id = "tip",
            text = "Tip",
            visible = false,
            delay = 0.2,
            anchor = "bottom_right",
            offset_x = 10,
            offset_y = 10,
        })
        root:modal({
            id = "modal",
            open = false,
            close_on_backdrop = true,
            anchor = "top_left",
            width = "100%",
            height = "100%",
            on_dismiss = function(screen, id)
                mod.dismissals = mod.dismissals + 1
                gwe.ui.set_modal_open(screen, "modal", false)
            end,
        }, function(m)
            m:view({
                anchor = "center",
                width = 320,
                height = 180,
                background = "#181c24",
            }, function(box)
                box:button("OK", {
                    id = "modal_ok",
                    anchor = "center",
                    width = 120,
                    height = 36,
                    on_click = function(screen, id)
                        mod.ok = mod.ok + 1
                        gwe.ui.set_modal_open(screen, "modal", false)
                    end,
                })
            end)
        end)
    end)
end)

return mod
"##;

#[test]
fn virtual_list_scroll_modal_and_tooltip() {
    let vfs = TempVfs::new("list");
    vfs.write_script("scripts/list_mod/main.lua", LLIST_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("list_mod", "scripts/list_mod/main.lua")
        .unwrap();
    let mut shaper = shaper();
    let viewport = [1920.0, 1080.0];
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    let ui = api.ui();
    let list = ui.node_id("list_screen", "list").unwrap();
    let sc = ui.node_id("list_screen", "sc").unwrap();
    let modal = ui.node_id("list_screen", "modal").unwrap();
    let modal_ok = ui.node_id("list_screen", "modal_ok").unwrap();
    let tip = ui.node_id("list_screen", "tip").unwrap();
    let under = ui.node_id("list_screen", "under_button").unwrap();

    // ---- virtual list: 1000 rows, only visible rows drawn -------------------
    let list_rect = layout.rect(list);
    assert!(approx(list_rect.w, 400.0, 0.5));
    assert!(approx(list_rect.h, 260.0, 0.5));
    let draw = ui
        .draw_list("list_screen", viewport, 1.0, &mut shaper)
        .expect("draw");
    let glyphs = draw.glyph_quads;
    assert!(glyphs > 0, "visible rows have text glyphs");
    assert!(
        glyphs < 500,
        "only ~13 of 1000 rows may be drawn, got {glyphs} glyph quads"
    );

    // Wheel scroll inside the virtual list emits Scrolled and moves offset.
    ui.send_event(
        "list_screen",
        UiEvent::PointerMove {
            x: list_rect.center()[0],
            y: list_rect.center()[1],
        },
    )
    .unwrap();
    let wheel = ui
        .send_event("list_screen", UiEvent::Wheel { delta_y: 100.0 })
        .unwrap();
    assert!(
        has_action(&wheel, "list", |a| matches!(a, UiAction::Scrolled(_))),
        "{:?}",
        wheel.actions
    );
    let tree = ui.tree("list_screen").unwrap();
    let offset = tree.scroll_offset(list).unwrap();
    assert!(approx(offset, 100.0, 0.5), "offset after wheel: {offset}");

    // set_offset / get_offset from Lua (virtual list + scroll container).
    assert!(eval_bool(&api, "return gwe.ui.set_offset('list_screen', 'list', 500)"));
    assert_eq!(eval_f64(&api, "return gwe.ui.get_offset('list_screen', 'list')"), 500.0);
    let sc_rect = layout.rect(sc);
    ui.send_event(
        "list_screen",
        UiEvent::PointerMove {
            x: sc_rect.center()[0],
            y: sc_rect.center()[1],
        },
    )
    .unwrap();
    let wheel = ui
        .send_event("list_screen", UiEvent::Wheel { delta_y: 60.0 })
        .unwrap();
    assert!(has_action(&wheel, "sc", |a| matches!(a, UiAction::Scrolled(_))));
    let offset = ui.tree("list_screen").unwrap().scroll_offset(sc).unwrap();
    assert!(approx(offset, 60.0, 0.5), "scroll offset: {offset}");
    assert!(eval_bool(&api, "return gwe.ui.set_offset('list_screen', 'sc', 0)"));
    // set_list_len / set_list_items on the virtual list.
    assert!(eval_bool(&api, "return gwe.ui.set_list_len('list_screen', 'list', 5)"));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_list_items('list_screen', 'list', { 'a', 'b', 'c' })"
    ));
    let tree = ui.tree("list_screen").unwrap();
    assert_eq!(
        tree.node(list).virtual_list().unwrap().items,
        vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
    );

    // Row click selects a row and invokes on_select.
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    let list_rect = layout.rect(list);
    let row_point = [list_rect.center()[0], list_rect.y + 10.0];
    let result = click_at(&api, "list_screen", row_point);
    assert!(
        has_action(&result, "list", |a| matches!(a, UiAction::RowClicked(_, 0))),
        "{:?}",
        result.actions
    );
    assert_eq!(result.callbacks, 1);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "row 0".to_owned()
        }]
    );

    // ---- modal: closed → underlying button clickable ------------------------
    assert!(!layout.is_visible(modal));
    assert_eq!(ui.tree("list_screen").unwrap().modal_open(modal), Some(false));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    let under_center = layout.rect(under).center();
    let result = click_at(&api, "list_screen", under_center);
    assert!(has_click(&result, "under_button"), "{:?}", result.actions);
    assert_eq!(eval_f64(&api, "return list_mod.under"), 1.0);
    api.take_commands();

    // Open modal from Lua: layout invalidated, modal visible.
    assert!(eval_bool(&api, "return gwe.ui.set_modal_open('list_screen', 'modal', true)"));
    assert!(eval_bool(&api, "return gwe.ui.get_modal_open('list_screen', 'modal')"));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    assert!(layout.is_visible(modal));
    assert!(layout.is_visible(modal_ok));
    assert!(approx(layout.rect(modal).w, 1920.0, 0.5));
    assert!(approx(layout.rect(modal).h, 1080.0, 0.5));

    // Clicking the underlying button hits the backdrop → Dismiss + on_dismiss.
    let under_center = layout.rect(under).center();
    let result = click_at(&api, "list_screen", under_center);
    assert!(!has_click(&result, "under_button"));
    assert!(
        has_action(&result, "modal", |a| matches!(a, UiAction::Dismiss(_))),
        "{:?}",
        result.actions
    );
    assert_eq!(result.callbacks, 1, "on_dismiss callback");
    assert_eq!(eval_f64(&api, "return list_mod.dismissals"), 1.0);
    assert_eq!(eval_f64(&api, "return list_mod.under"), 1.0);
    // on_dismiss closed the modal again.
    assert!(!ui.tree("list_screen").unwrap().modal_open(modal).unwrap());

    // Reopen, click the modal's OK button.
    assert!(eval_bool(&api, "return gwe.ui.set_modal_open('list_screen', 'modal', true)"));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    let ok_center = layout.rect(modal_ok).center();
    let result = click_at(&api, "list_screen", ok_center);
    assert!(has_click(&result, "modal_ok"), "{:?}", result.actions);
    assert_eq!(result.callbacks, 1);
    assert_eq!(eval_f64(&api, "return list_mod.ok"), 1.0);
    assert!(!ui.tree("list_screen").unwrap().modal_open(modal).unwrap());

    // Reopen, Escape → Dismiss(modal) + on_dismiss.
    assert!(eval_bool(&api, "return gwe.ui.set_modal_open('list_screen', 'modal', true)"));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    let key = ui
        .send_event(
            "list_screen",
            UiEvent::Key {
                key: UiKey::Escape,
                pressed: true,
            },
        )
        .unwrap();
    assert!(has_action(&key, "modal", |a| matches!(a, UiAction::Dismiss(_))));
    assert_eq!(key.callbacks, 1);
    assert_eq!(eval_f64(&api, "return list_mod.dismissals"), 2.0);
    assert!(!ui.tree("list_screen").unwrap().modal_open(modal).unwrap());
    let _ = layout;

    // ---- tooltip: flag-controlled + hover delay -----------------------------
    assert!(eval_bool(&api, "return gwe.ui.set_tooltip_visible('list_screen', 'tip', true)"));
    assert!(eval_bool(&api, "return gwe.ui.get_tooltip_visible('list_screen', 'tip')"));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    assert!(layout.is_visible(tip));
    assert!(eval_bool(&api, "return gwe.ui.set_tooltip_visible('list_screen', 'tip', false)"));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    assert!(!layout.is_visible(tip));

    // Hover delay driven by advance(): pointer over the root, 0.25s > 0.2s.
    ui.send_event(
        "list_screen",
        UiEvent::PointerMove { x: 5.0, y: 5.0 },
    )
    .unwrap();
    assert!(ui.advance("list_screen", 0.25).unwrap());
    let tree = ui.tree("list_screen").unwrap();
    assert_eq!(tree.tooltip_visible(tip), Some(true));
    let layout = layout_of(&api, "list_screen", viewport, &mut shaper);
    assert!(layout.is_visible(tip));
}

const RELOAD_V1: &str = r##"
local mod = { version = 1 }

gwe.ui.screen("menu", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "label", text = "Version A" })
        root:button("Act", {
            id = "act",
            width = 120,
            height = 36,
            on_click = function(screen, id)
                gwe.command("log", "v1")
            end,
        })
    end)
end)

return mod
"##;

fn reload_variant(label: &str, log_msg: &str) -> String {
    RELOAD_V1
        .replace("Version A", label)
        .replace("\"v1\"", &format!("\"{log_msg}\""))
}

fn click_act_and_take_log(api: &LuaApi, layout: &UiLayout) -> Vec<GweCommand> {
    let ui = api.ui();
    let act = ui.node_id("menu", "act").expect("act node");
    let result = click_at(api, "menu", layout.rect(act).center());
    assert!(has_click(&result, "act"), "act must click: {:?}", result.actions);
    assert_eq!(result.callback_errors, 0);
    api.take_commands()
}

#[test]
fn hot_reload_rebuilds_and_rolls_back_tree_and_callbacks() {
    let vfs = TempVfs::new("reload");
    let script_path = "scripts/menu_mod/main.lua";
    vfs.write_script(script_path, RELOAD_V1);
    let api = vfs.open();
    api.load_module_vfs("menu_mod", script_path).unwrap();
    let mut shaper = shaper();
    let viewport = [1920.0, 1080.0];
    let ui = api.ui();

    let layout = layout_of(&api, "menu", viewport, &mut shaper);
    assert_eq!(texts(&ui.tree("menu").unwrap()), vec!["Version A", "Act"]);
    assert_eq!(
        click_act_and_take_log(&api, &layout),
        vec![GweCommand::Log {
            msg: "v1".to_owned()
        }]
    );

    // ---- v2: valid reload swaps tree and callbacks -------------------------
    vfs.write_script(script_path, &reload_variant("Version B", "v2"));
    ui.reload_screen("menu").expect("reload v2");
    let layout = layout_of(&api, "menu", viewport, &mut shaper);
    assert_eq!(texts(&ui.tree("menu").unwrap()), vec!["Version B", "Act"]);
    assert_eq!(
        click_act_and_take_log(&api, &layout),
        vec![GweCommand::Log {
            msg: "v2".to_owned()
        }]
    );
    assert_eq!(ui.stats().reloads, 1);

    // ---- syntax error: rollback, old tree + callbacks stay ------------------
    vfs.write_script(script_path, "gwe.ui.screen(\"menu\", function(v)");
    let error = ui.reload_screen("menu").expect_err("syntax error must fail");
    assert!(matches!(error, gwe_lua_api::LuaUiError::ReloadFailed(_)), "{error:?}");
    assert_eq!(ui.stats().reload_errors, 1);
    let layout = layout_of(&api, "menu", viewport, &mut shaper);
    assert_eq!(texts(&ui.tree("menu").unwrap()), vec!["Version B", "Act"]);
    assert_eq!(
        click_act_and_take_log(&api, &layout),
        vec![GweCommand::Log {
            msg: "v2".to_owned()
        }]
    );

    // ---- runtime error after a successful build: tree + callbacks rolled back
    vfs.write_script(
        script_path,
        r##"
gwe.ui.screen("menu", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "label", text = "Broken" })
        root:button("Broken", {
            id = "act",
            width = 120,
            height = 36,
            on_click = function(screen, id)
                gwe.command("log", "broken")
            end,
        })
    end)
end)
error("boom after build")
"##,
    );
    let error = ui.reload_screen("menu").expect_err("runtime error must fail");
    match &error {
        gwe_lua_api::LuaUiError::ReloadFailed(message) => {
            assert!(message.contains("boom after build"), "{message}")
        }
        other => panic!("unexpected error {other:?}"),
    }
    assert_eq!(ui.stats().reload_errors, 2);
    let layout = layout_of(&api, "menu", viewport, &mut shaper);
    assert_eq!(
        texts(&ui.tree("menu").unwrap()),
        vec!["Version B", "Act"],
        "tree rolled back to v2"
    );
    assert_eq!(
        click_act_and_take_log(&api, &layout),
        vec![GweCommand::Log {
            msg: "v2".to_owned()
        }],
        "callbacks rolled back to v2"
    );

    // ---- v3: recovers after failures ----------------------------------------
    vfs.write_script(script_path, &reload_variant("Version C", "v3"));
    ui.reload_screen("menu").expect("reload v3");
    assert_eq!(ui.stats().reloads, 2);
    let layout = layout_of(&api, "menu", viewport, &mut shaper);
    assert_eq!(texts(&ui.tree("menu").unwrap()), vec!["Version C", "Act"]);
    assert_eq!(
        click_act_and_take_log(&api, &layout),
        vec![GweCommand::Log {
            msg: "v3".to_owned()
        }]
    );

    // ---- unload screen removes it and its callbacks -------------------------
    assert!(ui.unload_screen("menu"));
    assert!(!ui.has_screen("menu"));
    assert_eq!(ui.stats().reloads, 2);
}

const MODULE_V1: &str = r##"
local mod = { version = 1 }

gwe.ui.screen("mod_screen", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "label", text = "Mod A" })
        root:button("Act", {
            id = "act",
            width = 120,
            height = 36,
            on_click = function(screen, id)
                gwe.command("log", "mod A")
            end,
        })
    end)
end)

function mod.on_load() end
function mod.on_unload() end
return mod
"##;

#[test]
fn module_reload_rolls_back_ui_screen_on_failure() {
    let vfs = TempVfs::new("module_reload");
    let script_path = "scripts/mod_ui/main.lua";
    vfs.write_script(script_path, MODULE_V1);
    let api = vfs.open();
    api.load_module_vfs("mod_ui", script_path).unwrap();
    let ui = api.ui();
    let mut shaper = shaper();
    let viewport = [1920.0, 1080.0];
    let layout = layout_of(&api, "mod_screen", viewport, &mut shaper);
    let act = ui.node_id("mod_screen", "act").unwrap();
    let result = click_at(&api, "mod_screen", layout.rect(act).center());
    assert!(has_click(&result, "act"));
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "mod A".to_owned()
        }]
    );

    // New module builds "Mod B" then fails in on_load: module + screen roll back.
    let broken_on_load = r##"
local mod = { version = 2 }

gwe.ui.screen("mod_screen", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "label", text = "Mod B" })
        root:button("Act", {
            id = "act",
            width = 120,
            height = 36,
            on_click = function(screen, id)
                gwe.command("log", "mod B")
            end,
        })
    end)
end)

function mod.on_load() error("boom on_load") end
return mod
"##;
    vfs.write_script(script_path, broken_on_load);
    let error = api.reload_module_vfs("mod_ui", script_path).unwrap_err();
    assert!(matches!(error, LuaApiError::Script(_)), "{error:?}");
    let layout = layout_of(&api, "mod_screen", viewport, &mut shaper);
    assert_eq!(
        texts(&ui.tree("mod_screen").unwrap()),
        vec!["Mod A", "Act"],
        "screen rolled back after failed module reload"
    );
    let result = click_at(&api, "mod_screen", layout.rect(act).center());
    assert!(has_click(&result, "act"));
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "mod A".to_owned()
        }],
        "callbacks rolled back after failed module reload"
    );

    // Valid v3 module reload replaces the screen (and its callbacks).
    let v3 = broken_on_load
        .replace("Mod B", "Mod C")
        .replace("\"mod B\"", "\"mod C\"")
        .replace("function mod.on_load() error(\"boom on_load\") end", "function mod.on_load() end");
    vfs.write_script(script_path, &v3);
    api.reload_module_vfs("mod_ui", script_path).unwrap();
    let layout = layout_of(&api, "mod_screen", viewport, &mut shaper);
    assert_eq!(texts(&ui.tree("mod_screen").unwrap()), vec!["Mod C", "Act"]);
    let act = ui.node_id("mod_screen", "act").unwrap();
    let result = click_at(&api, "mod_screen", layout.rect(act).center());
    assert!(has_click(&result, "act"));
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "mod C".to_owned()
        }]
    );
}

const THEME_SCRIPT: &str = r##"
gwe.ui.theme("custom", {
    primary = "#ff0000",
    accent = "#00ff00",
    font_family = "DroidSans",
    font_size_body = 18,
    spacing_md = 20,
    radius_small = 6,
    tokens = { font_size_small = 11 },
})

gwe.ui.screen("themed", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "label", text = "Themed" })
        root:button("B", { id = "btn", width = 100, height = 30 })
    end)
end)
"##;

#[test]
fn theme_tokens_from_lua_apply_and_can_change_at_runtime() {
    let vfs = TempVfs::new("theme");
    vfs.write_script("scripts/theme_ui/main.lua", THEME_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("theme_ui", "scripts/theme_ui/main.lua")
        .unwrap();
    let ui = api.ui();
    let theme = ui.theme();
    assert_eq!(theme.tokens.primary, Color::from_rgb8(255, 0, 0));
    assert_eq!(theme.tokens.accent, Color::from_rgb8(0, 255, 0));
    assert_eq!(theme.tokens.font_family, "DroidSans");
    assert_eq!(theme.tokens.font_size_body, 18.0);
    assert_eq!(theme.tokens.font_size_small, 11.0, "nested tokens table");
    assert_eq!(theme.tokens.spacing_md, 20.0);
    assert_eq!(theme.tokens.radius_small, 6.0);

    // Node resolved styles pick up the theme tokens.
    let mut shaper = shaper();
    let tree = ui.tree("themed").unwrap();
    let label = ui.node_id("themed", "label").unwrap();
    let resolved = tree.theme().resolve(tree.node(label));
    assert_eq!(resolved.font_size, 18.0);
    assert_eq!(resolved.family, "DroidSans");
    let btn = ui.node_id("themed", "btn").unwrap();
    let button_style = tree.theme().resolve(tree.node(btn));
    assert_eq!(button_style.padding.left, 20.0, "button padding uses spacing_md");
    assert_eq!(button_style.radius, 6.0);
    assert_eq!(
        button_style.background,
        Some(theme.tokens.surface_alt),
        "button normal background"
    );

    // Layout + revision bumps when the theme changes at runtime.
    let layout = layout_of(&api, "themed", [1920.0, 1080.0], &mut shaper);
    assert_eq!(layout.rect(btn).h, 30.0);
    let before = ui.screen_info("themed").unwrap();

    assert!(eval_bool(
        &api,
        "return gwe.ui.set_theme({ accent = '#0000ff', font_size_body = 21, font_family = 'DroidSans' })"
    ));
    let theme = ui.theme();
    assert_eq!(theme.tokens.accent, Color::from_rgb8(0, 0, 255));
    assert_eq!(theme.tokens.font_size_body, 21.0);
    assert_eq!(theme.tokens.primary, Color::from_rgb8(255, 0, 0), "untouched token kept");
    let tree = ui.tree("themed").unwrap();
    assert_eq!(tree.theme().resolve(tree.node(label)).font_size, 21.0);
    let _ = layout_of(&api, "themed", [1920.0, 1080.0], &mut shaper);
    let after = ui.screen_info("themed").unwrap();
    assert_eq!(
        after.layout_count,
        before.layout_count + 1,
        "theme change invalidates the cached layout"
    );

    // Named theme storage: theme(name, tokens) then set_theme(name).
    assert!(eval_bool(
        &api,
        "gwe.ui.theme('dark', { primary = '#123456' }); return true"
    ));
    assert_eq!(ui.theme().tokens.primary, Color::from_rgb8(0x12, 0x34, 0x56));
    assert!(eval_bool(&api, "gwe.ui.theme('other', { primary = '#abcdef' }); return gwe.ui.set_theme('dark')"));
    assert_eq!(ui.theme().tokens.primary, Color::from_rgb8(0x12, 0x34, 0x56));
    assert_eq!(ui.theme().tokens.accent, Color::from_rgb8(0, 0, 255));
}

const ERR_CALLBACK_SCRIPT: &str = r##"
gwe.ui.screen("err", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:button("Bad", {
            id = "bad",
            anchor = "top_left",
            offset_x = 10,
            offset_y = 10,
            width = 120,
            height = 36,
            on_click = function(screen, id)
                error("callback boom")
            end,
        })
        root:button("Good", {
            id = "good",
            anchor = "top_left",
            offset_x = 10,
            offset_y = 60,
            width = 120,
            height = 36,
            on_click = function(screen, id)
                gwe.command("log", "good")
            end,
        })
    end)
end)
"##;

#[test]
fn failing_callback_is_counted_and_does_not_panic() {
    let vfs = TempVfs::new("cb_error");
    vfs.write_script("scripts/err_ui/main.lua", ERR_CALLBACK_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("err_ui", "scripts/err_ui/main.lua")
        .unwrap();
    let ui = api.ui();
    let mut shaper = shaper();
    let layout = layout_of(&api, "err", [1280.0, 720.0], &mut shaper);
    let bad = ui.node_id("err", "bad").unwrap();
    let good = ui.node_id("err", "good").unwrap();

    let result = click_at(&api, "err", layout.rect(bad).center());
    assert_eq!(result.callback_errors, 1, "callback error reported");
    assert_eq!(result.callbacks, 0);
    assert_eq!(ui.stats().callback_errors, 1);
    assert_eq!(ui.stats().callbacks, 0);

    // The VM and the screen keep working after a callback error.
    let result = click_at(&api, "err", layout.rect(good).center());
    assert!(has_click(&result, "good"));
    assert_eq!(result.callbacks, 1);
    assert_eq!(result.callback_errors, 0);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "good".to_owned()
        }]
    );
}

#[test]
fn declarative_handle_manual_callbacks_and_build_errors() {
    let vfs = TempVfs::new("decl");
    vfs.write_script(
        "scripts/decl_ui/main.lua",
        r##"
local s = gwe.ui.screen("decl")
s:view({ width = "100%", height = "100%" }, function(root)
    root:text({ id = "label", text = "Declarative" })
    root:button("Manual", { id = "manual", anchor = "top_left", width = 120, height = 36 })
end)
s:on_click("manual", function(screen, id)
    gwe.command("log", "manual from handle")
end)
return {}
"##,
    );
    let api = vfs.open();
    api.load_module_vfs("decl_ui", "scripts/decl_ui/main.lua")
        .unwrap();
    let ui = api.ui();
    assert_eq!(ui.screen_names(), vec!["decl".to_owned()]);
    let tree = ui.tree("decl").unwrap();
    assert!(texts(&tree).contains(&"Declarative".to_owned()));
    let mut shaper = shaper();
    let layout = layout_of(&api, "decl", [1280.0, 720.0], &mut shaper);
    let manual = ui.node_id("decl", "manual").unwrap();
    let result = click_at(&api, "decl", layout.rect(manual).center());
    assert!(has_click(&result, "manual"));
    assert_eq!(result.callbacks, 1);
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "manual from handle".to_owned()
        }]
    );

    // Build errors: duplicate node id → build aborted, not committed.
    vfs.write_script(
        "scripts/bad_ui/main.lua",
        r##"
gwe.ui.screen("bad", function(v)
    v:view({ width = "100%", height = "100%" }, function(root)
        root:text({ id = "dup", text = "one" })
        root:text({ id = "dup", text = "two" })
    end)
end)
return {}
"##,
    );
    let error = api
        .load_module_vfs("bad_ui", "scripts/bad_ui/main.lua")
        .unwrap_err();
    assert!(matches!(error, LuaApiError::Script(_)), "{error:?}");
    assert!(!ui.has_screen("bad"));
    assert!(ui.stats().build_errors >= 1);

    // Invalid prop (bad dimension) also aborts the build cleanly.
    vfs.write_script(
        "scripts/bad_props/main.lua",
        r##"
gwe.ui.screen("bad_props", function(v)
    v:view({ width = "not-a-size" })
end)
return {}
"##,
    );
    let error = api
        .load_module_vfs("bad_props", "scripts/bad_props/main.lua")
        .unwrap_err();
    assert!(matches!(error, LuaApiError::Script(_)), "{error:?}");
    assert!(!ui.has_screen("bad_props"));

    // Callback prop on an unnamed node is rejected.
    vfs.write_script(
        "scripts/bad_cb/main.lua",
        r##"
gwe.ui.screen("bad_cb", function(v)
    v:view({ width = "100%" }, function(root)
        root:button("X", { on_click = function() end })
    end)
end)
return {}
"##,
    );
    let error = api
        .load_module_vfs("bad_cb", "scripts/bad_cb/main.lua")
        .unwrap_err();
    assert!(matches!(error, LuaApiError::Script(_)), "{error:?}");
    assert!(!ui.has_screen("bad_cb"));

    // Missing parent id / unknown kinds surface as native errors, no panic.
    let error = api
        .eval("return gwe.ui._node_add(0, 'view', {})")
        .unwrap_err();
    assert!(matches!(error, LuaApiError::Script(_)), "{error:?}");
}

#[test]
fn screen_script_getters_setters_and_advance_from_lua() {
    let vfs = TempVfs::new("lua_api");
    vfs.write_script("scripts/api_ui/main.lua", WIDGETS_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("api_ui", "scripts/api_ui/main.lua")
        .unwrap();
    // The screen name is "widgets" (from the shared script).
    assert!(api.ui().has_screen("widgets"));
    assert!(eval_bool(&api, "return gwe.ui.get_value('widgets', 'vol') == 50"));
    assert!(!eval_bool(&api, "return gwe.ui.advance(0.016)"));
}

// ---- sample mod + real asset root -------------------------------------------

fn exercise_sample(api: &LuaApi, shaper: &mut TextShaper, viewport: [f32; 2]) {
    let ui = api.ui();
    assert_eq!(
        ui.screen_names(),
        vec!["hud".to_owned(), "ui_demo".to_owned()],
        "sample registers the ui_demo menu and the hud overlay"
    );
    let info = ui.screen_info("ui_demo").expect("ui_demo info");
    assert!(info.nodes >= 30, "demo tree nodes: {}", info.nodes);
    assert!(info.named_nodes >= 12, "named nodes: {}", info.named_nodes);
    assert_eq!(info.script.as_deref(), Some("scripts/ui_demo/main.lua"));

    let layout = layout_of(api, "ui_demo", viewport, shaper);
    let draw = ui
        .draw_list("ui_demo", viewport, 1.0, shaper)
        .expect("ui_demo draw");
    assert!(draw.vertex_count() > 0);
    assert!(draw.glyph_quads > 0);
    // 1000-row virtual list: only visible rows drawn.
    assert!(
        draw.glyph_quads < 1200,
        "1000-row list must be virtualised, glyph quads {}",
        draw.glyph_quads
    );

    // Start button: increments clicks, logs, updates status, opens modal.
    let start = ui.node_id("ui_demo", "start_button").unwrap();
    let result = click_at(api, "ui_demo", layout.rect(start).center());
    assert!(has_click(&result, "start_button"), "{:?}", result.actions);
    assert_eq!(result.callbacks, 1);
    assert_eq!(result.callback_errors, 0);
    let commands = api.take_commands();
    assert!(
        commands.iter().any(|c| matches!(c, GweCommand::Log { msg } if msg.contains("start clicked 1"))),
        "{commands:?}"
    );
    let modal = ui.node_id("ui_demo", "demo_modal").unwrap();
    let status = ui.node_id("ui_demo", "status_text").unwrap();
    let tree = ui.tree("ui_demo").unwrap();
    assert_eq!(tree.modal_open(modal), Some(true));
    assert_eq!(tree.node(status).text(), Some("Started x1"));

    let _ = layout_of(api, "ui_demo", viewport, shaper);

    // Modal open: Escape dismisses through on_dismiss callback.
    let esc = ui
        .send_event(
            "ui_demo",
            UiEvent::Key {
                key: UiKey::Escape,
                pressed: true,
            },
        )
        .unwrap();
    assert!(has_action(&esc, "demo_modal", |a| matches!(a, UiAction::Dismiss(_))));
    assert_eq!(esc.callbacks, 1);
    let tree = ui.tree("ui_demo").unwrap();
    assert_eq!(tree.modal_open(modal), Some(false));
    assert_eq!(tree.node(status).text(), Some("Modal dismissed"));

    // Tabs callback switches active tab.
    let layout = layout_of(api, "ui_demo", viewport, shaper);
    let tabs = ui.node_id("ui_demo", "main_tabs").unwrap();
    let tabs_rect = layout.rect(tabs);
    let result = click_at(
        api,
        "ui_demo",
        [
            tabs_rect.x + tabs_rect.w * (1.5 / 3.0),
            tabs_rect.center()[1],
        ],
    );
    assert!(has_action(&result, "main_tabs", |a| matches!(a, UiAction::TabChanged(_, 1))));
    assert_eq!(result.callbacks, 1);

    // Checkbox toggle callback.
    let check = ui.node_id("ui_demo", "hardcore_check").unwrap();
    let result = click_at(api, "ui_demo", layout.rect(check).center());
    assert!(has_action(&result, "hardcore_check", |a| matches!(a, UiAction::Checked(_, true))));
    assert_eq!(result.callbacks, 1);
    api.take_commands();

    // Hot reload of the screen keeps working.
    ui.reload_screen("ui_demo").expect("reload ui_demo");
    assert!(ui.has_screen("ui_demo"));
    let _ = layout_of(api, "ui_demo", viewport, shaper);
}

#[test]
fn sample_ui_demo_from_temp_vfs() {
    let vfs = TempVfs::new("sample");
    vfs.write_script("scripts/ui_demo/main.lua", SAMPLE_SOURCE);
    let api = vfs.open();
    api.load_module_vfs("ui_demo", "scripts/ui_demo/main.lua")
        .expect("load ui_demo sample");
    let mut shaper = shaper();
    exercise_sample(&api, &mut shaper, [1920.0, 1080.0]);
    exercise_sample_reload_and_layout_720(&api, &mut shaper);
}

fn exercise_sample_reload_and_layout_720(api: &LuaApi, shaper: &mut TextShaper) {
    // 1280x720 after reload.
    let ui = api.ui();
    let layout = layout_of(api, "ui_demo", [1280.0, 720.0], shaper);
    assert!(approx(layout.scale.scale, 2.0 / 3.0, 1e-4));
    let start = ui.node_id("ui_demo", "start_button").unwrap();
    assert!(layout.rect(start).right() <= 1280.01);
    let draw = ui
        .draw_list("ui_demo", [1280.0, 720.0], 1.0, shaper)
        .expect("draw 720p");
    assert!(draw.vertex_count() > 0);
}

#[test]
fn sample_ui_demo_on_real_asset_root() {
    let script = Path::new(REAL_ROOT).join("gamedata").join("scripts/ui_demo/main.lua");
    if !script.is_file() {
        eprintln!(
            "skipping real-root test: {} not found (copy samples/mods/ui_demo/main.lua there)",
            script.display()
        );
        return;
    }
    let api = LuaApi::open(REAL_ROOT, LuaApiConfig::new()).expect("open real asset root");
    let mut book = FontBook::new();
    let fonts = Path::new(REAL_ROOT).join("gamedata").join("fonts");
    let loaded = book.load_dir(&fonts).unwrap_or(0);
    if loaded == 0 || book.is_empty() {
        book.add("DroidSans", FONT_BYTES.to_vec());
    }
    let mut shaper = TextShaper::new(book);
    api.load_module_vfs("ui_demo", "scripts/ui_demo/main.lua")
        .expect("load ui_demo from real root");
    exercise_sample(&api, &mut shaper, [1920.0, 1080.0]);
    // The screen script path points into the real VFS and reloads from there.
    api.ui().reload_screen("ui_demo").expect("reload on real root");
}

#[test]
fn sample_hud_screen_updates_from_sim_tick_events() {
    let vfs = TempVfs::new("hud");
    vfs.write_script("scripts/ui_demo/main.lua", SAMPLE_SOURCE);
    let api = vfs.open();
    api.load_module_vfs("ui_demo", "scripts/ui_demo/main.lua")
        .expect("load ui_demo sample");
    let ui = api.ui();
    assert!(ui.has_screen("hud"), "sample registers the hud screen");
    // Host pushes sim_tick events and drains the VM (`--sim --ui-lua`).
    for _ in 0..5 {
        api.emit_batch([GweEvent::SimTick { tick: 5 }])
            .expect("emit sim_tick");
    }
    let report = api.tick(5, DrainBudget::UNLIMITED).expect("tick");
    assert_eq!(report.drain.events, 5);
    assert_eq!(report.drain.failed, 0);
    let tree = ui.tree("hud").expect("hud tree");
    let hud_tick = ui.node_id("hud", "hud_tick").expect("hud_tick node");
    assert_eq!(
        tree.node(hud_tick).text().unwrap_or_default(),
        "sim tick 5 | events 5"
    );
}

// ---- wave 12: rich runs, horizontal scroll, stacked modals, tooltip, atlas ---

const POLISH_SCRIPT: &str = r##"
local mod = { dismiss_a = 0, dismiss_b = 0 }

gwe.ui.screen("polish", function(v)
    v:view({
        direction = "column",
        gap = 8,
        padding = 12,
        width = "100%",
        height = "100%",
    }, function(root)
        root:text({
            id = "rich",
            font_size = 18,
            color = "#ffffff",
            runs = {
                { text = "Red", color = "#ff0000" },
                { text = " Gold", color = { 1, 0.8, 0.2 }, size_scale = 1.5, weight = 700 },
                " plain",
            },
        })
        root:scroll({
            id = "hscroll",
            horizontal = true,
            direction = "row",
            offset_x = 0,
            width = 240,
            height = 50,
        }, function(sc)
            for i = 1, 6 do
                sc:view({ width = 80, height = 36, background = "#223344" }, function(c)
                    c:text("C" .. i)
                end)
            end
        end)
        root:tooltip({
            id = "tip",
            lines = { "First line", "Second line" },
            visible = true,
            anchor = "bottom_right",
            offset_x = -60,
            offset_y = -40,
            width = 180,
        })
        root:modal({
            id = "modal_b",
            open = false,
            close_on_backdrop = true,
            anchor = "top_left",
            width = "100%",
            height = "100%",
            on_dismiss = function(screen, id)
                gwe.ui.set_modal_open(screen, "modal_b", false)
                mod.dismiss_b = mod.dismiss_b + 1
            end,
        }, function(m)
            m:view({ anchor = "center", width = 200, height = 120, background = "#181c24" }, function(box)
                box:button("B ok", { id = "modal_b_ok", width = 80, height = 32 })
            end)
        end)
        root:modal({
            id = "modal_a",
            open = false,
            close_on_backdrop = true,
            anchor = "top_left",
            width = "100%",
            height = "100%",
            on_dismiss = function(screen, id)
                gwe.ui.set_modal_open(screen, "modal_a", false)
                mod.dismiss_a = mod.dismiss_a + 1
            end,
        }, function(m)
            m:view({ anchor = "center", width = 200, height = 120, background = "#181c24" }, function(box)
                box:button("A ok", { id = "modal_a_ok", width = 80, height = 32 })
            end)
        end)
    end)
end)

return mod
"##;

fn draw_has_clip(draw: &gwe_ui::UiDrawList, rect: gwe_ui::Rect) -> bool {
    draw.clips.iter().any(|c| {
        approx(c.rect.x, rect.x, 0.01)
            && approx(c.rect.y, rect.y, 0.01)
            && approx(c.rect.w, rect.w, 0.01)
            && approx(c.rect.h, rect.h, 0.01)
    })
}

#[test]
fn rich_runs_horizontal_scroll_stacked_modals_tooltip_and_atlas() {
    let vfs = TempVfs::new("polish");
    vfs.write_script("scripts/polish/main.lua", POLISH_SCRIPT);
    let api = vfs.open();
    api.load_module_vfs("polish", "scripts/polish/main.lua")
        .expect("load polish module");
    let ui = api.ui();
    let mut shaper = shaper();
    let viewport = [1920.0, 1080.0];

    // ---- rich-text runs from props --------------------------------------
    let tree = ui.tree("polish").unwrap();
    let rich = ui.node_id("polish", "rich").unwrap();
    assert_eq!(tree.node(rich).text(), Some("Red Gold plain"));
    assert_eq!(tree.runs(rich).len(), 3);
    assert_eq!(tree.runs(rich)[0].color, Some(Color::rgb(1.0, 0.0, 0.0)));
    assert_eq!(tree.runs(rich)[1].color, Some(Color::rgb(1.0, 0.8, 0.2)));
    assert_eq!(tree.runs(rich)[1].size_scale, Some(1.5));
    assert_eq!(tree.runs(rich)[1].weight, Some(700));
    assert!(tree.runs(rich)[2].color.is_none());

    let _layout = layout_of(&api, "polish", viewport, &mut shaper);
    let draw = ui
        .draw_list("polish", viewport, 1.0, &mut shaper)
        .expect("polish draw");
    let has_glyph_color = |c: Color| {
        draw.vertices.iter().any(|v| {
            v.mode == MODE_TEXT
                && approx(v.color[0], c.r, 1e-3)
                && approx(v.color[1], c.g, 1e-3)
                && approx(v.color[2], c.b, 1e-3)
        })
    };
    assert!(has_glyph_color(Color::rgb(1.0, 0.0, 0.0)), "red run glyphs");
    assert!(
        has_glyph_color(Color::rgb(1.0, 0.8, 0.2)),
        "gold run glyphs"
    );
    assert!(has_glyph_color(Color::WHITE), "base-colour run glyphs");

    // Runtime set_runs / set_text from Lua.
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_runs('polish', 'rich', { { text = 'A', color = '#00ff00' }, { text = 'B', color = { 0, 0, 1 } } })"
    ));
    let tree = ui.tree("polish").unwrap();
    assert_eq!(tree.node(rich).text(), Some("AB"));
    assert_eq!(tree.runs(rich).len(), 2);
    assert_eq!(tree.runs(rich)[0].color, Some(Color::rgb(0.0, 1.0, 0.0)));
    assert_eq!(tree.runs(rich)[1].color, Some(Color::rgb(0.0, 0.0, 1.0)));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_text('polish', 'rich', 'plain again')"
    ));
    let tree = ui.tree("polish").unwrap();
    assert!(tree.runs(rich).is_empty());
    assert_eq!(tree.node(rich).text(), Some("plain again"));

    // ---- horizontal scroll ------------------------------------------------
    let hscroll = ui.node_id("polish", "hscroll").unwrap();
    let layout = layout_of(&api, "polish", viewport, &mut shaper);
    let hr = layout.rect(hscroll);
    // Border 1dp + 6 * 80 = 481 content width, viewport 240.
    assert!(
        approx(layout.scroll_content_x(hscroll), 481.0, 1.5),
        "horizontal content {}",
        layout.scroll_content_x(hscroll)
    );
    assert!(approx(layout.scroll_max_x(hscroll), 241.0, 1.5));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_offset_x('polish', 'hscroll', 120)"
    ));
    assert_eq!(
        eval_f64(&api, "return gwe.ui.get_offset_x('polish', 'hscroll')"),
        120.0
    );
    let layout = layout_of(&api, "polish", viewport, &mut shaper);
    assert!(approx(layout.scroll_offset_x(hscroll), 120.0, 0.01));
    let draw2 = ui
        .draw_list("polish", viewport, 1.0, &mut shaper)
        .expect("polish draw scrolled");
    assert!(
        draw_has_clip(&draw2, hr),
        "horizontal scroll emits its clip rect"
    );
    // Clamped at max; set_offset maps to the active (X) axis.
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_offset_x('polish', 'hscroll', 100000)"
    ));
    let layout = layout_of(&api, "polish", viewport, &mut shaper);
    assert!(approx(layout.scroll_offset_x(hscroll), 241.0, 1.5));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_offset('polish', 'hscroll', 40)"
    ));
    assert!(approx(
        eval_f64(&api, "return gwe.ui.get_offset('polish', 'hscroll')") as f32,
        40.0,
        0.01
    ));
    let layout = layout_of(&api, "polish", viewport, &mut shaper);
    assert!(approx(layout.scroll_offset_x(hscroll), 40.0, 0.01));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_offset_x('polish', 'hscroll', 0)"
    ));

    // ---- multi-line tooltip clamped into the viewport ---------------------
    let tip = ui.node_id("polish", "tip").unwrap();
    let tree = ui.tree("polish").unwrap();
    assert_eq!(tree.node(tip).text(), Some("First line\nSecond line"));
    let _layout = layout_of(&api, "polish", viewport, &mut shaper);
    let tip_rect = _layout.rect(tip);
    assert!(
        tip_rect.right() <= viewport[0] + 0.01,
        "tooltip clamped right {:?}",
        tip_rect
    );
    assert!(
        tip_rect.bottom() <= viewport[1] + 0.01,
        "tooltip clamped bottom {:?}",
        tip_rect
    );
    assert!(tip_rect.x >= 0.0 && tip_rect.y >= 0.0 && tip_rect.h > 20.0);

    // ---- modal stack ------------------------------------------------------
    let modal_a = ui.node_id("polish", "modal_a").unwrap();
    let modal_b = ui.node_id("polish", "modal_b").unwrap();
    assert!(!ui.has_open_modal("polish").unwrap());
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_modal_open('polish', 'modal_a', true)"
    ));
    assert!(eval_bool(
        &api,
        "return gwe.ui.set_modal_open('polish', 'modal_b', true)"
    ));
    assert!(ui.has_open_modal("polish").unwrap());
    assert_eq!(
        ui.tree("polish").unwrap().modal_stack(),
        &[modal_a, modal_b]
    );
    let layout = layout_of(&api, "polish", viewport, &mut shaper);
    assert_eq!(
        ui.tree("polish").unwrap().top_modal(&layout),
        Some(modal_b)
    );
    // Escape dismisses only the top modal (modal_b opened last).
    let esc = ui
        .send_event(
            "polish",
            UiEvent::Key {
                key: UiKey::Escape,
                pressed: true,
            },
        )
        .unwrap();
    assert!(has_action(&esc, "modal_b", |a| matches!(a, UiAction::Dismiss(_))));
    assert!(!has_action(&esc, "modal_a", |a| matches!(a, UiAction::Dismiss(_))));
    assert_eq!(esc.callbacks, 1);
    let tree = ui.tree("polish").unwrap();
    assert_eq!(tree.modal_open(modal_b), Some(false));
    assert_eq!(tree.modal_open(modal_a), Some(true));
    assert_eq!(tree.modal_stack(), &[modal_a]);
    // Second Escape closes modal_a.
    let esc2 = ui
        .send_event(
            "polish",
            UiEvent::Key {
                key: UiKey::Escape,
                pressed: true,
            },
        )
        .unwrap();
    assert!(has_action(&esc2, "modal_a", |a| matches!(a, UiAction::Dismiss(_))));
    assert!(!has_action(&esc2, "modal_b", |a| matches!(a, UiAction::Dismiss(_))));
    assert_eq!(esc2.callbacks, 1);
    assert!(!ui.has_open_modal("polish").unwrap());
    let tree = ui.tree("polish").unwrap();
    assert_eq!(tree.modal_open(modal_a), Some(false));

    // ---- incremental atlas info ------------------------------------------
    // Fresh shaper + screen: layout + draw rasterize glyphs on the first page.
    let mut fresh = {
        let mut book = FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        TextShaper::new(book)
    };
    let vfs2 = TempVfs::new("polish_atlas");
    vfs2.write_script("scripts/polish/main.lua", POLISH_SCRIPT);
    let api2 = vfs2.open();
    api2.load_module_vfs("polish", "scripts/polish/main.lua")
        .expect("load polish for atlas");
    let ui2 = api2.ui();
    let _ = layout_of(&api2, "polish", viewport, &mut fresh);
    let _ = ui2
        .draw_list("polish", viewport, 1.0, &mut fresh)
        .expect("first draw");
    let rev0 = fresh.atlas_revision();
    assert!(rev0 > 0);
    let info = ui2.atlas_info(&fresh, 0);
    assert_eq!(info.revision, rev0);
    assert!(info.page_count >= 1);
    let expected_dirty: Vec<u32> = (0..info.page_count).collect();
    assert_eq!(info.dirty_pages, expected_dirty);
    assert_eq!(ui2.atlas_dirty_pages(&fresh, 0), expected_dirty);
    assert!(info.bytes >= 1024 * 1024 * 4);
    // Cached redraw: nothing re-rasterized, no dirty pages.
    let _ = layout_of(&api2, "polish", viewport, &mut fresh);
    let _ = ui2
        .draw_list("polish", viewport, 1.0, &mut fresh)
        .expect("cached draw");
    assert_eq!(fresh.atlas_revision(), rev0);
    let ref_info = {
        let screen = ui2.access("polish").unwrap();
        screen.atlas_info(&fresh, rev0)
    };
    assert_eq!(ref_info.revision, rev0);
    assert!(
        ref_info.dirty_pages.is_empty(),
        "cached redraw dirty: {:?}",
        ref_info.dirty_pages
    );
    assert!(ui2.atlas_dirty_pages(&fresh, rev0).is_empty());
    // New glyphs (different font size) dirty only the new page(s).
    assert!(eval_bool(
        &api2,
        "return gwe.ui.set_runs('polish', 'rich', { { text = 'XYZ 0123', color = '#ff00ff' } })"
    ));
    let _ = layout_of(&api2, "polish", viewport, &mut fresh);
    let _ = ui2
        .draw_list("polish", viewport, 1.0, &mut fresh)
        .expect("draw after set_runs");
    let dirty = ui2.atlas_dirty_pages(&fresh, rev0);
    assert!(!dirty.is_empty(), "new glyphs must dirty a page");
}
