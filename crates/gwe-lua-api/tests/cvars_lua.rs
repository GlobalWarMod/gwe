//! Integration tests for the Lua `gwe.cvars.*` API (plan 40 §1): get / set /
//! list / reset over a fresh shared registry, values and errors, and the
//! shared handle visible to the host.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use gwe_core::{register_engine_cvars, CVarDef, CVarFlags, CVarKind, CVars, SharedCVars};
use gwe_lua_api::{LuaApi, LuaApiConfig};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-api-cvars-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn open(&self, shared: SharedCVars) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new().with_cvars(shared)).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn fresh_registry() -> SharedCVars {
    let mut cvars = CVars::new();
    register_engine_cvars(&mut cvars);
    cvars.register(
        CVarDef::new("game_test_bool", "0", CVarKind::Bool, "test bool")
            .flags(CVarFlags::new().archive()),
    );
    cvars.register(CVarDef::new(
        "game_test_int",
        "3",
        CVarKind::Int { min: 0, max: 10 },
        "test int",
    ));
    cvars.register(CVarDef::new(
        "game_test_enum",
        "a",
        CVarKind::Enum(&["a", "b", "c"]),
        "test enum",
    ));
    cvars.register(CVarDef::new(
        "game_test_str",
        "",
        CVarKind::Str { max_len: 8 },
        "test string",
    ));
    Arc::new(Mutex::new(cvars))
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}`: expected string"))
        .to_owned()
}

#[test]
fn legacy_portal_setting_remains_a_readable_disabled_bool() {
    let vfs = TempVfs::new("legacy-portal");
    let api = vfs.open(fresh_registry());
    let value = eval_str(
        &api,
        r#"
        assert(gwe.cvars.set("r_portal_cull", true))
        assert(gwe.cvars.list("r_portal_cull")[1].value == "0")
        assert(gwe.cvars.set("r_portal_cull", 0))
        return gwe.cvars.get("r_portal_cull")
        "#,
    );
    assert_eq!(value, "0");
}

#[test]
fn get_set_reset_roundtrip_through_the_shared_registry() {
    let vfs = TempVfs::new("roundtrip");
    let shared = fresh_registry();
    let api = vfs.open(shared.clone());

    assert_eq!(eval_str(&api, "return gwe.cvars.get('r_exposure')"), "1");
    assert_eq!(
        eval_str(&api, "return gwe.cvars.get('game_test_enum')"),
        "a"
    );
    // set returns true and updates the registry the host sees.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.set('r_exposure', 1.5))"),
        "true"
    );
    assert_eq!(
        shared.lock().unwrap().get("r_exposure"),
        Some("1.5"),
        "host sees the mod change"
    );
    assert_eq!(eval_str(&api, "return gwe.cvars.get('r_exposure')"), "1.5");
    // String values, bools and enums (case-insensitive input, canonical).
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.set('game_test_bool', true))"),
        "true"
    );
    assert_eq!(eval_str(&api, "return gwe.cvars.get('game_test_bool')"), "1");
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.set('game_test_enum', 'B'))"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return gwe.cvars.get('game_test_enum')"),
        "b"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.set('game_test_str', '  hi  '))"),
        "true"
    );
    assert_eq!(eval_str(&api, "return gwe.cvars.get('game_test_str')"), "hi");
    // reset one value and everything.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.reset('r_exposure'))"),
        "true"
    );
    assert_eq!(eval_str(&api, "return gwe.cvars.get('r_exposure')"), "1");
    assert_eq!(
        eval_str(&api, "return tostring(gwe.cvars.reset())"),
        "true",
        "reset() = all"
    );
    assert_eq!(
        eval_str(&api, "return gwe.cvars.get('game_test_bool')"),
        "0"
    );
    assert_eq!(
        eval_str(&api, "return gwe.cvars.get('game_test_enum')"),
        "a"
    );
    assert_eq!(eval_str(&api, "return gwe.cvars.get('game_test_str')"), "");
    assert_eq!(shared.lock().unwrap().get("game_test_enum"), Some("a"));
}

#[test]
fn unknown_names_and_bad_values_return_nil_and_error_text() {
    let vfs = TempVfs::new("errors");
    let shared = fresh_registry();
    let api = vfs.open(shared.clone());
    let out = eval_str(
        &api,
        r#"
        local value, err = gwe.cvars.get("does_not_exist")
        local ok, err2 = gwe.cvars.set("does_not_exist", 1)
        local ok3, err3 = gwe.cvars.set("r_exposure", 99)
        local ok4, err4 = gwe.cvars.set("game_test_int", "many")
        local ok5, err5 = gwe.cvars.set("game_test_enum", "z")
        local ok6, err6 = gwe.cvars.set("game_test_str", "123456789")
        local ok7, err7 = gwe.cvars.reset("does_not_exist")
        return table.concat({
            tostring(value), err,
            tostring(ok), err2,
            tostring(ok3), err3,
            tostring(ok4), err4,
            tostring(ok5), err5,
            tostring(ok6), err6,
            tostring(ok7), err7,
        }, "\n")
        "#,
    );
    let parts: Vec<&str> = out.split('\n').collect();
    assert_eq!(parts.len(), 14, "{out}");
    assert_eq!(parts[0], "nil");
    assert!(parts[1].contains("unknown cvar 'does_not_exist'"), "{out}");
    assert_eq!(parts[2], "nil");
    assert!(parts[3].contains("unknown cvar 'does_not_exist'"), "{out}");
    assert_eq!(parts[4], "nil");
    assert!(
        parts[5].contains("bad value for r_exposure (expected float 0.05..8)"),
        "{out}"
    );
    assert_eq!(parts[6], "nil");
    assert!(parts[7].contains("bad value for game_test_int"), "{out}");
    assert_eq!(parts[8], "nil");
    assert!(parts[9].contains("enum (a|b|c)"), "{out}");
    assert_eq!(parts[10], "nil");
    assert!(parts[11].contains("max 8 chars"), "{out}");
    assert_eq!(parts[12], "nil");
    assert!(parts[13].contains("unknown cvar 'does_not_exist'"), "{out}");
    // Nothing was changed by the failed sets.
    assert_eq!(shared.lock().unwrap().get("r_exposure"), Some("1"));
    assert_eq!(shared.lock().unwrap().get("game_test_int"), Some("3"));
    // Bad argument types: get with a number -> nil, err (no Lua panic).
    let typed = eval_str(
        &api,
        r#"
        local v, e = gwe.cvars.get(5)
        local v2, e2 = gwe.cvars.set("r_exposure")
        local v3, e3 = gwe.cvars.set({}, 1)
        return table.concat({ tostring(v), e, tostring(v2), e2, tostring(v3), e3 }, "\n")
        "#,
    );
    assert!(
        typed.starts_with("nil\ngwe.cvars.get: name must be a string\n"),
        "{typed}"
    );
    assert!(typed.contains("gwe.cvars.set: value is required"), "{typed}");
    assert!(typed.contains("nil"), "{typed}");
}

#[test]
fn list_returns_fields_and_honours_the_filter() {
    let vfs = TempVfs::new("list");
    let shared = fresh_registry();
    let api = vfs.open(shared.clone());
    let out = eval_str(
        &api,
        r#"
        local all = gwe.cvars.list()
        local row
        for _, r in ipairs(all) do
            if r.name == "game_test_bool" then row = r end
        end
        if not row then return "missing" end
        local filtered = gwe.cvars.list("game_test")
        local rain = gwe.cvars.list("r_rain")
        return table.concat({
            tostring(#all >= 30),
            row.name, row.value, row.default, row.kind, row.help,
            tostring(row.archive), tostring(row.runtime),
            tostring(#filtered), tostring(#rain), rain[1].name, rain[1].value,
        }, "\n")
        "#,
    );
    let parts: Vec<&str> = out.split('\n').collect();
    assert_eq!(parts[0], "true", "{out}");
    assert_eq!(parts[1], "game_test_bool");
    assert_eq!(parts[2], "0");
    assert_eq!(parts[3], "0");
    assert_eq!(parts[4], "bool");
    assert_eq!(parts[5], "test bool");
    assert_eq!(parts[6], "true");
    assert_eq!(parts[7], "true");
    assert_eq!(parts[8], "4", "four game_test_* cvars");
    assert_eq!(parts[9], "1");
    assert_eq!(parts[10], "r_rain");
    assert_eq!(parts[11], "1");
    // Values in the listing track changes made through the host handle.
    shared
        .lock()
        .unwrap()
        .set("game_test_int", "7")
        .expect("host set");
    assert_eq!(
        eval_str(
            &api,
            r#"
            local row = gwe.cvars.list("game_test_int")[1]
            return row.name .. "=" .. row.value .. " (" .. row.kind .. ")"
            "#
        ),
        "game_test_int=7 (int 0..10)"
    );
}
