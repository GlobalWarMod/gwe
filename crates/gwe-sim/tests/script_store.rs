//! Integration tests of the script store (plan 50 §3.5, hybrid C+D):
//! `gwe-sim::script_store::SharedScriptStore` wired into `LuaApi` (the full
//! mirror white list, both directions), `LuaBridge` helpers and the
//! `db`-facade zero-cost / lifecycle behaviour.

use std::path::PathBuf;

use gwe_core::EntityId;
use gwe_lua_api::{LuaApi, LuaApiConfig, ScriptScalar, XrayCompat};
use gwe_sim::lua_bridge::LuaBridge;
use gwe_sim::script_store::{mirror_keys, MirrorField, SharedScriptStore};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gwe-sim-db-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("temp scripts");
    std::fs::create_dir_all(dir.join("gamedata").join("configs")).expect("temp configs");
    dir
}

fn write_script(root: &PathBuf, relative: &str, source: &str) {
    let path = root.join("gamedata").join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("script dir");
    }
    std::fs::write(path, source).expect("write script");
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

#[test]
fn shared_store_mirrors_lua_records_both_ways() {
    let root = temp_root("mirror");
    let store = SharedScriptStore::new();
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_xray_compat(XrayCompat {
                shim: true,
                actor_id: 2,
                ..XrayCompat::default()
            })
            .with_script_store(store.as_host()),
    )
    .expect("open LuaApi");

    // The whitelist exposed to Lua is the `gwe-sim` `MirrorField` table.
    assert_eq!(
        api.eval("return #gwe.script.field_keys()")
            .expect("keys")
            .as_i64(),
        Some(MirrorField::COUNT as i64)
    );
    assert!(mirror_keys().contains(&"active_scheme"));
    assert!(mirror_keys().contains(&"meet.gtfo"));
    assert!(mirror_keys().contains(&"health"));

    // Lua -> Rust: record + entry scalar + nested scheme subtable.
    eval_str(
        &api,
        "db.storage[100] = {}\n\
         db.storage[100].active_scheme = 'walker'\n\
         db.storage[100].enemy_id = 7\n\
         db.storage[100].danger = { type = 3, danger_result = true }\n\
         db.storage[100].danger.type = 3\n\
         db.storage[100].danger.danger_result = true\n\
         db.storage[100].wounded = {}\n\
         db.storage[100].wounded.wound_state = 'true'",
    );
    assert_eq!(
        store.get_field(100, "active_scheme"),
        Some(ScriptScalar::Str("walker".into()))
    );
    assert_eq!(store.get_field(100, "enemy_id"), Some(ScriptScalar::Int(7)));
    assert_eq!(store.get_field(100, "danger.type"), Some(ScriptScalar::Int(3)));
    assert_eq!(
        store.get_field(100, "danger.danger_result"),
        Some(ScriptScalar::Bool(true))
    );
    assert_eq!(
        store.get_field(100, "wounded.wound_state"),
        Some(ScriptScalar::Str("true".into()))
    );
    assert!(store.lock().has(100));

    // Rust -> Lua: `LuaApi::script_store_push` updates the record backing.
    assert!(store.set_field(100, "active_scheme", Some(ScriptScalar::Str("camper".into()))));
    api.script_store_push(100, "active_scheme", Some(&ScriptScalar::Str("camper".into())))
        .expect("push");
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[100].active_scheme)"),
        "camper"
    );
    assert!(store.set_field(100, "panicked", Some(ScriptScalar::Bool(true))));
    api.script_store_push(100, "panicked", Some(&ScriptScalar::Bool(true)))
        .expect("push");
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[100].panicked)"),
        "true"
    );
    // A Rust write of a nested field reaches the Lua subtable proxy.
    assert!(store.set_field(100, "danger.inertion", Some(ScriptScalar::Float(0.5))));
    api.script_store_push(100, "danger.inertion", Some(&ScriptScalar::Float(0.5)))
        .expect("push");
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[100].danger.inertion)"),
        "0.5"
    );
    // Unknown key: rejected without creating a record.
    assert!(!store.set_field(999, "pstor", Some(ScriptScalar::Int(1))));
    assert!(!store.lock().has(999));

    // Actor vitals go through the same store (actor id 2).
    eval_str(&api, "db.actor.radiation = 0.5");
    assert_eq!(
        store.get_field(2, "radiation"),
        Some(ScriptScalar::Float(0.5))
    );
    assert!(store.set_field(2, "bleeding", Some(ScriptScalar::Float(0.25))));
    api.script_store_push(2, "bleeding", Some(&ScriptScalar::Float(0.25)))
        .expect("push");
    assert_eq!(
        eval_str(&api, "return tostring(db.actor.bleeding)"),
        "0.25"
    );

    // Entity binding + release by entity (net_destroy path).
    assert!(store.bind_entity(100, EntityId::new(42)));
    assert_eq!(
        eval_str(&api, "return tostring(gwe.script.store_entity(100))"),
        "42"
    );
    let removed = store.remove_entity(EntityId::new(42));
    assert_eq!(removed, Some(100));
    api.script_store_drop(100).expect("drop");
    assert!(!store.lock().has(100));
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[100])"),
        "nil"
    );

    // `db.storage[id] = nil` bypasses `__newindex` in LuaJIT; the host sync
    // reconciles the Rust store.
    eval_str(&api, "db.storage[101] = {} db.storage[101].enemy_id = 5");
    assert!(store.lock().has(101));
    eval_str(&api, "db.storage[101] = nil");
    assert_eq!(api.script_store_sync().expect("sync"), 1);
    assert!(!store.lock().has(101));

    // Snapshot / restore of the Rust store is deterministic and keeps records.
    eval_str(&api, "db.storage[102] = {} db.storage[102].active_scheme = 'sleeper'");
    let bytes = store.snapshot();
    let restored = SharedScriptStore::new();
    restored.restore(&bytes).expect("restore");
    assert_eq!(
        restored.get_field(102, "active_scheme"),
        Some(ScriptScalar::Str("sleeper".into()))
    );
    assert_eq!(restored.get_field(2, "radiation"), Some(ScriptScalar::Float(0.5)));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lua_bridge_helpers_and_module_records() {
    let root = temp_root("bridge");
    write_script(
        &root,
        "scripts/db_mod/main.lua",
        r#"
local mod = {}
function mod.on_load()
    db.storage[9] = {}
    db.storage[9].active_scheme = "walker"
    db.storage[9].enemy_id = 11
end
return mod
"#,
    );
    let mut lua = LuaBridge::open(&root.to_string_lossy(), "db_mod", 16, 0, 60)
        .expect("open LuaBridge");
    let store = lua.script_store.clone();
    assert_eq!(
        store.get_field(9, "active_scheme"),
        Some(ScriptScalar::Str("walker".into()))
    );
    assert_eq!(store.get_field(9, "enemy_id"), Some(ScriptScalar::Int(11)));

    // Native write + push into Lua.
    assert!(lua.script_field_set(9, "enemy_id", Some(ScriptScalar::Int(55))));
    assert_eq!(
        lua.eval("return db.storage[9].enemy_id").unwrap().as_i64(),
        Some(55)
    );
    assert!(!lua.script_field_set(9, "not_a_field", Some(ScriptScalar::Int(1))));

    // Entity binding and removal (net_destroy) drops the Lua record too.
    assert!(store.bind_entity(9, EntityId::new(77)));
    assert_eq!(lua.script_remove_entity(77), Some(9));
    assert!(!store.lock().has(9));
    assert!(lua.eval("return db.storage[9]").unwrap().is_nil());

    // Reconcile `db.storage[id] = nil` (bypasses __newindex in LuaJIT).
    lua.eval("db.storage[12] = {} db.storage[12].enemy_id = 3")
        .expect("eval");
    assert!(store.lock().has(12));
    lua.eval("db.storage[12] = nil").expect("eval");
    assert_eq!(lua.sync_script_store(), 1);
    assert!(!store.lock().has(12));
    assert_eq!(lua.errors, 0);

    // The shim is enabled in the bridge (GW-compatible globals, no `_g.script`).
    assert_eq!(
        lua.eval("return type(db) .. '/' .. type(db.actor) .. '/' .. tostring(db.actor:id())")
            .unwrap()
            .as_str(),
        Some("table/table/0")
    );
    // `db` disabled/empty in a module that never touches it: the store stays empty.
    let root2 = temp_root("bridge-empty");
    write_script(
        &root2,
        "scripts/plain_mod/main.lua",
        "local mod = {}\nfunction mod.on_load() end\nreturn mod\n",
    );
    let lua2 = LuaBridge::open(&root2.to_string_lossy(), "plain_mod", 8, 0, 60)
        .expect("open LuaBridge");
    assert!(lua2.script_store.lock().is_empty());
    assert_eq!(lua2.script_store.snapshot().len(), 8, "version + empty count only");
    // Zero-cost until the first `db` access: no `db` table, no `db.storage`
    // map, no `npc_storage` bridge object, no actor proxy.
    assert_eq!(
        lua2.eval(
            "return tostring(rawget(_G, 'db')) .. '/' .. tostring(rawget(_gw_internal or {}, 'npc_storage')) .. '/' .. tostring(__gwe_xray_actor_proxy and rawget(_G, 'db') == nil)"
        )
        .unwrap()
        .as_str(),
        Some("nil/nil/true")
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}
