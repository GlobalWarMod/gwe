//! Integration tests for the Lua `gwe.input.*` API (wave 14B): actions,
//! bindings, entries, rebind/unbind/reset persisted to `appdata/controls.ltx`,
//! conflicts, live context, key capture delivery and bad-argument errors.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_input::{ActionId, BindingMap, Context};
use gwe_lua_api::{LuaApi, LuaApiConfig, SharedInput};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-api-input-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn controls(&self) -> PathBuf {
        self.root.join("appdata").join("controls.ltx")
    }

    fn controls_text(&self) -> String {
        fs::read_to_string(self.controls()).unwrap_or_default()
    }

    fn open(&self, shared: SharedInput) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new().with_input(shared)).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}`: expected string"))
        .to_owned()
}

#[test]
fn actions_and_bindings_are_listed() {
    let vfs = TempVfs::new("list");
    let api = vfs.open(SharedInput::default_map());
    let names = eval_str(
        &api,
        r#"
        local acts = gwe.input.actions()
        local out = {}
        for i, a in ipairs(acts) do
            out[i] = a.name .. ":" .. a.context .. ":" .. tostring(a.ui)
        end
        return #acts .. "|" .. table.concat(out, ",")
        "#,
    );
    assert!(names.starts_with("25|"), "{names}");
    assert!(names.contains("move_forward:gameplay:false"), "{names}");
    assert!(names.contains("flashlight:gameplay:false"), "{names}");
    assert!(names.contains("jump:gameplay:false"), "{names}");
    assert!(names.contains("ui_accept:menu:true"), "{names}");
    assert!(names.contains("ui_back_tab:menu:true"), "{names}");
    assert!(names.contains("quick_save:gameplay:false"), "{names}");
    assert!(names.contains("quick_load:gameplay:false"), "{names}");
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.bindings('jump'), ',')"
        ),
        "Space"
    );
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.bindings('move_forward'), ',')"
        ),
        "KeyW,ArrowUp"
    );
    // Explicit context: Jump has no Menu binding.
    assert_eq!(
        eval_str(&api, "return tostring(#gwe.input.bindings('jump', 'menu'))"),
        "0"
    );
    assert_eq!(
        eval_str(&api, "return gwe.input.bindings('ui_accept')[1]"),
        "Enter"
    );
    let entries = eval_str(
        &api,
        r#"
        local list = gwe.input.entries("gameplay")
        local first = list[1]
        return #list .. "|" .. first.action .. ":" .. first.slot .. ":" .. first.binding .. ":" .. first.context
        "#,
    );
    assert_eq!(entries, "24|move_forward:0:KeyW:gameplay");
    // Default `entries()` uses the live context (Menu at startup).
    let menu_entries = eval_str(
        &api,
        r#"
        local list = gwe.input.entries()
        local hit = "none"
        for _, e in ipairs(list) do
            if e.action == "ui_accept" and e.slot == 0 then hit = e.binding .. "@" .. e.context end
        end
        return hit
        "#,
    );
    assert_eq!(menu_entries, "Enter@menu");
}

#[test]
fn rebind_persists_conflicts_and_unbind_reset() {
    let vfs = TempVfs::new("rebind");
    let shared = SharedInput::default_map();
    let api = vfs.open(shared.clone());
    assert_eq!(api.input().controls_path(), vfs.controls().as_path());

    let out = eval_str(
        &api,
        r#"
        local ok, extra = gwe.input.rebind("jump", 0, "KeyJ")
        local conflicts = extra and extra.conflicts or {}
        return tostring(ok) .. "|" .. #conflicts
        "#,
    );
    assert_eq!(out, "true|0");
    assert!(
        vfs.controls_text().contains("jump|0|0|KeyJ"),
        "controls.ltx: {}",
        vfs.controls_text()
    );
    assert_eq!(shared.revision(), 1);
    assert_eq!(
        shared
            .map()
            .bindings(ActionId::Jump, Context::Gameplay)
            .len(),
        1
    );
    assert_eq!(
        shared.map().bindings(ActionId::Jump, Context::Gameplay)[0].to_string(),
        "KeyJ"
    );

    // Rebinding to a taken key is allowed and reports the clashing actions
    // (highest priority first, the rebound action itself excluded).
    let out = eval_str(
        &api,
        r#"
        local ok, extra = gwe.input.rebind("jump", 0, "KeyE")
        return tostring(ok) .. "|" .. table.concat(extra.conflicts, ",")
        "#,
    );
    assert_eq!(out, "true|interact,use");
    assert!(vfs.controls_text().contains("jump|0|0|KeyE"));

    // Standalone conflict query (includes the owning action).
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.conflicts('KeyE', 'gameplay'), ',')"
        ),
        "interact,jump,use"
    );

    // Invalid binding: `nil, err`, live layout and file untouched.
    let out = eval_str(
        &api,
        r#"
        local ok, err = gwe.input.rebind("jump", 0, "NoSuchKey")
        return tostring(ok) .. "|" .. tostring(err ~= nil and #tostring(err) > 0)
        "#,
    );
    assert_eq!(out, "nil|true");
    assert_eq!(
        shared.map().bindings(ActionId::Jump, Context::Gameplay)[0].to_string(),
        "KeyE"
    );

    // A second slot can be added (alternate binding).
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.rebind('jump', 1, 'KeyK'))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "KeyE,KeyK"
    );
    // `unbind` drops one slot, `unbind_all` every slot.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.unbind('jump', 1))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "KeyE"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.unbind_all('jump'))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return tostring(#gwe.input.bindings('jump'))"),
        "0"
    );

    // Reset restores defaults and saves.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.reset())"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "Space"
    );
    assert!(vfs.controls_text().contains("jump|0|0|Space"));
    assert!(vfs.controls_text().contains("ui_accept|0|0|Enter"));
    assert_eq!(eval_str(&api, "return tostring(gwe.input.save())"), "true");
}

#[test]
fn reset_single_context_keeps_the_other() {
    let vfs = TempVfs::new("resetctx");
    let shared = SharedInput::default_map();
    let api = vfs.open(shared.clone());
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.rebind('jump', 0, 'KeyJ'))"),
        "true"
    );
    assert_eq!(
        eval_str(
            &api,
            "return tostring(gwe.input.rebind('ui_accept', 0, 'KeyF', 'menu'))"
        ),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.reset('gameplay'))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "Space"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('ui_accept'), ',')"),
        "KeyF,NumpadEnter"
    );
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.bindings('ui_accept', 'menu'), ',')"
        ),
        "KeyF,NumpadEnter"
    );
    // The saved file reflects both contexts.
    let saved = vfs.controls_text();
    assert!(saved.contains("[gameplay]"), "{saved}");
    assert!(saved.contains("[menu]"), "{saved}");
    assert!(saved.contains("ui_accept|0|0|KeyF"), "{saved}");
}

#[test]
fn context_reflects_live_app_context() {
    let vfs = TempVfs::new("ctx");
    let shared = SharedInput::default_map();
    let api = vfs.open(shared.clone());
    assert_eq!(eval_str(&api, "return gwe.input.context()"), "menu");
    shared.set_context(Context::Gameplay);
    assert_eq!(eval_str(&api, "return gwe.input.context()"), "gameplay");
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.conflicts('Escape'), ',')"
        ),
        "pause"
    );
    shared.set_context(Context::Menu);
    assert_eq!(
        eval_str(
            &api,
            "return table.concat(gwe.input.conflicts('Escape'), ',')"
        ),
        "ui_cancel,pause"
    );
}

#[test]
fn capture_key_delivers_binding_name_to_callback() {
    let vfs = TempVfs::new("capture");
    let shared = SharedInput::default_map();
    let api = vfs.open(shared.clone());
    let armed = eval_str(
        &api,
        r#"
        CAPTURED = "none"
        local ok = gwe.input.capture_key(function(name)
            CAPTURED = name
        end)
        return tostring(ok) .. "|" .. tostring(gwe.input.is_capturing())
        "#,
    );
    assert_eq!(armed, "true|true");
    assert!(shared.is_capturing());
    assert_eq!(api.input().poll_capture(), None);
    assert!(shared.complete_capture("KeyJ"));
    assert!(!shared.is_capturing());
    assert_eq!(api.input().poll_capture().as_deref(), Some("KeyJ"));
    assert_eq!(eval_str(&api, "return CAPTURED"), "KeyJ");
    assert_eq!(eval_str(&api, "return tostring(gwe.input.is_capturing())"), "false");
    // Second capture with a mouse button and cancel support.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.capture_key(nil))"),
        "true"
    );
    assert!(shared.complete_capture("Mouse0"));
    assert_eq!(api.input().poll_capture().as_deref(), Some("Mouse0"));
    assert_eq!(eval_str(&api, "return CAPTURED"), "KeyJ");
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.capture_key(nil))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.cancel_capture())"),
        "true"
    );
    assert!(!shared.is_capturing());
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.cancel_capture())"),
        "false"
    );
}

#[test]
fn bad_arguments_raise_lua_errors_not_panics() {
    let vfs = TempVfs::new("badargs");
    let api = vfs.open(SharedInput::default_map());
    let cases = [
        "return gwe.input.bindings(42)",
        "return gwe.input.bindings('no_such_action')",
        "return gwe.input.entries('osd')",
        "return gwe.input.entries(7)",
        "return gwe.input.rebind('jump', 'zero', 'KeyJ')",
        "return gwe.input.rebind('jump', -1, 'KeyJ')",
        "return gwe.input.rebind('no_such', 0, 'KeyJ')",
        "return gwe.input.rebind('jump', 0, 5)",
        "return gwe.input.unbind('jump', 0.5)",
        "return gwe.input.conflicts('NotAKey')",
        "return gwe.input.conflicts(12)",
        "return gwe.input.reset('osd')",
        "return gwe.input.capture_key(42)",
    ];
    for case in cases {
        let result = api.eval(&format!("local ok, err = pcall(function() {case} end); return tostring(ok) .. ':' .. tostring(err ~= nil)"));
        let text = result
            .unwrap_or_else(|error| panic!("eval `{case}`: {error}"))
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default();
        assert!(
            text.starts_with("false:"),
            "`{case}` should error cleanly, got `{text}`"
        );
    }
    // Errors leave the live layout untouched and nothing is written until a
    // successful mutation.
    assert_eq!(api.input().shared().revision(), 0);
    assert!(!vfs.controls().exists());
}

#[test]
fn non_default_map_is_visible_and_mutations_save() {
    let vfs = TempVfs::new("loaded");
    let mut map = BindingMap::defaults();
    map.rebind(
        ActionId::Jump,
        0,
        gwe_input::Binding::parse("KeyJ").expect("KeyJ"),
        Context::Gameplay,
    );
    let api = vfs.open(SharedInput::new(map));
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "KeyJ"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.input.reset())"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return table.concat(gwe.input.bindings('jump'), ',')"),
        "Space"
    );
    assert!(vfs.controls().is_file());
}
